//! Deterministic resource invariants, asserted as counts rather than
//! timings: adding glyphs never touches a terminal-owned image, terminals
//! retain no CPU copy of their images, the shape cache keeps working sets
//! across a retirement, queued atlas uploads stay within one atlas, and idle
//! terminals do no work.

use super::*;
use crate::grid::TerminalGrid;
use crate::render::{FontFaces, TerminalSizing};
use crate::scene::TerminalCell;

/// A headless app with `terminals` 40×12 terminals of JetBrains Mono at
/// `font_size` in cells 1.5 times as tall, with only the bundled fallback
/// fonts (so results do not depend on the host), settled for five updates.
fn app(terminals: usize, font_size: f32) -> (App, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        bevy::asset::AssetPlugin::default(),
        bevy::text::TextPlugin,
        TerminalPlugin,
    ))
    .init_asset::<Image>();
    super::probe::isolate_fonts(&mut app);
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(super::probe::asset(
            "jetbrains-mono/JetBrainsMono-Regular.ttf",
        )));
    let entities = (0..terminals)
        .map(|_| {
            app.world_mut()
                .spawn((
                    TerminalGrid::new((40, 12)),
                    TerminalRenderConfig {
                        font: FontFaces::regular(font.clone()),
                        sizing: TerminalSizing::Fixed {
                            cell_size: Vec2::new(font_size, font_size * 1.5),
                            font_size,
                        },
                        ..default()
                    },
                ))
                .id()
        })
        .collect();
    for _ in 0..5 {
        app.update();
    }
    (app, entities)
}

/// Fills the 40×12 grid with consecutive codepoints from `first`
/// (their glyphs need not exist: every distinct symbol is shaped once).
fn fill(app: &mut App, entity: Entity, first: u32) {
    fill_with(app, entity, (first..).filter_map(char::from_u32));
}

fn fill_with(app: &mut App, entity: Entity, mut symbols: impl Iterator<Item = char>) {
    let mut grid = app.world_mut().get_mut::<TerminalGrid>(entity).unwrap();
    for y in 0..12u16 {
        for x in 0..40u16 {
            let symbol = symbols.next().unwrap_or(' ');
            grid.set_cell((x, y), &TerminalCell::from(symbol));
        }
    }
}

/// Latin, Greek and Cyrillic letters JetBrains Mono draws, so every
/// symbol is a real glyph in the atlas.
fn repertoire() -> Vec<char> {
    [
        0x21..=0x7e,
        0xc0..=0x17f,
        0x391..=0x3a9,
        0x3b1..=0x3c9,
        0x410..=0x44f,
    ]
    .into_iter()
    .flatten()
    .filter_map(char::from_u32)
    .collect()
}

fn cpu_image_bytes(app: &App) -> usize {
    app.world()
        .resource::<Assets<Image>>()
        .iter()
        .map(|(_, image)| image.data.as_ref().map_or(0, Vec::len))
        .sum()
}

fn shape_misses(app: &App, entity: Entity) -> u32 {
    app.world()
        .get::<TerminalStats>(entity)
        .unwrap()
        .shape_misses
}

#[test]
fn adding_glyphs_never_modifies_terminal_owned_images() {
    #[derive(Resource, Default)]
    struct Modified(Vec<AssetId<Image>>);
    let (mut app, entities) = app(1, 8.0);
    let entity = &entities[0];
    app.init_resource::<Modified>().add_systems(
        Last,
        |mut events: MessageReader<AssetEvent<Image>>, mut modified: ResMut<Modified>| {
            modified
                .0
                .extend(events.read().filter_map(|event| match *event {
                    AssetEvent::Modified { id } => Some(id),
                    _ => None,
                }));
        },
    );
    let output = app
        .world()
        .get::<TerminalTexture>(*entity)
        .unwrap()
        .image
        .id();
    // The first scene sized the placeholder image; forget that.
    app.update();
    app.world_mut().resource_mut::<Modified>().0.clear();
    // Every step shows 80 letters never seen before.
    let letters = repertoire();
    for (step, chunk) in letters.chunks(80).take(6).enumerate() {
        fill_with(&mut app, *entity, chunk.iter().copied());
        app.update();
        assert!(
            shape_misses(&app, *entity) > 0,
            "step {step} shaped new glyphs"
        );
    }
    let atlas = &app
        .world()
        .get::<BatchMainState>(*entity)
        .unwrap()
        .glyph_atlas;
    assert!(atlas.glyphs.len() >= 400, "the letters reached the atlas");
    assert!(
        !app.world().resource::<Modified>().0.contains(&output),
        "the output image is only reallocated on resize"
    );
    let atlas_sized = app
        .world()
        .resource::<Assets<Image>>()
        .iter()
        .filter(|(_, image)| {
            image.width() == GLYPH_ATLAS_SIZE && image.height() == GLYPH_ATLAS_SIZE
        })
        .count();
    assert_eq!(
        atlas_sized, 0,
        "the unified atlas lives only in the render world"
    );
}

#[test]
fn terminals_retain_no_cpu_copy_of_their_images() {
    let text = "The quick brown fox jumps over 13 lazy dogs";
    let show = |terminals: usize| {
        let (mut app, entities) = app(terminals, 8.0);
        for entity in &entities {
            let mut grid = app.world_mut().get_mut::<TerminalGrid>(*entity).unwrap();
            for (x, c) in text.chars().enumerate() {
                grid.set_cell((x as u16 % 40, 0), &TerminalCell::from(c));
            }
        }
        for _ in 0..3 {
            app.update();
        }
        for entity in &entities {
            let output = &app.world().get::<TerminalTexture>(*entity).unwrap().image;
            let image = app.world().resource::<Assets<Image>>().get(output).unwrap();
            assert!(
                image.data.is_none(),
                "output images live in the render world"
            );
        }
        cpu_image_bytes(&app)
    };
    // Only Bevy's shared font atlases hold CPU pixels: eight terminals
    // showing the same text retain exactly what one does.
    assert_eq!(show(8), show(1));
}

#[test]
fn alternating_working_sets_keep_their_shape_cache_misses() {
    let (mut app, entities) = app(1, 8.0);
    let entity = &entities[0];
    // Two working sets of 2880 glyphs (six frames each), together larger
    // than the shape cache, shown in turn: A, B, then A again.
    let mut phases = [0; 3];
    for step in 0..18u32 {
        let base = if (step / 6) % 2 == 0 { 0x4e00 } else { 0x5b00 };
        fill(&mut app, *entity, base + (step % 6) * 480);
        app.update();
        phases[(step / 6) as usize] += shape_misses(&app, *entity);
    }
    // Every glyph of A and B misses once; the retired generation still holds
    // most of A when it returns, so the third phase misses far less.
    assert_eq!(phases[..2], [2880, 2880]);
    assert!(phases[2] < phases[0] / 2, "A missed again: {phases:?}");
}

#[test]
fn queued_atlas_uploads_never_exceed_one_atlas() {
    // Large glyphs, no render world to take scenes: uploads accumulate
    // across superseded scenes. Either half of the letters fits the atlas
    // but not both, so each switch overflows it and starts it afresh.
    let (mut app, entities) = app(1, 200.0);
    let letters = repertoire();
    let halves: Vec<_> = letters.chunks(150).take(2).collect();
    let entity = &entities[0];
    let limit = u64::from(GLYPH_ATLAS_SIZE) * u64::from(GLYPH_ATLAS_SIZE);
    for step in 0..8 {
        fill_with(&mut app, *entity, halves[step % 2].iter().cycle().copied());
        app.update();
        // A half seen before is shaped again only because the restart forgot it.
        assert!(shape_misses(&app, *entity) >= 150, "step {step} restarted");
        let state = app.world().get::<BatchMainState>(*entity).unwrap();
        let scene = queued(app.world(), *entity).unwrap();
        assert!(
            scene
                .batches
                .iter()
                .all(|batch| batch.texture == scene.atlas),
            "step {step}: a half must fit the atlas"
        );
        let queued: u64 = (scene.atlas_uploads.iter())
            .chain(&state.glyph_atlas.uploads)
            .map(|upload| u64::from(upload.size.x) * u64::from(upload.size.y))
            .sum();
        assert!(queued <= limit, "step {step}: {queued} texels queued");
    }
}

#[test]
fn a_sprite_draws_alone_after_a_screen_that_overflows_the_atlas() {
    let (mut app, entities) = app(1, 200.0);
    let entity = entities[0];
    fill_with(&mut app, entity, '⠁'..='⣿');
    app.update();
    fill_with(&mut app, entity, std::iter::once('⣿'));
    app.update();
    let stats = app.world().get::<TerminalStats>(entity).unwrap();
    assert!(stats.glyph_quads > 0, "the lone Braille cell must be drawn");
}

/// Sprites the largest atlas has no room for are drawn from images of their
/// own, so edits that bring no new symbol rebuild and upload nothing.
#[test]
fn a_screen_of_more_sprites_than_the_atlas_holds_is_drawn_whole_and_edited_cheaply() {
    let (mut app, entities) = app(1, 200.0);
    let entity = entities[0];
    fill_with(&mut app, entity, '⠁'..='⣿');
    app.update();
    let scene = take_queued(app.world_mut(), entity).unwrap();
    assert_eq!(scene.atlas_size, GLYPH_ATLAS_SIZE);
    let mut own = scene.batches.iter().map(|batch| batch.texture);
    assert!(own.any(|texture| texture != scene.atlas), "it must not fit");
    let stats = app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.glyph_quads, 255, "every pattern is drawn");
    // The first cells lose their only pattern, so the set shrinks each time.
    for x in 0..4 {
        let mut grid = app.world_mut().get_mut::<TerminalGrid>(entity).unwrap();
        assert!(grid.set_cell((x, 0), &TerminalCell::from('⣿')));
        app.update();
        let scene = take_queued(app.world_mut(), entity).unwrap();
        assert_eq!(shape_misses(&app, entity), 0, "edit {x}");
        assert!(scene.atlas_uploads.is_empty(), "edit {x}");
        let images = app.world().resource::<Assets<Image>>();
        let live = |id| id == scene.atlas || images.contains(id);
        assert!(scene.batches.iter().all(|batch| live(batch.texture)));
    }
    // They go when the atlas next starts afresh.
    let count = |app: &App| app.world().resource::<Assets<Image>>().len();
    let crowded = count(&app);
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    let held = state.glyph_atlas.borrowed.len();
    app.world_mut()
        .get_mut::<BatchMainState>(entity)
        .unwrap()
        .glyph_atlas
        .clear();
    for _ in 0..2 {
        app.update();
    }
    assert!(held > 0);
    assert_eq!(count(&app), crowded - held);
}

#[test]
fn editing_a_duplicate_sprite_without_changing_the_set_reuses_shapes() {
    let (mut app, entities) = app(1, 200.0);
    let entity = entities[0];
    fill_with(&mut app, entity, ('⠁'..='⣿').cycle());
    app.update();
    take_queued(app.world_mut(), entity).unwrap();

    // The first 255 cells still contain every pattern.
    let mut grid = app.world_mut().get_mut::<TerminalGrid>(entity).unwrap();
    assert!(grid.set_cell((39, 11), &TerminalCell::from('⠁')));
    app.update();
    assert_eq!(shape_misses(&app, entity), 0);
}

/// A screen whose glyphs overflow the largest atlas draws the rest from
/// Bevy's atlases; the overflow is not remembered, so a later change that
/// brings no new glyph shapes nothing.
#[test]
fn a_screen_larger_than_the_atlas_is_not_reshaped_on_every_change() {
    let (mut app, entities) = app(1, 200.0);
    let entity = entities[0];
    fill_with(&mut app, entity, repertoire().into_iter().cycle());
    app.update();
    assert!(shape_misses(&app, entity) > 0);
    let scene = queued(app.world(), entity).unwrap();
    assert_eq!(scene.atlas_size, GLYPH_ATLAS_SIZE);
    assert!(
        scene
            .batches
            .iter()
            .any(|batch| batch.texture != scene.atlas),
        "the scenario must overflow the largest atlas"
    );
    let mut grid = app.world_mut().get_mut::<TerminalGrid>(entity).unwrap();
    grid.set_cursor_position((3, 3));
    app.update();
    assert!(queued(app.world(), entity).is_some());
    assert_eq!(shape_misses(&app, entity), 0);
}

#[test]
fn idle_terminals_build_no_scene_and_change_no_component() {
    #[derive(Resource, Default)]
    struct Changes(usize);
    type Published = Or<(Changed<TerminalTexture>, Changed<TerminalStats>)>;
    let (mut app, entities) = app(4, 8.0);
    // Published components, and Bevy's text resources, which only shaping
    // borrows mutably.
    app.init_resource::<Changes>().add_systems(
        PostUpdate,
        (|changed: Query<(), Published>,
          pipeline: Res<TextPipeline>,
          atlases: Res<FontAtlasSet>,
          mut count: ResMut<Changes>| {
            count.0 += changed.iter().count()
                + usize::from(pipeline.is_changed())
                + usize::from(atlases.is_changed());
        })
        .after(super::super::TerminalSystems::Sync),
    );
    for entity in &entities {
        fill(&mut app, *entity, 0x41);
    }
    app.update();
    let generations: Vec<u64> = entities
        .iter()
        .map(|entity| {
            app.world()
                .get::<BatchMainState>(*entity)
                .unwrap()
                .submissions
                .generation
        })
        .collect();
    // The drawn scenes are taken, as extraction would.
    for entity in &entities {
        take_queued(app.world_mut(), *entity);
    }
    // The first idle update zeroes the statistics of the drawing one.
    app.update();
    app.world_mut().resource_mut::<Changes>().0 = 0;
    for _ in 0..10 {
        app.update();
    }
    for (entity, generation) in entities.iter().zip(generations) {
        let state = app.world().get::<BatchMainState>(*entity).unwrap();
        assert_eq!(
            state.submissions.generation, generation,
            "no scene was built"
        );
        assert!(queued(app.world(), *entity).is_none());
    }
    assert_eq!(app.world().resource::<Changes>().0, 0);
}
