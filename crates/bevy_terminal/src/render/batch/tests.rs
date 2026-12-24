use super::*;
use super::{gpu::collect_batch_scenes, metrics::*, scene::*, shaping::*};
use crate::grid::TerminalGrid;
use crate::render::TerminalFailure;
use crate::render::grid_for;
use crate::render::{TerminalSizing, pixel_rect};
use crate::scene::{GridSize, StyleFlags, TerminalCell, TerminalStyle};

fn quad(value: f32) -> QuadInstance {
    QuadInstance::raw([value; 4], [0.0; 4], [1.0; 4], value)
}

#[test]
fn unsuccessful_atlas_insertion_preserves_packing_state() {
    let mut atlas = UnifiedGlyphAtlas {
        cursor: UVec2::new(GLYPH_ATLAS_SIZE - 2, 10),
        row_height: 30,
        ..default()
    };
    let cursor = atlas.cursor;
    // A 1×1 image holds none of the 8×8 glyph's texels.
    let image = Image::default();
    let source = |width, height| SourceGlyph {
        texture: AssetId::default(),
        rect: URect::new(0, 0, width, height),
    };
    for (width, height) in [(8, 8), (u32::MAX, 8), (8, u32::MAX)] {
        assert!(
            atlas
                .cache_glyph(source(width, height), None, &image)
                .is_none()
        );
    }
    assert_eq!(atlas.cursor, cursor);
    assert_eq!(atlas.row_height, 30);
    assert!(atlas.glyphs.is_empty());
}

fn test_app() -> App {
    let mut app = App::new();
    app.init_resource::<Assets<Image>>()
        .add_plugins(TerminalPlugin);
    app
}

#[test]
fn spawned_terminals_own_distinct_textures_and_can_be_despawned() {
    let mut app = test_app();
    // A presented terminal: the user owns the UI node.
    let first = app
        .world_mut()
        .spawn((
            TerminalGrid::new((12, 4)),
            ImageNode::default(),
            Node {
                position_type: PositionType::Absolute,
                left: px(30.0),
                top: px(40.0),
                ..default()
            },
        ))
        .id();
    app.update();
    // A second, headless terminal spawned later with an explicit config.
    let second = app
        .world_mut()
        .spawn((
            TerminalGrid::new((7, 9)),
            TerminalRenderConfig {
                sizing: TerminalSizing::FitCellWidth(Vec2::new(11.0, 20.0)),
                ..default()
            },
        ))
        .id();
    app.update();

    let mut terminals = app
        .world_mut()
        .query::<(Entity, &TerminalGrid, &TerminalTexture, &TerminalStats)>();
    let images = app.world().resource::<Assets<Image>>();
    let mut instances = terminals
        .iter(app.world())
        .map(|(entity, grid, texture, _)| {
            (
                entity,
                grid.size(),
                texture.image.id(),
                images.get(texture.image.id()).unwrap().size(),
            )
        })
        .collect::<Vec<_>>();
    instances.sort_by_key(|(_, size, _, _)| size.width);

    assert_eq!(instances.len(), 2);
    assert_eq!(instances[0].0, second);
    assert_eq!(instances[0].1, GridSize::new(7, 9));
    // Without text resources nothing is measured: the images are placeholders.
    assert_eq!(instances[0].3, UVec2::ONE);
    assert_eq!(instances[1].0, first);
    assert_eq!(instances[1].1, GridSize::new(12, 4));
    assert_eq!(instances[1].3, UVec2::ONE);
    assert_ne!(instances[0].2, instances[1].2);
    // Both required a config; the first got the default one.
    assert!(app.world().get::<TerminalRenderConfig>(first).is_some());

    // Despawning a terminal removes everything with the entity.
    app.world_mut().despawn(first);
    app.update();
    assert_eq!(
        app.world_mut()
            .query::<&TerminalTexture>()
            .iter(app.world())
            .count(),
        1
    );
}

/// An app with Bevy's text pipeline but no window or renderer: enough to
/// shape glyphs into the main-world caches and exercise the sync system.
fn text_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        bevy::asset::AssetPlugin::default(),
        bevy::text::TextPlugin,
        TerminalPlugin,
    ))
    .init_asset::<Image>();
    app
}

#[test]
fn failed_measurement_and_shapes_retry_after_font_registration() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let regular = app.world().resource::<Assets<Font>>().reserve_handle();
    let config = TerminalRenderConfig {
        font: super::super::FontFaces::regular(regular.clone()),
        sizing: TerminalSizing::Fixed {
            cell_size: Vec2::new(12.0, 24.0),
            font_size: 20.0,
        },
        ..default()
    };
    let (raster, line_height) = initial(&config, 38.4);
    let mut atlas = UnifiedGlyphAtlas::default();
    let mut shapes = ShapeCaches::default();
    let mut stats = TerminalStats::default();
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    {
        let mut text = resources.get_mut(app.world_mut()).unwrap();
        let mut cx = text.context();
        refine_metrics(&config, line_height, raster, &mut cx);
        assert!(
            cx.failure.is_some(),
            "a probe error must invalidate measurement"
        );
        let mut context = ShapeContext {
            layout: RunLayout {
                config: &config,
                raster,
                viewport: Vec2::splat(100.0),
            },
            cx: &mut cx,
            shapes: &mut shapes,
            atlas: &mut atlas,
            stats: &mut stats,
        };
        let run = cached_shape(
            &mut context,
            Run {
                text: "A",
                face: Face::Regular,
                columns: 1,
            },
        );
        assert!(run.is_empty());
        assert!(
            shapes.entries.is_empty(),
            "a failed run is not a valid cache entry"
        );
    }
    app.world_mut()
        .resource_mut::<Assets<Font>>()
        .insert(
            regular.id(),
            Font::from_bytes(
                include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                    .to_vec(),
            ),
        )
        .unwrap();
    for _ in 0..3 {
        app.update();
    }
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    let mut cx = text.context();
    let raster = refine_metrics(&config, line_height, raster, &mut cx);
    let mut context = ShapeContext {
        layout: RunLayout {
            config: &config,
            raster,
            viewport: Vec2::splat(100.0),
        },
        cx: &mut cx,
        shapes: &mut shapes,
        atlas: &mut atlas,
        stats: &mut stats,
    };
    let run = cached_shape(
        &mut context,
        Run {
            text: "A",
            face: Face::Regular,
            columns: 1,
        },
    );
    assert!(!run.is_empty());
    assert!(cx.failure.is_none());
    assert_eq!(shapes.entries.len(), 1);
}

#[test]
fn refined_metrics_take_the_baseline_of_the_final_cell_height() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let missing = app.world().resource::<Assets<Font>>().reserve_handle();
    let mut fonts = app.world_mut().resource_mut::<Assets<Font>>();
    let regular = fonts.add(Font::from_bytes(
        include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf").to_vec(),
    ));
    let bold = fonts.add(Font::from_bytes(
        include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Bold.ttf").to_vec(),
    ));
    for _ in 0..3 {
        app.update();
    }
    let faces = |regular: Handle<Font>| super::super::FontFaces {
        bold: Some(bold.clone().into()),
        ..super::super::FontFaces::regular(regular)
    };
    let fixed = |font_size| TerminalSizing::Fixed {
        cell_size: Vec2::new(12.0, 24.0),
        font_size,
    };
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    // A fixed cell keeps its height; a font-driven one grows from one pixel.
    let font_driven = TerminalSizing::FromFont {
        font_size: 20.0,
        line_height: 1.0,
    };
    for (sizing, grows) in [(fixed(20.0), false), (font_driven, true)] {
        let config = TerminalRenderConfig {
            font: faces(regular.clone()),
            sizing,
            ..default()
        };
        let (requested, line_height) = initial(&config, 38.4);
        let mut cx = text.context();
        let raster = refine_metrics(&config, line_height, requested, &mut cx);
        assert!(cx.failure.is_none());
        assert_eq!(raster.cell_size.y > requested.cell_size.y, grows);
        let layout = RunLayout {
            config: &config,
            raster,
            viewport: Vec2::splat(4096.0),
        };
        let probe = shape_run("0", Face::Regular, layout, &mut cx).unwrap();
        assert_eq!(raster.baseline, probe.baseline, "{sizing:?}");
        assert!(raster.face.face_width > 0.0);
        let again = refine_metrics(&config, line_height, requested, &mut cx);
        assert_eq!(again, raster, "refinement is deterministic");
    }
    // Styled faces are not measured against a regular face that failed, and
    // nothing more is shaped once it has.
    let config = TerminalRenderConfig {
        font: faces(missing),
        sizing: fixed(17.0),
        ..default()
    };
    let atlases = text.font_atlas_set.len();
    let mut cx = text.context();
    let (requested, line_height) = initial(&config, 38.4);
    let raster = refine_metrics(&config, line_height, requested, &mut cx);
    assert!(cx.failure.is_some());
    assert_eq!((raster.baseline, raster.glyph_offset), (0.0, 0.0));
    assert_eq!(
        text.font_atlas_set.len(),
        atlases,
        "the bold face was shaped"
    );
}

/// Text sits centered in an explicit cell wider than its advance, by whole
/// pixels with a half pixel rounding right, and is never moved left in a
/// cell that is not wider.
#[test]
fn explicit_cells_center_text_by_whole_pixels() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let regular = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .to_vec(),
        ));
    for _ in 0..3 {
        app.update();
    }
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    // JetBrains Mono advances 0.6 em: 12 px at 20 px.
    for (width, face_dx) in [(10.0, 0.0), (12.0, 0.0), (15.0, 2.0), (20.0, 4.0)] {
        let config = TerminalRenderConfig {
            font: super::super::FontFaces::regular(regular.clone()),
            sizing: TerminalSizing::Fixed {
                cell_size: Vec2::new(width, 30.0),
                font_size: 20.0,
            },
            ..default()
        };
        let (requested, line_height) = initial(&config, 38.4);
        let mut cx = text.context();
        let raster = refine_metrics(&config, line_height, requested, &mut cx);
        assert!(cx.failure.is_none());
        assert_eq!(raster.face.face_width, 12.0, "the advance");
        assert_eq!(raster.face_dx, face_dx, "a {width} px cell");
    }
}

#[test]
fn stretched_runs_keep_their_box_when_drawn_from_bevys_atlas() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/fidelity/FidelityNerdSymbols.ttf").to_vec(),
        ));
    for _ in 0..3 {
        app.update();
    }
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    let geometry = |glyphs: &[CachedGlyph]| -> Vec<(Vec2, Vec2)> {
        glyphs
            .iter()
            .map(|glyph| (glyph.offset, glyph.size))
            .collect()
    };
    // Two stretched flames, one bitmap each, over one cell.
    let mut shape = |cell: Vec2, atlas: &mut UnifiedGlyphAtlas| {
        let config = TerminalRenderConfig {
            font: super::super::FontFaces::regular(font.clone()),
            sizing: TerminalSizing::Fixed {
                cell_size: cell,
                font_size: 20.0,
            },
            ..default()
        };
        let mut cx = text.context();
        let (requested, line_height) = initial(&config, 38.4);
        let raster = refine_metrics(&config, line_height, requested, &mut cx);
        let (mut shapes, mut stats) = (ShapeCaches::default(), TerminalStats::default());
        let mut context = ShapeContext {
            layout: RunLayout {
                config: &config,
                raster,
                viewport: Vec2::splat(8192.0),
            },
            cx: &mut cx,
            shapes: &mut shapes,
            atlas,
            stats: &mut stats,
        };
        let run = Run {
            text: "\u{e0c0}\u{e0c0}",
            face: Face::Regular,
            columns: 1,
        };
        let glyphs = cached_shape(&mut context, run).into_owned();
        let hit = geometry(&cached_shape(&mut context, run));
        assert_eq!(hit, geometry(&glyphs), "a shape cache hit keeps the box");
        assert!(context.cx.failure.is_none() && glyphs.len() == 2);
        glyphs
    };
    // Without room in the atlas the flames are drawn from Bevy's atlas in
    // the boxes the atlas would have drawn them in.
    let cell = Vec2::new(30.0, 40.0);
    let mut atlas = UnifiedGlyphAtlas::default();
    let stored = shape(cell, &mut atlas);
    assert!(stored.iter().all(|glyph| glyph.texture == atlas.id));
    let mut full = UnifiedGlyphAtlas {
        cursor: UVec2::splat(GLYPH_ATLAS_SIZE / 4 - 2),
        ..default()
    };
    let unstored = shape(cell, &mut full);
    assert!(full.overflowed && full.glyphs.is_empty());
    assert!(unstored.iter().all(|glyph| glyph.texture != full.id));
    assert_eq!(geometry(&unstored), geometry(&stored));
    for (unstored, stored) in unstored.iter().zip(&stored) {
        let (a, b) = (unstored.ink, stored.ink);
        assert!((a.left - b.left).abs() <= 2.0 && (a.right - b.right).abs() <= 2.0);
        assert!(a.right > a.left + 4.0, "the ink is in drawn pixels: {a:?}");
    }
    // A box wider than the largest atlas fills its cell, and does not ask
    // for a larger atlas.
    let wide = Vec2::new(4200.0, 40.0);
    let mut atlas = UnifiedGlyphAtlas::default();
    let glyphs = shape(wide, &mut atlas);
    assert!(!atlas.overflowed && atlas.glyphs.is_empty());
    let left = glyphs.iter().map(|glyph| glyph.offset.x).reduce(f32::min);
    let right = (glyphs.iter())
        .map(|glyph| glyph.offset.x + glyph.size.x)
        .reduce(f32::max);
    assert_eq!((left, right), (Some(0.0), Some(wide.x)));
    for glyph in &glyphs {
        assert_eq!(glyph.size.y, wide.y);
        assert!(glyph.ink.right > glyph.size.x / 2.0, "{:?}", glyph.ink);
    }
}

#[test]
fn stretched_glyphs_drawn_from_bevys_atlas_sample_only_their_ink() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/fidelity/FidelityNerdSymbols.ttf").to_vec(),
        ));
    for _ in 0..3 {
        app.update();
    }
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    // One stretched flame in a cell wider than the largest atlas, so it is
    // always drawn from Bevy's atlas.
    let config = TerminalRenderConfig {
        font: super::super::FontFaces::regular(font),
        sizing: TerminalSizing::Fixed {
            cell_size: Vec2::new(4200.0, 40.0),
            font_size: 20.0,
        },
        ..default()
    };
    let shape = |text: &mut TextResources| {
        let mut cx = text.context();
        let (requested, line_height) = initial(&config, 38.4);
        let raster = refine_metrics(&config, line_height, requested, &mut cx);
        let (mut shapes, mut stats) = (ShapeCaches::default(), TerminalStats::default());
        let mut atlas = UnifiedGlyphAtlas::default();
        let mut context = ShapeContext {
            layout: RunLayout {
                config: &config,
                raster,
                viewport: Vec2::splat(8192.0),
            },
            cx: &mut cx,
            shapes: &mut shapes,
            atlas: &mut atlas,
            stats: &mut stats,
        };
        let run = Run {
            text: "\u{e0c0}",
            face: Face::Regular,
            columns: 1,
        };
        let glyphs = cached_shape(&mut context, run).into_owned();
        assert!(context.cx.failure.is_none() && atlas.glyphs.is_empty());
        let Ok([glyph]) = <[CachedGlyph; 1]>::try_from(glyphs) else {
            panic!("one bitmap");
        };
        glyph
    };
    // The texels the flame is drawn from, in Bevy's atlas.
    let drawn = shape(&mut text);
    let mut image = text.images.get_mut(drawn.texture).unwrap();
    let atlas = Vec2::new(image.width() as f32, image.height() as f32);
    let rect = Rect::new(
        drawn.uv.x * atlas.x,
        drawn.uv.y * atlas.y,
        drawn.uv.z * atlas.x,
        drawn.uv.w * atlas.y,
    );
    assert!(rect.min.x > 0.0 && rect.min.y > 0.0, "{rect:?}");
    // Clearing its outer columns and rows pads the bitmap with transparent
    // texels; it is measured, and so drawn, by its remaining ink only.
    let stride = image.width() as usize;
    let data = image.data.as_mut().unwrap();
    let mut ink: Option<Rect> = None;
    for y in rect.min.y as usize..rect.max.y as usize {
        for x in rect.min.x as usize..rect.max.x as usize {
            let alpha = &mut data[(y * stride + x) * 4 + 3];
            if x < rect.min.x as usize + 3 || y < rect.min.y as usize + 2 {
                *alpha = 0;
            } else if *alpha > 0 {
                let texel = Rect::new(x as f32, y as f32, x as f32 + 1.0, y as f32 + 1.0);
                ink = Some(ink.map_or(texel, |ink| ink.union(texel)));
            }
        }
    }
    drop(image);
    let ink = ink.unwrap();
    assert!(
        ink.min.x > rect.min.x && ink.min.y > rect.min.y,
        "{ink:?} in {rect:?}"
    );
    let cropped = shape(&mut text);
    assert_eq!(cropped.texture, drawn.texture);
    let expected = Vec4::new(
        ink.min.x / atlas.x,
        ink.min.y / atlas.y,
        ink.max.x / atlas.x,
        ink.max.y / atlas.y,
    );
    assert_eq!(cropped.uv, expected, "{ink:?} in {rect:?}");
    // The cropped ink is still stretched over the whole cell.
    assert_eq!((cropped.offset.x, cropped.size), (0.0, drawn.size));
}

#[test]
fn a_scene_draws_only_from_live_textures_after_bevys_atlases_are_cleared() {
    let mut app = text_app();
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/fidelity/FidelityNerdSymbols.ttf").to_vec(),
        ));
    let mut terminal = TerminalGrid::new((1, 1));
    write_text(&mut terminal, "\u{e0c0}");
    // The stretched flame is wider than the largest atlas, so it is drawn
    // from Bevy's.
    let config = TerminalRenderConfig {
        font: super::super::FontFaces::regular(font),
        sizing: TerminalSizing::Fixed {
            cell_size: Vec2::new(4200.0, 40.0),
            font_size: 20.0,
        },
        ..default()
    };
    let entity = app.world_mut().spawn((terminal, config)).id();
    for _ in 0..4 {
        app.update();
    }
    let foreign_textures_live = |app: &mut App| -> Vec<bool> {
        let scene = take_queued(app.world_mut(), entity).expect("a scene");
        let images = app.world().resource::<Assets<Image>>();
        let foreign = scene.batches.iter().filter(|b| b.texture != scene.atlas);
        foreign.map(|b| images.contains(b.texture)).collect()
    };
    assert_eq!(foreign_textures_live(&mut app), [true]);

    app.world_mut().resource_mut::<FontAtlasSet>().clear();
    for _ in 0..4 {
        app.update();
    }
    let mut config = app
        .world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap();
    config.theme.foreground = Color::srgb(1.0, 0.0, 0.0);
    app.update();
    let live = foreign_textures_live(&mut app);
    assert!(
        !live.is_empty() && live.iter().all(|live| *live),
        "{live:?}"
    );
}

#[test]
fn failed_advance_discards_previous_measurement_and_pending_content() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .to_vec(),
        ));
    let mut grid = TerminalGrid::new((4, 2));
    write_text(&mut grid, "test");
    let config = TerminalRenderConfig {
        font: super::super::FontFaces::regular(font),
        sizing: TerminalSizing::font(20.0),
        ..default()
    };
    let entity = app.world_mut().spawn((grid.clone(), config.clone())).id();
    for _ in 0..3 {
        app.update();
    }
    let output = app.world().get::<TerminalTexture>(entity).unwrap().clone();
    assert!(output.measured().is_some());
    let mut state = app
        .world_mut()
        .entity_mut(entity)
        .take::<BatchMainState>()
        .unwrap();
    assert!(state.measure.raster.is_some());
    assert!(state.drawn_revision().is_some());
    let output_id = state.output.id();
    let mut queue = std::mem::take(&mut *app.world_mut().resource_mut::<SceneQueue>());
    assert!(queue.scene(output_id).is_some());
    let missing = app.world().resource::<Assets<Font>>().reserve_handle();
    let unavailable = TerminalRenderConfig {
        font: super::super::FontFaces::regular(missing),
        ..config.clone()
    };
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    let mut stats = TerminalStats::default();
    // A font change resets the measurement before the terminal syncs.
    state.measure = FontMeasurement::default();
    let result = sync_terminal(
        &grid,
        SyncInput {
            config: &unavailable,
            config_changed: true,
            elapsed: 0.0,
            texture_limit: 8192,
        },
        &mut state,
        &mut stats,
        &mut text,
        &mut queue,
    );
    assert!(matches!(
        result,
        Err(SyncError::Shaping(ShapingFailure::Advance { .. }))
    ));
    // Apply the same invalidation boundary as the outer Bevy system.
    state.invalidate(&mut queue);
    assert!(state.measure.raster.is_none());
    assert!(state.drawn_revision().is_none());
    assert!(queue.scene(output_id).is_none());

    // A successful retry must rebuild even if the effective geometry equals
    // the old geometry and no further configuration event arrives.
    let geometry = sync_terminal(
        &grid,
        SyncInput {
            config: &config,
            config_changed: false,
            elapsed: 0.0,
            texture_limit: 8192,
        },
        &mut state,
        &mut stats,
        &mut text,
        &mut queue,
    )
    .unwrap();
    assert_eq!(geometry.as_ref(), output.measured());
    assert!(state.measure.raster.is_some());
    assert!(queue.scene(output_id).unwrap().clear.is_some());
    assert!(stats.shape_misses > 0);
}

/// A scene that failed to shape is not rebuilt, even when it also filled the
/// atlas: the atlas is not restarted for it, nothing is submitted, and the
/// next update draws.
#[test]
fn a_failed_scene_that_overflows_the_atlas_is_not_rebuilt() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let mut grid = TerminalGrid::new((2, 1));
    write_text(&mut grid, "A");
    let entity = app.world_mut().spawn(grid.clone()).id();
    for _ in 0..4 {
        app.update();
    }
    let config = app
        .world()
        .get::<TerminalRenderConfig>(entity)
        .unwrap()
        .clone();
    let mut state = app
        .world_mut()
        .entity_mut(entity)
        .take::<BatchMainState>()
        .unwrap();
    let output = state.output.id();
    let mut queue = std::mem::take(&mut *app.world_mut().resource_mut::<SceneQueue>());
    queue.scenes.clear();
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    // "A" is shaped again from a Bevy atlas that has gone, while a sprite
    // finds no room left in the terminal's atlas.
    let atlases = text.font_atlas_set.values().flatten();
    let textures: Vec<_> = atlases.map(|atlas| atlas.texture.id()).collect();
    let removed: Vec<_> = (textures.into_iter())
        .map(|id| (id, text.images.remove(id).unwrap()))
        .collect();
    assert!(!removed.is_empty());
    state.shapes.clear();
    let size = state.glyph_atlas.size;
    assert!(size < GLYPH_ATLAS_SIZE, "the atlas could grow");
    state.glyph_atlas.cursor = UVec2::new(1, size - 4);
    state.glyph_atlas.row_height = 3;
    grid.set_cell((1, 0), &TerminalCell::new("\u{2592}"));
    let input = || SyncInput {
        config: &config,
        config_changed: false,
        elapsed: 0.0,
        texture_limit: 8192,
    };
    let mut stats = TerminalStats::default();
    let result = sync_terminal(
        &grid,
        input(),
        &mut state,
        &mut stats,
        &mut text,
        &mut queue,
    );
    assert!(matches!(result, Err(SyncError::Shaping(_))), "{result:?}");
    assert_eq!(state.glyph_atlas.size, size, "the atlas was not restarted");
    assert!(!state.glyph_atlas.overflowed);
    assert!(queue.scene(output).is_none());

    state.invalidate(&mut queue);
    for (id, image) in removed {
        text.images.insert(id, image).unwrap();
    }
    let result = sync_terminal(
        &grid,
        input(),
        &mut state,
        &mut stats,
        &mut text,
        &mut queue,
    );
    assert!(matches!(result, Ok(Some(_))), "{result:?}");
    assert!(queue.scene(output).is_some());
}

#[test]
fn the_output_image_is_resized_against_its_real_size() {
    let mut app = text_app();
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .to_vec(),
        ));
    let mut terminal = TerminalGrid::new((4, 2));
    write_text(&mut terminal, "test");
    let entity = app
        .world_mut()
        .spawn((
            terminal,
            TerminalRenderConfig {
                font: super::super::FontFaces::regular(font),
                sizing: TerminalSizing::font(20.0),
                ..default()
            },
        ))
        .id();
    for _ in 0..3 {
        app.update();
    }
    let texture = app.world().get::<TerminalTexture>(entity).unwrap().clone();
    let size = texture.measured().unwrap().size();
    let image_size = |app: &App| {
        app.world()
            .resource::<Assets<Image>>()
            .get(texture.image.id())
            .unwrap()
            .size()
    };
    assert_eq!(image_size(&app), size);
    // The image is left at another size than the published one, as a scene
    // that failed after resizing it once did; the next scene restores it.
    app.world_mut()
        .resource_mut::<Assets<Image>>()
        .insert(texture.image.id(), make_target_image(size + UVec2::ONE))
        .unwrap();
    write_text(&mut grid(&mut app, entity), "more");
    app.update();
    assert_eq!(image_size(&app), size);
}

#[test]
fn a_restored_output_image_is_drawn_whole() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((2, 2));
    terminal.set_cell((0, 0), &TerminalCell::new("█"));
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    drain_pending(&mut app);
    let texture = app.world().get::<TerminalTexture>(entity).unwrap().clone();
    let size = texture.measured().unwrap().size();
    // An image of another size takes the place of the drawn one.
    app.world_mut()
        .resource_mut::<Assets<Image>>()
        .insert(texture.image.id(), make_target_image(size + UVec2::ONE))
        .unwrap();
    app.update();
    grid(&mut app, entity).set_cell((0, 1), &TerminalCell::new("█"));
    app.update();
    let images = app.world().resource::<Assets<Image>>();
    assert_eq!(images.get(texture.image.id()).unwrap().size(), size);
    let stats = app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.glyph_quads, 2, "the new image shows both blocks");
}

#[test]
fn idle_output_is_stable_and_application_ui_is_untouched() {
    #[derive(Resource, Default)]
    struct Changes(usize);
    let mut app = text_app();
    app.init_resource::<Changes>().add_systems(
        PostUpdate,
        (|changed: Query<Entity, Changed<TerminalTexture>>, mut changes: ResMut<Changes>| {
            changes.0 += changed.iter().count();
        })
        .after(super::super::TerminalSystems::Sync),
    );
    let entity = app.world_mut().spawn(TerminalGrid::new((4, 2))).id();
    for _ in 0..4 {
        app.update();
    }
    app.world_mut().resource_mut::<Changes>().0 = 0;
    for _ in 0..2 {
        app.update();
    }
    assert_eq!(app.world().resource::<Changes>().0, 0);
    // UI is application-owned even if its components share the renderer entity.
    let image_node = ImageNode::default();
    let image_handle = image_node.image.clone();
    app.world_mut().entity_mut(entity).insert((
        Node {
            width: px(123.0),
            height: px(45.0),
            ..default()
        },
        image_node,
    ));
    app.update();
    assert!(
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .measured()
            .is_some()
    );
    assert_eq!(app.world().get::<Node>(entity).unwrap().width, px(123.0));
    assert_eq!(app.world().get::<Node>(entity).unwrap().height, px(45.0));
    assert_eq!(
        app.world().get::<ImageNode>(entity).unwrap().image,
        image_handle
    );
}

/// Revisions only order one grid's changes: a grid replaced by another with
/// the same revision, by insertion or by assignment, is repainted in full.
#[test]
fn replacing_a_grid_with_equal_revision_refreshes_retained_content() {
    let mut app = text_app();
    let [mut first, mut second, mut third] = [(); 3].map(|()| TerminalGrid::new((4, 1)));
    write_text(&mut first, "AAAA");
    write_text(&mut second, "BBBB");
    write_text(&mut third, "CCCC");
    assert_eq!(first.revision(), second.revision());
    let entity = app.world_mut().spawn(first).id();
    for _ in 0..4 {
        app.update();
    }
    let handle = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .image
        .clone();
    // Inserting another grid repaints everything...
    drain_pending(&mut app);
    app.world_mut().entity_mut(entity).insert(second);
    app.update();
    assert!(queued(app.world(), entity).unwrap().clear.is_some());
    // ...and so does assigning one.
    drain_pending(&mut app);
    *grid(&mut app, entity) = third;
    app.update();
    assert!(queued(app.world(), entity).unwrap().clear.is_some());
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().image,
        handle
    );
}

#[test]
fn a_disabled_terminal_is_released_and_catches_up_when_enabled() {
    use bevy::ecs::entity_disabling::Disabled;
    let mut app = text_app();
    // A source's plugin added again, as two plugins that each need it do.
    app.add_plugins(super::TerminalSourcePlugin::<TerminalGrid>::default());
    let spawn = |app: &mut App| {
        let mut terminal = TerminalGrid::new((4, 2));
        write_text(&mut terminal, "text");
        let entity = app.world_mut().spawn(terminal).id();
        for _ in 0..4 {
            app.update();
        }
        entity
    };
    let (kept, dropped) = (spawn(&mut app), spawn(&mut app));
    let mut pending = PendingBatchScenes::default();
    collect_batch_scenes(app.world_mut(), &mut pending);
    assert_eq!(pending.scenes.len(), 2);
    let cell = |app: &App| {
        let texture = app.world().get::<TerminalTexture>(kept).unwrap();
        texture.measured().unwrap().physical_cell_size()
    };
    let before = cell(&app);

    app.world_mut().entity_mut(kept).insert(Disabled);
    app.world_mut().entity_mut(dropped).insert(Disabled);
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(kept)
        .unwrap()
        .sizing = TerminalSizing::FitCellWidth(Vec2::new(22.0, 40.0));
    for _ in 0..3 {
        app.update();
    }
    app.world_mut().despawn(dropped);
    app.world_mut().entity_mut(kept).remove::<Disabled>();
    for _ in 0..3 {
        app.update();
    }
    collect_batch_scenes(app.world_mut(), &mut pending);
    assert_eq!(pending.released_atlases.len(), 1, "its atlas is freed");
    assert_eq!(cell(&app).x, before.x * 2.0, "the new sizing is drawn");

    // A terminal that had failed is tried again with what changed meanwhile.
    let sizing = |app: &mut App, sizing| {
        let mut config = app.world_mut().get_mut::<TerminalRenderConfig>(kept);
        config.as_mut().unwrap().sizing = sizing;
        for _ in 0..3 {
            app.update();
        }
    };
    sizing(&mut app, TerminalSizing::FitCellWidth(Vec2::splat(5000.0)));
    let status = |app: &App| {
        app.world()
            .get::<TerminalTexture>(kept)
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(
        status(&app),
        TerminalStatus::Failed(TerminalFailure::TextureTooLarge)
    );
    app.world_mut().entity_mut(kept).insert(Disabled);
    sizing(&mut app, TerminalSizing::default());
    app.world_mut().entity_mut(kept).remove::<Disabled>();
    app.update();
    assert!(matches!(status(&app), TerminalStatus::Ready(_)));
}

#[test]
fn repeated_despawns_release_owned_images_and_pending_scenes() {
    let mut app = text_app();
    // Fontique independently prunes/reloads system-font data, which can create
    // new Bevy atlas identities. Use a persistent asset to isolate ownership.
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .to_vec(),
        ));
    let mut pending = PendingBatchScenes::default();
    let mut image_counts = Vec::new();
    for _ in 0..4 {
        let entities = std::array::from_fn::<_, 3, _>(|_| {
            let mut terminal = TerminalGrid::new((4, 2));
            write_text(&mut terminal, "text");
            app.world_mut()
                .spawn((
                    terminal,
                    TerminalRenderConfig {
                        font: super::super::FontFaces::regular(font.clone()),
                        ..default()
                    },
                ))
                .id()
        });
        for _ in 0..4 {
            app.update();
        }
        collect_batch_scenes(app.world_mut(), &mut pending);
        assert_eq!(pending.scenes.len(), entities.len());
        let owned = entities.map(|entity| {
            let state = app.world().get::<BatchMainState>(entity).unwrap();
            [state.output.id(), state.glyph_atlas.id]
        });
        for entity in entities {
            app.world_mut().despawn(entity);
        }
        for _ in 0..4 {
            app.update();
        }
        collect_batch_scenes(app.world_mut(), &mut pending);
        assert!(pending.scenes.is_empty());
        assert_eq!(pending.released_atlases.len(), 3, "their atlases are freed");
        pending.released_atlases.clear();
        let images = app.world().resource::<Assets<Image>>();
        for id in owned.into_iter().flatten() {
            assert!(
                !images.contains(id),
                "terminal-owned image must be released"
            );
        }
        // Bevy may retain its shared source font atlas after the first cycle.
        image_counts.push(images.len());
    }
    assert_eq!(image_counts[1..], [image_counts[1]; 3], "{image_counts:?}");
}

fn write_text(grid: &mut TerminalGrid, text: &str) {
    for (column, symbol) in text.chars().enumerate() {
        grid.set_cell((column as u16, 0), &TerminalCell::from(symbol));
    }
}

/// A terminal's grid, to write to between updates.
fn grid(app: &mut App, entity: Entity) -> Mut<'_, TerminalGrid> {
    app.world_mut().get_mut::<TerminalGrid>(entity).unwrap()
}

#[test]
fn paint_changes_preserve_shaping_and_repaint_content() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((6, 1));
    write_text(&mut terminal, "hello!");
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    let cached = app
        .world()
        .get::<BatchMainState>(entity)
        .unwrap()
        .shapes
        .entries
        .len();
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .theme
        .foreground = Color::WHITE;
    app.update();
    let stats = app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.shape_misses, 0);
    assert_eq!(stats.changed_rows, 1);
    assert_eq!(
        app.world()
            .get::<BatchMainState>(entity)
            .unwrap()
            .shapes
            .entries
            .len(),
        cached
    );
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .cursor
        .blink_hz = None;
    app.update();
    assert_eq!(
        app.world()
            .get::<TerminalStats>(entity)
            .unwrap()
            .shape_misses,
        0
    );
}

#[test]
fn config_changes_rebuild_but_unrelated_changes_keep_the_shape_cache() {
    #[derive(Component)]
    struct Unrelated(u32);
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((6, 1));
    write_text(&mut terminal, "hello!");
    let entity = app.world_mut().spawn((terminal, Unrelated(0))).id();
    for _ in 0..4 {
        app.update();
    }
    // Redrawing the same content re-uses the shape cache: no misses, no rows.
    write_text(&mut grid(&mut app, entity), "hello!");
    app.update();
    let idle = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(idle.shape_misses, 0, "{idle}");
    assert_eq!(idle.changed_rows, 0);
    // Rewriting a cell with a new glyph shapes only that glyph.
    {
        let mut u = grid(&mut app, entity);
        u.set_cell((0, 0), &TerminalCell::new("Z"));
    }
    app.update();
    let one = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(one.shape_misses, 1, "{one}");
    assert_eq!(one.changed_rows, 1);

    // Touching an unrelated component and redrawing identical content: the
    // shape cache survives and nothing is rebuilt.
    app.world_mut().get_mut::<Unrelated>(entity).unwrap().0 += 1;
    write_text(&mut grid(&mut app, entity), "Zello!");
    app.update();
    let after_unrelated = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(after_unrelated.shape_misses, 0);
    assert_eq!(after_unrelated.changed_rows, 0);

    // Changing the render config re-shapes everything.
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .sizing = super::super::TerminalSizing::FitCellWidth(Vec2::new(12.0, 22.0));
    app.update();
    let after_config = *app.world().get::<TerminalStats>(entity).unwrap();
    assert!(after_config.shape_misses > 0, "{after_config}");
    assert_eq!(after_config.changed_rows, 1);
    // The font is sized to the 12 px width; the requested 22 px height is a
    // minimum that grows to the (default) font's line box.
    let size = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .measured()
        .unwrap()
        .size();
    assert_eq!(size.x, 72);
    assert!(size.y >= 22, "{size:?}");
}

#[test]
fn resizing_keeps_the_texture_handle_without_modifying_application_layout() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 2));
    write_text(&mut terminal, "abcd");
    let entity = app
        .world_mut()
        .spawn((
            terminal,
            TerminalRenderConfig {
                sizing: TerminalSizing::FitCellWidth(Vec2::new(10.0, 20.0)),
                ..default()
            },
            ImageNode::default(),
            Node::default(),
        ))
        .id();
    for _ in 0..3 {
        app.update();
    }
    let texture = app.world().get::<TerminalTexture>(entity).unwrap().clone();
    // 20 px is a minimum row height that grows to the resolved font's line box.
    let cell_height = texture.measured().unwrap().size().y / 2;
    assert!(cell_height >= 20, "{cell_height}");
    assert_eq!(
        texture.measured().unwrap().size(),
        UVec2::new(40, 2 * cell_height)
    );
    let node = app.world().get::<Node>(entity).unwrap();
    assert_eq!(node.width, Val::Auto);
    assert_eq!(node.height, Val::Auto);
    assert_eq!(
        app.world().get::<ImageNode>(entity).unwrap().image,
        ImageNode::default().image
    );

    {
        let mut update = grid(&mut app, entity);
        update.resize((8, 3));
    }
    app.update();
    let resized = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(resized.image, texture.image, "handle must stay stable");
    assert_eq!(
        resized.measured().unwrap().size(),
        UVec2::new(80, 3 * cell_height)
    );
    let image = app
        .world()
        .resource::<Assets<Image>>()
        .get(&texture.image)
        .expect("the image was reallocated in place");
    assert_eq!(image.width(), 80);
    assert_eq!(image.height(), 3 * cell_height);
    let node = app.world().get::<Node>(entity).unwrap();
    assert_eq!(node.width, Val::Auto);
    assert_eq!(node.height, Val::Auto);

    {
        let mut update = grid(&mut app, entity);
        update.resize((2, 1));
    }
    app.update();
    let shrunk = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(shrunk.image, texture.image);
    assert_eq!(
        shrunk.measured().unwrap().size(),
        UVec2::new(20, cell_height)
    );
}

#[test]
fn unrelated_font_assets_do_not_trigger_remeasurement() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 1));
    write_text(&mut terminal, "abcd");
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..3 {
        app.update();
    }
    let baseline = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(baseline.shape_misses, 0, "{baseline}");
    // Adding a font this terminal does not use must not clear its caches:
    // the next redraw of the same text shapes nothing.
    app.world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(Vec::new()));
    app.update();
    write_text(&mut grid(&mut app, entity), "abcd");
    app.update();
    let after = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(after.shape_misses, 0, "{after}");
    assert_eq!(after.changed_rows, 0);
}

#[test]
fn font_driven_cells_measure_the_embedded_font() {
    let mut app = text_app();
    let regular = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .to_vec(),
        ));
    let mut terminal = TerminalGrid::new((4, 1));
    write_text(&mut terminal, "abcd");
    let entity = app
        .world_mut()
        .spawn((
            terminal,
            TerminalRenderConfig {
                sizing: super::super::TerminalSizing::FromFont {
                    font_size: 20.0,
                    line_height: 1.0,
                },
                font: super::super::FontFaces::regular(regular),
                ..default()
            },
        ))
        .id();
    for _ in 0..4 {
        app.update();
    }
    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    // JetBrains Mono's advance is 0.6 em: 12 px wide at 20 px. Its line
    // box is 1.32 em (ascender 1020, descender 300): 26.4 px, so the cell
    // is 27 px tall.
    assert!(
        (texture.measured().unwrap().cell_size().x - 12.0).abs() < 0.05,
        "{:?}",
        texture.measured().unwrap().cell_size()
    );
    assert!(
        (texture.measured().unwrap().cell_size().y - 27.0).abs() < 0.05,
        "{:?}",
        texture.measured().unwrap().cell_size()
    );
    assert_eq!(texture.measured().unwrap().size(), UVec2::new(48, 27));
    assert_eq!(
        grid_for(
            Vec2::new(125.0, 60.0),
            texture.measured().unwrap().cell_size()
        ),
        GridSize::new(10, 2)
    );

    // Zoom: a larger font grows the cell and the texture (same handle).
    let handle = texture.image.clone();
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .sizing = super::super::TerminalSizing::font(30.0);
    app.update();
    let zoomed = app.world().get::<TerminalTexture>(entity).unwrap();
    assert!((zoomed.measured().unwrap().cell_size().x - 18.0).abs() < 0.05);
    // 30 px: 18 px advance and a 39.6 px line box, so 40 px rows.
    assert_eq!(zoomed.measured().unwrap().size(), UVec2::new(72, 40));
    assert_eq!(zoomed.image, handle);
}

#[test]
fn font_driven_cells_wait_for_a_loading_handle_before_ready() {
    let mut app = text_app();
    let regular = Handle::<Font>::from(bevy::asset::uuid::Uuid::from_u128(0x5241_5454_5901));
    let entity = app
        .world_mut()
        .spawn((
            TerminalGrid::new((4, 1)),
            TerminalRenderConfig {
                sizing: super::super::TerminalSizing::FromFont {
                    font_size: 20.0,
                    line_height: 1.0,
                },
                font: super::super::FontFaces::regular(regular.clone()),
                ..default()
            },
        ))
        .id();

    for _ in 0..2 {
        app.update();
    }
    assert!(
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .measured()
            .is_none()
    );
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    assert!(state.measure.advance.is_none());
    assert!(
        state.drawn_revision().is_none(),
        "no 1x1 scene may be published"
    );

    app.world_mut()
        .resource_mut::<Assets<Font>>()
        .insert(
            regular.id(),
            Font::from_bytes(
                include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                    .to_vec(),
            ),
        )
        .expect("the pending font id is unused");
    for _ in 0..3 {
        app.update();
    }

    assert!(
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .measured()
            .is_some()
    );
    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    assert!((texture.measured().unwrap().cell_size().x - 12.0).abs() < 0.05);
    assert!((texture.measured().unwrap().cell_size().y - 27.0).abs() < 0.05);
    assert_eq!(texture.measured().unwrap().size(), UVec2::new(48, 27));
}

#[test]
fn ready_terminal_exposes_font_failure_and_recovers_with_the_same_image() {
    let mut app = text_app();
    let bytes = include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf");
    let regular = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(bytes.to_vec()));
    let entity = app
        .world_mut()
        .spawn((
            TerminalGrid::new((4, 1)),
            TerminalRenderConfig {
                font: super::super::FontFaces::regular(regular),
                ..default()
            },
        ))
        .id();
    for _ in 0..4 {
        app.update();
    }
    let image = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .image
        .clone();
    let initial = *app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .measured()
        .unwrap();
    let mut pending = PendingBatchScenes::default();
    collect_batch_scenes(app.world_mut(), &mut pending);
    assert_eq!(pending.scenes.len(), 1);
    let replacement = app.world().resource::<Assets<Font>>().reserve_handle();
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .font = super::super::FontFaces::regular(replacement.clone());
    app.update();
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().status,
        TerminalStatus::Loading
    );
    collect_batch_scenes(app.world_mut(), &mut pending);
    // The old payload cannot render after a font switch: it is withdrawn,
    // keeping only the atlas entries it carried.
    let old = &pending.scenes[&image.id()];
    assert!(old.instances.is_empty() && old.batches.is_empty());
    assert!(old.clear.is_none() && old.submission.is_none());
    app.world_mut()
        .resource_mut::<Assets<Font>>()
        .insert(replacement.id(), Font::from_bytes(Vec::new()))
        .unwrap();
    for _ in 0..3 {
        app.update();
    }
    let failed = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        failed.status,
        TerminalStatus::Failed(TerminalFailure::FontFailed)
    );
    assert!(failed.measured().is_none());
    assert_eq!(failed.image, image);
    assert!(queued(app.world(), entity).is_none());

    // Bevy 0.19 registers new asset IDs, not data replaced under an already
    // registered ID. Recover a malformed asset by selecting a fresh handle.
    let recovered_font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(bytes.to_vec()));
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .font = super::super::FontFaces::regular(recovered_font);
    for _ in 0..4 {
        app.update();
    }
    let recovered = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .measured()
        .unwrap();
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().image,
        image
    );
    assert_eq!(recovered.cell_size(), initial.cell_size());
}

#[test]
fn late_family_registration_invalidates_previously_shaped_fallbacks() {
    let mut app = text_app();
    let regular = app.world().resource::<Assets<Font>>().reserve_handle();
    // Bevy registers assets under both their embedded family and this unique
    // alias. The alias makes the test independent of installed system fonts.
    let family = bevy::text::FontSource::Family(format!("asset_id:{:?}", regular.id()).into());
    let mut terminal = TerminalGrid::new((4, 1));
    write_text(&mut terminal, "text");
    let entity = app
        .world_mut()
        .spawn((
            terminal,
            TerminalRenderConfig {
                font: super::super::FontFaces::regular(family),
                ..default()
            },
        ))
        .id();
    for _ in 0..4 {
        app.update();
    }
    drain_pending(&mut app);
    app.world_mut()
        .resource_mut::<Assets<Font>>()
        .insert(
            regular.id(),
            Font::from_bytes(
                include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                    .to_vec(),
            ),
        )
        .unwrap();
    let mut misses = 0;
    for _ in 0..4 {
        app.update();
        misses += app
            .world()
            .get::<TerminalStats>(entity)
            .unwrap()
            .shape_misses;
    }
    assert!(
        misses > 0,
        "registration must invalidate the unchanged text's fallback shapes"
    );
    assert!(
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .measured()
            .is_some()
    );
}

fn glyph(offset_x: f32, columns: &[u32]) -> CachedGlyph {
    CachedGlyph {
        texture: AssetId::default(),
        offset: Vec2::new(offset_x, 0.0),
        size: Vec2::new(columns.len() as f32, 10.0),
        uv: Vec4::ZERO,
        alpha_mask: true,
        ink: super::metrics::InkSpan::of_columns(columns.iter().map(|column| *column > 0)),
    }
}

#[test]
fn text_keeps_its_bearings_except_at_the_texture_edges() {
    // Inside the texture, overhangs and wide runs keep their bearings.
    assert_eq!(edge_shift(&[glyph(-2.0, &[9; 8])], 11.0, 110.0), 0.0);
    assert_eq!(edge_shift(&[glyph(6.0, &[9; 15])], 11.0, 110.0), 0.0);
    // Ink crossing the first column's left edge is pushed right...
    assert_eq!(edge_shift(&[glyph(-2.0, &[9; 8])], 0.0, 110.0), 2.0);
    // ...and ink crossing the last column's right edge is pushed left.
    assert_eq!(edge_shift(&[glyph(6.0, &[9; 8])], 99.0, 110.0), -3.0);
    // Transparent columns are not ink.
    assert_eq!(edge_shift(&[glyph(-2.0, &[0, 0, 9, 9])], 0.0, 110.0), 0.0);
    // A run wider than the texture keeps its place; blank runs never move.
    assert_eq!(edge_shift(&[glyph(-3.0, &[9; 15])], 0.0, 11.0), 0.0);
    assert_eq!(edge_shift(&[glyph(-3.0, &[0, 0])], 0.0, 11.0), 0.0);
    // A combined run moves as one unit.
    assert_eq!(
        edge_shift(
            &[glyph(-1.0, &[2, 2]), glyph(1.0, &[10, 19, 1])],
            0.0,
            110.0
        ),
        1.0
    );
}

#[test]
fn symbols_before_blank_cells_may_spread_into_them() {
    let row = |text: &str| -> Vec<TerminalCell> { text.chars().map(TerminalCell::from).collect() };
    // A symbol before a space spreads; before text or at the row's end it does not.
    assert_eq!(visual_columns(&row("→ "), 0, 1), 2);
    assert_eq!(visual_columns(&row("→x"), 0, 1), 1);
    assert_eq!(visual_columns(&row("→"), 0, 1), 1);
    assert_eq!(visual_columns(&row(" →"), 1, 1), 1);
    // Runs of symbols stay one cell each so they keep their alignment...
    assert_eq!(visual_columns(&row("→→ "), 1, 1), 1);
    // ...unless the previous symbol is a Powerline graphic.
    assert_eq!(visual_columns(&row("\u{e0b0}→ "), 1, 1), 2);
    // Ordinary text and declared wide cells keep their occupancy.
    assert_eq!(visual_columns(&row("W "), 0, 1), 1);
    assert_eq!(visual_columns(&row("∑ "), 0, 1), 1);
    let wide = [
        TerminalCell::wide("🙂", 2),
        TerminalCell::new(" "),
        TerminalCell::new(" "),
    ];
    assert_eq!(visual_columns(&wide, 0, 2), 2);
    assert!(is_symbol("🙂") && is_symbol("↔") && is_symbol("★") && is_symbol("\u{e0b0}"));
    assert!(!is_symbol("∑") && !is_symbol("◆") && !is_symbol("⣿") && !is_symbol("─"));
}

#[test]
fn snapping_and_clipping_keep_glyphs_that_fit_inside_their_cell() {
    let cell = pixel_rect(22.0, 40.0, 11.0, 20.0);
    // A glyph that fits mathematically survives snapping intact.
    let glyph = pixel_rect(22.0, 40.0, 11.0, 20.0);
    let (clipped, _) = clip_glyph_to_row(glyph, Vec4::new(0.0, 0.0, 1.0, 1.0), cell).unwrap();
    assert_eq!(snap_geometry(clipped), IRect::new(22, 40, 33, 60));
    // A glyph a pixel below the cell loses exactly that pixel row and its UVs.
    let glyph = pixel_rect(22.0, 41.0, 11.0, 20.0);
    let (clipped, uv) = clip_glyph_to_row(glyph, Vec4::new(0.0, 0.0, 1.0, 1.0), cell).unwrap();
    assert_eq!(clipped.height(), 19.0);
    assert!((uv.w - 0.95).abs() < 1e-6, "{uv:?}");
    // Halves snap consistently: a rectangle at .5 keeps its size.
    let snapped = snap_geometry(pixel_rect(0.5, -0.5, 4.0, 4.0));
    assert_eq!(snapped, IRect::new(1, 0, 5, 4));
}

#[test]
fn grid_and_scale_helpers() {
    assert_eq!(
        grid_for(Vec2::new(10.0, 5.0), Vec2::splat(0.5)),
        GridSize::new(20, 10)
    );
    assert_eq!(
        grid_for(Vec2::new(f32::NAN, f32::INFINITY), Vec2::ONE),
        GridSize::new(1, 1)
    );
    let largest = grid_for(Vec2::splat(f32::MAX), Vec2::splat(f32::MIN_POSITIVE));
    assert!(largest.area() <= TerminalGrid::MAX_CELLS);
    assert!(largest.width > 0 && largest.height > 0);
    assert_eq!(
        grid_for(Vec2::new(805.0, 245.0), Vec2::new(10.0, 20.0)),
        GridSize::new(80, 12)
    );
    assert_eq!(
        grid_for(Vec2::ZERO, Vec2::new(10.0, 20.0)),
        GridSize::new(1, 1)
    );
    // Each axis on its own: alone, an infinite size has no budget and fits
    // one cell; a measured cell's texture is one, and infinity fills it.
    // Sizes past the texture fill it; negative, zero and NaN fit one cell.
    let cell = CellGeometry {
        physical_size: Vec2::new(10.0, 20.0),
        raster_scale: 1.0,
        texture_limit: 100,
    };
    let (inf, nan, neg) = (f32::INFINITY, f32::NAN, f32::NEG_INFINITY);
    let columns = [
        (55.0, 5, 5),
        (49.99, 4, 4),
        (150.0, 15, 10),
        (0.0, 1, 1),
        (-5.0, 1, 1),
        (nan, 1, 1),
        (inf, 1, 10),
        (neg, 1, 1),
    ];
    let rows = [
        (45.0, 2, 2),
        (39.99, 1, 1),
        (150.0, 7, 5),
        (0.0, 1, 1),
        (-5.0, 1, 1),
        (nan, 1, 1),
        (inf, 1, 5),
        (neg, 1, 1),
    ];
    for (x, alone_x, measured_x) in columns {
        for (y, alone_y, measured_y) in rows {
            let size = Vec2::new(x, y);
            let alone = grid_for(size, cell.physical_size());
            assert_eq!(alone, GridSize::new(alone_x, alone_y), "{size}");
            let measured = GridSize::new(measured_x, measured_y);
            assert_eq!(cell.grid_for(size), measured, "{size}");
        }
    }
    // A texture budget larger than any grid still bounds the total cells.
    let unbounded = CellGeometry {
        physical_size: Vec2::ONE,
        raster_scale: 1.0,
        texture_limit: u32::MAX,
    };
    let filled = unbounded.grid_for(Vec2::INFINITY);
    assert!(
        filled.area() <= TerminalGrid::MAX_CELLS && filled.width > 1,
        "{filled:?}"
    );
}

/// Stats count quads by the pass painting them: an opaque block is drawn in
/// the glyph pass and a partial repaint's row clear in the background pass;
/// quads of one texture split into batches where their blending changes.
#[test]
fn stats_count_paint_passes_and_batches_split_on_blending() {
    let mut app = text_app();
    let entity = app.world_mut().spawn(TerminalGrid::new((4, 2))).id();
    for _ in 0..4 {
        app.update();
    }
    drain_pending(&mut app);
    let mut blocks = TerminalGrid::new((4, 2));
    blocks.set_cursor_visible(false);
    blocks.set_cell((0, 0), &TerminalCell::new("█"));
    app.world_mut().entity_mut(entity).insert(blocks);
    app.update();
    assert!(queued(app.world(), entity).unwrap().clear.is_some());
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    let counts = |stats: TerminalStats| (stats.solid_quads, stats.glyph_quads, stats.draw_batches);
    assert_eq!(counts(stats), (0, 1, 1), "{stats}");

    drain_pending(&mut app);
    grid(&mut app, entity).set_cell((1, 0), &TerminalCell::new("█"));
    app.update();
    let scene = queued(app.world(), entity).unwrap();
    assert!(scene.clear.is_none());
    assert!(
        scene
            .batches
            .iter()
            .all(|batch| batch.texture == scene.atlas)
    );
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(counts(stats), (1, 2, 2), "{stats}");
}

#[test]
fn missing_text_resources_never_report_measured_geometry() {
    let mut app = test_app();
    let entity = app.world_mut().spawn(TerminalGrid::new((2, 1))).id();
    app.update();
    let output = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        output.status,
        TerminalStatus::Failed(TerminalFailure::MissingTextResources)
    );
    assert!(output.measured().is_none());
}

#[test]
fn invalid_and_oversized_geometry_is_observable_and_can_recover() {
    let mut app = text_app();
    let entity = app
        .world_mut()
        .spawn((
            TerminalGrid::new((80, 24)),
            TerminalRenderConfig {
                sizing: TerminalSizing::Fixed {
                    cell_size: Vec2::splat(f32::NAN),
                    font_size: 12.0,
                },
                ..default()
            },
        ))
        .id();
    app.update();
    let initial = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        initial.status,
        TerminalStatus::Failed(TerminalFailure::InvalidSizing)
    );
    let image = initial.image.clone();
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .sizing = TerminalSizing::Fixed {
        cell_size: Vec2::splat(10000.0),
        font_size: 12.0,
    };
    app.update();
    let output = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        output.status,
        TerminalStatus::Failed(TerminalFailure::TextureTooLarge)
    );
    assert!(
        app.world()
            .resource::<Assets<Image>>()
            .get(&image)
            .unwrap()
            .width()
            <= 8192
    );
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .sizing = TerminalSizing::default();
    for _ in 0..3 {
        app.update();
    }
    let output = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .measured()
        .unwrap();
    assert!(output.cell_size().cmpgt(Vec2::ZERO).all());
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().image,
        image
    );
}

#[test]
fn a_grid_too_large_is_still_measured_and_fits_in_one_step() {
    let mut app = text_app();
    // A thousand columns exceed any texture before a font is measured.
    let entity = app.world_mut().spawn(TerminalGrid::new((1000, 10))).id();
    for _ in 0..3 {
        app.update();
    }
    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        texture.status,
        TerminalStatus::Failed(TerminalFailure::TextureTooLarge)
    );
    let cell = *texture.cell().expect("the cell is measured all the same");
    // As many whole cells as a texture holds, each way.
    let grid = cell.grid_for(Vec2::splat(1e6));
    let most = (Vec2::splat(8192.0) / cell.physical_size()).floor();
    assert_eq!(grid, GridSize::new(most.x as u16, most.y as u16));
    assert_eq!(cell.grid_for(Vec2::INFINITY), grid);
    assert!(grid.width < 1000 && grid.height > 100, "{grid:?}");
    app.world_mut()
        .get_mut::<TerminalGrid>(entity)
        .unwrap()
        .resize(grid);
    app.update();
    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    let geometry = texture.measured().expect("the fitted grid is drawn");
    assert_eq!(geometry.grid(), grid);
    assert_eq!(geometry.physical_cell_size(), cell.physical_size());
    assert!(geometry.size().max_element() <= 8192);
    // A space smaller than a texture is filled as far as it reaches.
    let small = cell.physical_size() * Vec2::new(80.5, 1000.5);
    let fitted = cell.grid_for(small);
    assert_eq!(fitted.width, 80);
    assert_eq!(fitted.height, most.y.min(1000.0) as u16);
    assert_eq!(cell.grid_for(Vec2::new(-5.0, 0.0)), GridSize::new(1, 1));
    assert_eq!(texture.cell(), Some(&cell));
    // A size that is not a number fits one cell, not the largest grid.
    assert_eq!(cell.grid_for(Vec2::NAN), GridSize::new(1, 1));
    // A cell larger than a texture fits no grid, so none is offered.
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .sizing = TerminalSizing::FromFont {
        font_size: 20.0,
        line_height: 1000.0,
    };
    app.update();
    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        texture.status,
        TerminalStatus::Failed(TerminalFailure::TextureTooLarge)
    );
    assert_eq!(texture.cell(), None);
}

#[test]
fn a_terminal_too_large_only_after_refining_its_cell_goes_idle() {
    let mut app = text_app();
    // 387 rows fit the requested 20 px cell, but not the cell refined to fit
    // the font.
    let entity = app.world_mut().spawn(TerminalGrid::new((5, 387))).id();
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().status,
        TerminalStatus::Failed(TerminalFailure::TextureTooLarge)
    );
    app.update();
    assert_eq!(
        *app.world().get::<TerminalStats>(entity).unwrap(),
        TerminalStats::default()
    );
}

#[test]
fn late_consumer_observes_current_geometry_and_resizes_keep_the_image() {
    let mut app = text_app();
    let terminal = TerminalGrid::new((4, 2));
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    let initial = app.world().get::<TerminalTexture>(entity).unwrap().clone();
    assert!(initial.measured().is_some());
    {
        let mut update = grid(&mut app, entity);
        update.resize((8, 3));
    }
    // Readiness is what the last sync recorded; its grid tells it apart from
    // the live grid.
    assert_ne!(
        initial.measured().unwrap().grid(),
        app.world().get::<TerminalGrid>(entity).unwrap().size()
    );
    assert_eq!(
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .measured()
            .map(TerminalGeometry::grid),
        Some(initial.measured().unwrap().grid()),
        "until the next sync, the texture describes the previous grid"
    );
    app.update();
    let resized = app.world().get::<TerminalTexture>(entity).unwrap().clone();
    assert_eq!(resized.image, initial.image);
    assert_eq!(resized.measured().unwrap().grid(), GridSize::new(8, 3));
    assert_ne!(
        resized.measured().unwrap().size(),
        initial.measured().unwrap().size()
    );
    app.update();
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap(),
        &resized
    );
}

#[test]
fn measured_output_changes_when_only_logical_metrics_change() {
    let mut app = text_app();
    let regular = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .to_vec(),
        ));
    let entity = app
        .world_mut()
        .spawn((
            TerminalGrid::new((4, 2)),
            TerminalRenderConfig {
                sizing: super::super::TerminalSizing::FromFont {
                    font_size: 20.0,
                    line_height: 1.0,
                },
                font: super::super::FontFaces::regular(regular),
                raster: super::super::RasterConfig {
                    scale: 1.0,
                    ..default()
                },
                ..default()
            },
        ))
        .id();
    for _ in 0..3 {
        app.update();
    }
    let initial = app.world().get::<TerminalTexture>(entity).unwrap().clone();
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .raster
        .scale = 1.001;
    app.update();
    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        texture.measured().unwrap().size(),
        initial.measured().unwrap().size(),
        "physical pixels remain snapped"
    );
    assert_ne!(
        texture.measured().unwrap().cell_size(),
        initial.measured().unwrap().cell_size()
    );
    assert_ne!(
        texture.measured().unwrap().logical_size(),
        initial.measured().unwrap().logical_size()
    );
    let changed = texture.clone();
    app.update();
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap(),
        &changed
    );
}

#[test]
fn pixel_rectangles_map_exactly_to_clip_space() {
    assert_eq!(
        clip_rect(IRect::new(0, 0, 800, 480), Vec2::new(800.0, 480.0)),
        Vec4::new(-1.0, 1.0, 1.0, -1.0)
    );
    let cell = clip_rect(IRect::new(400, 240, 410, 260), Vec2::new(800.0, 480.0));
    assert!(cell.abs_diff_eq(Vec4::new(0.0, 0.0, 0.025, -1.0 / 12.0), 1e-6));
}

#[test]
fn terminal_target_uses_nearest_sampling() {
    let image = make_target_image(UVec2::new(80, 40));
    assert_eq!(image.sampler, ImageSampler::nearest());
}

#[test]
fn explicit_raster_scale_is_bounded_and_invalid_values_fall_back() {
    assert_eq!(resolve_raster_scale(1.5), 1.5);
    assert_eq!(resolve_raster_scale(0.5), 0.5);
    assert_eq!(resolve_raster_scale(0.1), 0.25);
    assert_eq!(resolve_raster_scale(16.0), 8.0);
    for scale in [f32::NAN, f32::INFINITY, 0.0, -1.0] {
        assert_eq!(resolve_raster_scale(scale), 1.0);
    }
}

#[test]
fn geometry_snaps_to_whole_pixels() {
    assert_eq!(
        snap_geometry(pixel_rect(4.5, 9.5, 1.0, 2.0)),
        IRect::new(5, 10, 6, 12)
    );
}

/// One sizing decision: cells snap to whole physical pixels, fitted fonts
/// fill the snapped width, and only fitted sizings measure the advance.
#[test]
fn initial_rasters_snap_cells_and_fit_fonts_to_them() {
    // The cell, font and height policy, and how often the advance was asked.
    let initial = |sizing, scale, advance: Result<f32, &'static str>| {
        let mut calls = 0;
        let raster = initial_raster(sizing, scale, || {
            calls += 1;
            advance
        });
        let raster = raster.map(|(raster, height)| (raster.cell_size, raster.font_size, height));
        (raster, calls)
    };
    let fixed = |cell_size, font_size| TerminalSizing::Fixed {
        cell_size,
        font_size,
    };
    let font = |font_size, line_height| TerminalSizing::FromFont {
        font_size,
        line_height,
    };
    let width = TerminalSizing::FitCellWidth;
    let unused = Err("unused");
    // Explicit sizes: half pixels round up; fonts are at least one logical,
    // then one physical pixel; nothing is measured.
    let explicit = initial(fixed(Vec2::new(10.25, 19.75), 17.5), 2.0, unused);
    assert_eq!(explicit, (Ok((Vec2::new(21.0, 40.0), 35.0, None)), 0));
    let small = fixed(Vec2::splat(0.1), 0.5);
    assert_eq!(initial(small, 4.0, unused), (Ok((Vec2::ONE, 4.0, None)), 0));
    assert_eq!(initial(small, 0.5, unused), (Ok((Vec2::ONE, 1.0, None)), 0));
    // A 0.6 em advance, below and above scale one: the font fills the
    // rounded width.
    let cell = Vec2::new(11.0, 20.0);
    for (scale, snapped) in [(0.5, Vec2::new(6.0, 10.0)), (1.5, Vec2::new(17.0, 30.0))] {
        let fitted = (snapped, snapped.x * PROBE_FONT_SIZE / 38.4, Some(1.0));
        assert_eq!(initial(width(cell), scale, Ok(38.4)), (Ok(fitted), 1));
    }
    let narrow = initial(width(Vec2::new(1.0, 20.0)), 1.0, Ok(128.0));
    assert_eq!(narrow, (Ok((Vec2::new(1.0, 20.0), 1.0, Some(1.0))), 1));
    // Font-driven cells: an 11.5 px half-em rounds to 12, refitting 23 px
    // to 24; the logical width and font are at least one before scaling.
    let refit = (Vec2::new(12.0, 1.0), 24.0, Some(1.25));
    assert_eq!(initial(font(23.0, 1.25), 1.0, Ok(32.0)), (Ok(refit), 1));
    let tight = (Vec2::new(6.0, 3.0), 3.0, Some(0.5));
    assert_eq!(initial(font(0.75, 0.5), 3.0, Ok(128.0)), (Ok(tight), 1));
    let thin = (Vec2::new(2.0, 2.0), 2.0 * PROBE_FONT_SIZE / 6.4, Some(1.0));
    assert_eq!(initial(font(1.0, 1.0), 2.0, Ok(6.4)), (Ok(thin), 1));
    // Failed measurement is the result.
    for sizing in [width(cell), font(20.0, 1.0)] {
        assert_eq!(initial(sizing, 1.0, Err("bad")), (Err("bad"), 1));
    }
}

/// The texture limit holds for the font probes rasterize, before any probe,
/// and for the refined and the kept metrics after.
#[test]
fn the_texture_limit_applies_to_the_rasterized_font() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let grid = TerminalGrid::new((1, 1));
    let entity = app.world_mut().spawn(grid.clone()).id();
    for _ in 0..4 {
        app.update();
    }
    let config = app.world().get::<TerminalRenderConfig>(entity).unwrap();
    let config = config.clone();
    let mut state = (app.world_mut().entity_mut(entity))
        .take::<BatchMainState>()
        .unwrap();
    let mut queue = std::mem::take(&mut *app.world_mut().resource_mut::<SceneQueue>());
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    let mut stats = TerminalStats::default();
    // Syncs `sizing` for a planted probe advance, from fresh metrics unless
    // they are kept.
    let mut sync = |sizing, advance, texture_limit, keep: bool| {
        if !keep {
            state.measure = FontMeasurement {
                advance: Some(advance),
                raster: None,
            };
        }
        let config = TerminalRenderConfig {
            sizing,
            ..config.clone()
        };
        let input = SyncInput {
            config: &config,
            config_changed: true,
            elapsed: 0.0,
            texture_limit,
        };
        let result = sync_terminal(&grid, input, &mut state, &mut stats, &mut text, &mut queue);
        (
            result.map(|geometry| geometry.is_some()),
            state.measure.raster,
        )
    };
    let too_large = Err(SyncError::Failed(TerminalFailure::TextureTooLarge));
    let font = |font_size, line_height| TerminalSizing::FromFont {
        font_size,
        line_height,
    };
    // A half-em advance at 9 px asks for a 4.5 px cell, which rounds to 5:
    // its fitted 10 px font is too large for 9, though 9 px was asked for.
    let (result, raster) = sync(font(9.0, 0.1), 32.0, 9, false);
    assert_eq!(result, too_large);
    assert!(raster.is_none(), "rejected before any probe");
    // 10.9 px asks for a 5.45 px cell, which rounds to 5: its 10 px font
    // fits 10, though 10.9 px was asked for.
    let (result, raster) = sync(font(10.9, 0.1), 32.0, 10, false);
    assert_eq!(result, Ok(true));
    assert_eq!(raster.map(|raster| raster.font_size), Some(10.0));
    // Kept metrics answer to the current limit: their cell fits 9, their
    // font does not.
    assert!(raster.is_some_and(|raster| raster.cell_size.max_element() <= 9.0));
    assert_eq!(sync(font(10.9, 0.1), 32.0, 9, true).0, too_large);
    // A tiny advance fits an enormous font to a one-pixel cell.
    let tiny = TerminalSizing::FitCellWidth(Vec2::new(0.01, 20.0));
    let (result, raster) = sync(tiny, 0.001, 8192, false);
    assert_eq!(result, too_large);
    assert!(raster.is_none(), "rejected before any probe");
    // A font that fits can grow its cell past the limit.
    let (result, raster) = sync(font(9.0, 2.0), 32.0, 10, false);
    assert_eq!(result, too_large);
    assert!(raster.is_some_and(|raster| raster.cell_size.y > 10.0));
}

#[test]
fn glyph_bitmaps_are_clipped_to_their_row_band() {
    let clipped = clip_glyph_to_row(
        pixel_rect(-2.0, 3.0, 16.0, 20.0),
        Vec4::new(0.1, 0.2, 0.9, 0.8),
        pixel_rect(0.0, 0.0, 100.0, 10.0),
    )
    .expect("the glyph overlaps the row");

    // Ink past the row's bottom or the texture's edge is dropped; columns
    // past the glyph's own cell are kept.
    assert_eq!(clipped.0, pixel_rect(0.0, 3.0, 14.0, 7.0));
    assert!(clipped.1.abs_diff_eq(Vec4::new(0.2, 0.2, 0.9, 0.41), 1e-6));
    let uv = Vec4::new(0.1, 0.2, 0.9, 0.8);
    let cell = pixel_rect(0.0, 0.0, 10.0, 10.0);
    let inverted = Rect {
        min: Vec2::new(5.0, 5.0),
        max: Vec2::new(1.0, 1.0),
    };
    // Disjoint, zero-sized, negative and inverted glyphs or cells clip to
    // nothing rather than dividing by an empty extent.
    for (glyph, band) in [
        (pixel_rect(20.0, 20.0, 5.0, 5.0), cell),
        (pixel_rect(2.0, 2.0, 0.0, 5.0), cell),
        (pixel_rect(2.0, 2.0, 5.0, 0.0), cell),
        (pixel_rect(2.0, 2.0, -3.0, 5.0), cell),
        (inverted, cell),
        (
            pixel_rect(2.0, 2.0, 5.0, 5.0),
            pixel_rect(0.0, 0.0, 0.0, 10.0),
        ),
        (
            pixel_rect(2.0, 2.0, 5.0, 5.0),
            pixel_rect(0.0, 0.0, 10.0, -1.0),
        ),
        (pixel_rect(2.0, 2.0, 5.0, 5.0), inverted),
    ] {
        assert_eq!(
            clip_glyph_to_row(glyph, uv, band),
            None,
            "{glyph:?} in {band:?}"
        );
    }
    // A nonempty intersection interpolates UVs linearly on both axes.
    let (clipped, clipped_uv) = clip_glyph_to_row(
        pixel_rect(0.0, 0.0, 20.0, 20.0),
        uv,
        pixel_rect(5.0, 10.0, 10.0, 5.0),
    )
    .unwrap();
    assert_eq!(clipped, pixel_rect(5.0, 10.0, 10.0, 5.0));
    assert!(
        clipped_uv.abs_diff_eq(Vec4::new(0.3, 0.5, 0.7, 0.65), 1e-6),
        "{clipped_uv:?}"
    );
}

#[test]
fn glyph_batches_preserve_paint_order_and_coalesce_adjacent_atlases() {
    let mut images = Assets::<Image>::default();
    let atlas_a = images.add(Image::default()).id();
    let atlas_b = images.add(Image::default()).id();
    let glyphs = vec![
        (atlas_a, quad(1.0)),
        (atlas_a, quad(2.0)),
        (atlas_b, quad(3.0)),
        (atlas_a, quad(4.0)),
    ];
    let mut quads = SceneQuads::with_capacity(0);
    for (texture, quad) in glyphs {
        quads.push(texture, Blend::Alpha, quad);
    }
    let SceneQuads { instances, batches } = quads;

    assert_eq!(instances.len(), 4);
    assert_eq!(batches.len(), 3);
    assert_eq!(batches[0].texture, atlas_a);
    assert_eq!((batches[0].start, batches[0].count), (0, 2));
    assert_eq!(batches[1].texture, atlas_b);
    assert_eq!((batches[1].start, batches[1].count), (2, 1));
    assert_eq!(batches[2].texture, atlas_a);
    assert_eq!((batches[2].start, batches[2].count), (3, 1));
    assert_eq!(instances[0].rect(), [1.0; 4]);
    assert_eq!(instances[1].rect(), [2.0; 4]);
    assert_eq!(instances[2].rect(), [3.0; 4]);
    assert_eq!(instances[3].rect(), [4.0; 4]);
}

#[test]
fn replacement_batches_never_address_stale_capacity() {
    let mut images = Assets::<Image>::default();
    let atlas = images.add(Image::default()).id();
    let mut quads = SceneQuads::with_capacity(32);
    quads.extend(atlas, Blend::Alpha, vec![quad(1.0); 12]);
    assert_eq!(quads.batches[0].count, 12);

    let mut quads = SceneQuads::with_capacity(32);
    quads.extend(atlas, Blend::Replace, vec![quad(2.0); 2]);
    quads.extend(atlas, Blend::Alpha, vec![quad(3.0); 3]);
    assert_eq!(quads.instances.len(), 5);
    assert_eq!((quads.batches[0].start, quads.batches[0].count), (0, 2));
    assert_eq!((quads.batches[1].start, quads.batches[1].count), (2, 3));
}

#[test]
fn empty_scene_produces_no_upload_or_draw_batch() {
    let mut images = Assets::<Image>::default();
    let atlas = images.add(Image::default()).id();
    let mut quads = SceneQuads::with_capacity(0);
    quads.extend(atlas, Blend::Alpha, []);
    let SceneQuads { instances, batches } = quads;
    assert!(instances.is_empty());
    assert!(batches.is_empty());
}

#[test]
fn unified_atlas_copies_each_bevy_glyph_once_and_reuses_its_uv() {
    let mut images = Assets::<Image>::default();
    let mut source_pixels = vec![0; 4 * 4 * 4];
    let source_offset = (4 + 1) * 4;
    source_pixels[source_offset..source_offset + 4].copy_from_slice(&[11, 22, 33, 44]);
    let source = images.add(Image::new(
        Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        source_pixels,
        GLYPH_FORMAT,
        RenderAssetUsages::MAIN_WORLD,
    ));
    let mut atlas = UnifiedGlyphAtlas::default();
    let glyph = SourceGlyph {
        texture: source.id(),
        rect: URect::new(1, 1, 2, 2),
    };
    let image = images.get(&source).unwrap();
    let first = atlas
        .cache_glyph(glyph, None, image)
        .expect("glyph should fit");
    let cursor = atlas.cursor;
    let second = atlas
        .cache_glyph(glyph, None, image)
        .expect("glyph should be cached");
    assert_eq!(first, second);
    assert_eq!(atlas.cursor, cursor);
    assert_eq!(atlas.glyphs.len(), 1);
    // Only the new entry's pixels are queued for the atlas texture.
    assert_eq!(atlas.uploads.len(), 1);
    assert_eq!(atlas.uploads[0].origin, UVec2::ONE);
    assert_eq!(atlas.uploads[0].size, UVec2::ONE);
    assert_eq!(atlas.uploads[0].pixels, [11, 22, 33, 44]);

    atlas.clear();
    assert!(atlas.glyphs.is_empty() && atlas.uploads.is_empty());
    assert_eq!(atlas.cursor, UVec2::splat(1));
    assert_eq!(atlas.row_height, 0);
}

#[test]
fn blink_phases_follow_slow_rapid_and_disabled_cursor_rates() {
    let mut config = TerminalRenderConfig {
        blink: super::super::BlinkConfig {
            slow_hz: Some(1.0),
            rapid_hz: Some(2.0),
        },
        cursor: super::super::CursorConfig {
            blink_hz: None,
            ..default()
        },
        ..default()
    };
    let visible = BlinkPhases::at(0.1, &config);
    assert!(!visible.slow_hidden && !visible.rapid_hidden && !visible.cursor_hidden);
    let hidden = BlinkPhases::at(0.3, &config);
    assert!(!hidden.slow_hidden && hidden.rapid_hidden && !hidden.cursor_hidden);

    config.cursor.blink_hz = Some(1.0);
    assert!(BlinkPhases::at(0.6, &config).cursor_hidden);
}

/// A text app with a manually driven clock, for deterministic blink tests.
fn timed_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins.build().disable::<bevy::time::TimePlugin>(),
        bevy::asset::AssetPlugin::default(),
        bevy::text::TextPlugin,
        TerminalPlugin,
    ))
    .init_asset::<Image>()
    .init_resource::<Time>();
    app
}

fn advance(app: &mut App, seconds: f32) {
    app.world_mut()
        .resource_mut::<Time>()
        .advance_by(std::time::Duration::from_secs_f32(seconds));
}

/// Consumes pending payloads the way render-world extraction would, so a
/// later partial repaint is not upgraded to a full one.
fn drain_pending(app: &mut App) {
    let mut states = app.world_mut().query::<Entity>();
    let entities: Vec<Entity> = states.iter(app.world()).collect();
    for entity in entities {
        take_queued(app.world_mut(), entity);
    }
}

#[test]
fn delayed_scenes_coalesce_completely_and_removed_renderers_release_state() {
    let mut app = text_app();
    let terminal = TerminalGrid::new((4, 3));
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    drain_pending(&mut app);
    let mut pending = PendingBatchScenes::default();
    let target = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .image
        .id();

    {
        let mut update = grid(&mut app, entity);
        update.set_cell((0, 0), &TerminalCell::new("A"));
    }
    app.update();
    collect_batch_scenes(app.world_mut(), &mut pending);
    assert!(
        pending.scenes[&target].clear.is_none(),
        "acknowledged base permits a partial repaint"
    );

    // Extraction without submission models delayed GPU assets. The next scene
    // must contain both edits, even though only the second row just changed.
    {
        let mut update = grid(&mut app, entity);
        update.set_cell((0, 1), &TerminalCell::new("B"));
    }
    app.update();
    collect_batch_scenes(app.world_mut(), &mut pending);
    assert_eq!(pending.scenes.len(), 1);
    assert!(pending.scenes[&target].clear.is_some());
    assert_eq!(
        app.world()
            .get::<BatchMainState>(entity)
            .unwrap()
            .drawn_revision(),
        Some(app.world().get::<TerminalGrid>(entity).unwrap().revision())
    );
    assert_eq!(
        app.world()
            .get::<TerminalStats>(entity)
            .unwrap()
            .changed_rows,
        3
    );
    // A change that leaves every row as drawn builds no scene, even with one
    // outstanding.
    {
        let mut update = grid(&mut app, entity);
        update.set_cursor_position((1, 1));
        update.set_cursor_position((0, 0));
    }
    app.update();
    let queued = |app: &App| {
        app.world()
            .resource::<SceneQueue>()
            .scenes
            .contains_key(&target)
    };
    assert!(!queued(&app), "an unchanged frame is not upgraded");
    // Once drawn, showing the cursor elsewhere repaints its new row alone:
    // the hidden cursor drew nothing on its old one.
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    state.submissions.acknowledge();
    {
        let mut update = grid(&mut app, entity);
        update.set_cursor_visible(true);
        update.set_cursor_position((1, 2));
    }
    app.update();
    assert!(queued(&app));
    collect_batch_scenes(app.world_mut(), &mut pending);
    assert!(pending.scenes[&target].clear.is_none());
    let stats = app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.changed_rows, 1);

    for width in [8, 2, 6] {
        {
            let mut update = grid(&mut app, entity);
            update.resize((width, 3));
        }
        app.update();
        collect_batch_scenes(app.world_mut(), &mut pending);
        assert_eq!(pending.scenes.len(), 1);
        assert!(pending.scenes[&target].clear.is_some());
        assert_eq!(
            pending.scenes[&target].destination_size,
            app.world()
                .get::<TerminalTexture>(entity)
                .unwrap()
                .measured()
                .unwrap()
                .size()
        );
    }

    app.world_mut().entity_mut(entity).remove::<TerminalGrid>();
    collect_batch_scenes(app.world_mut(), &mut pending);
    assert!(pending.scenes.is_empty());
    assert_eq!(
        pending.released_atlases.len(),
        1,
        "a removed owner's atlas is freed"
    );
    app.update();
    assert!(app.world().get::<BatchMainState>(entity).is_none());
    assert!(app.world().get::<TerminalTexture>(entity).is_none());
}

#[test]
fn blink_phases_only_rebuild_blinking_content() {
    let mut app = timed_app();
    let mut terminal = TerminalGrid::new((6, 3));
    write_text(&mut terminal, "hello!");
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }

    // No blinking cells, hidden cursor: a text/cursor phase flip is
    // invisible and must not rebuild anything.
    advance(&mut app, 0.6);
    app.update();
    let idle = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(idle.changed_rows, 0, "{idle}");

    // A visible blinking cursor dirties only its own row on a phase flip.
    {
        let mut update = grid(&mut app, entity);
        update.set_cursor_position((0, 2));
        update.set_cursor_visible(true);
    }
    app.update();
    drain_pending(&mut app);
    advance(&mut app, 0.5);
    app.update();
    let cursor_only = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(cursor_only.changed_rows, 1, "{cursor_only}");

    // A SLOW_BLINK cell's row repaints on a phase flip too, and no other.
    {
        let mut update = grid(&mut app, entity);
        let mut cell = TerminalCell::new("x");
        cell.style = TerminalStyle::new().with(StyleFlags::SLOW_BLINK);
        update.set_cell((0, 0), &cell);
    }
    app.update();
    drain_pending(&mut app);
    advance(&mut app, 0.5);
    app.update();
    let blinking = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(blinking.changed_rows, 2, "{blinking}");

    // Overwriting the only blinking cell in a partial repaint ends its
    // rebuilds: only the cursor row flips again.
    drain_pending(&mut app);
    {
        let mut update = grid(&mut app, entity);
        update.set_cell((0, 0), &TerminalCell::new("y"));
    }
    app.update();
    let repainted = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(repainted.changed_rows, 1, "a partial repaint: {repainted}");
    drain_pending(&mut app);
    advance(&mut app, 0.5);
    app.update();
    let stopped = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stopped.changed_rows, 1, "{stopped}");
}

#[test]
fn only_drawn_cursor_positions_damage_rows() {
    let mut app = timed_app();
    let entity = app.world_mut().spawn(TerminalGrid::new((4, 3))).id();
    for _ in 0..4 {
        app.update();
    }
    drain_pending(&mut app);
    let changed_rows = |app: &App| {
        app.world()
            .get::<TerminalStats>(entity)
            .unwrap()
            .changed_rows
    };
    // A hidden cursor moving as the cursor phase flips draws nothing, and
    // the flip is still recorded.
    advance(&mut app, 0.6);
    grid(&mut app, entity).set_cursor_position((1, 1));
    app.update();
    assert!(queued(app.world(), entity).is_none());
    assert_eq!(changed_rows(&app), 0);
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    assert!(
        state.retained.blink.cursor_hidden,
        "the drawn phase is kept"
    );
    let revision = app.world().get::<TerminalGrid>(entity).unwrap().revision();
    assert_eq!(state.drawn_revision(), Some(revision));
    // Showing it on its new row repaints that row alone.
    grid(&mut app, entity).set_cursor_visible(true);
    app.update();
    assert_eq!(changed_rows(&app), 1);
    drain_pending(&mut app);
    // Moving a shown cursor repaints the rows it leaves and enters.
    grid(&mut app, entity).set_cursor_position((2, 2));
    app.update();
    assert_eq!(changed_rows(&app), 2);
}

/// Statistics describe the scene submitted: a retried scene counts once, and
/// an update that fails after building content reports only its attempts.
#[test]
fn stats_count_only_the_submitted_payload() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 2));
    write_text(&mut terminal, "AB");
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    drain_pending(&mut app);
    let stats = |app: &App| *app.world().get::<TerminalStats>(entity).unwrap();
    let status = |app: &App| {
        let output = app.world().get::<TerminalTexture>(entity).unwrap();
        output.status.clone()
    };
    let payload = |stats: TerminalStats| {
        let TerminalStats {
            changed_rows,
            solid_quads,
            glyph_quads,
            draw_batches,
            ..
        } = stats;
        [changed_rows, solid_quads, glyph_quads, draw_batches]
    };

    // A row change that overflows the atlas is rebuilt in full; only that
    // final scene counts.
    {
        let mut state = app.world_mut().get_mut::<BatchMainState>(entity).unwrap();
        let size = state.glyph_atlas.size;
        assert!(size < GLYPH_ATLAS_SIZE, "the atlas can grow");
        state.glyph_atlas.cursor = UVec2::new(1, size - 4);
        state.glyph_atlas.row_height = 3;
    }
    grid(&mut app, entity).set_cell((0, 1), &TerminalCell::new("\u{2592}"));
    app.update();
    let retried = stats(&app);
    let scene = queued(app.world(), entity).expect("the retried scene");
    assert!(scene.clear.is_some(), "the retry repaints everything");
    assert_eq!(retried.changed_rows, 2, "{retried}");
    let quads = retried.solid_quads + retried.glyph_quads;
    assert_eq!(quads as usize, scene.instances.len(), "{retried}");
    drain_pending(&mut app);

    // Shaping that fails after its row was laid out submits nothing.
    let textures: Vec<_> = (app.world().resource::<FontAtlasSet>().values().flatten())
        .map(|atlas| atlas.texture.id())
        .collect();
    let mut images = app.world_mut().resource_mut::<Assets<Image>>();
    let removed: Vec<_> = (textures.into_iter())
        .map(|id| (id, images.remove(id).unwrap()))
        .collect();
    assert!(!removed.is_empty());
    (app.world_mut().get_mut::<BatchMainState>(entity).unwrap())
        .shapes
        .clear();
    grid(&mut app, entity).set_cell((2, 0), &TerminalCell::new("A"));
    app.update();
    assert_eq!(
        status(&app),
        TerminalStatus::Failed(TerminalFailure::ShapingFailed)
    );
    assert!(queued(app.world(), entity).is_none());
    let failed = stats(&app);
    assert!(
        failed.shape_misses > 0,
        "attempts stay observable: {failed}"
    );
    assert_eq!(payload(failed), [0; 4], "{failed}");

    // So does an output that cannot be sized after the scene was built: its
    // image slot is freed in the assets the update sees.
    let mut images = app.world_mut().resource_mut::<Assets<Image>>();
    for (id, image) in removed {
        images.insert(id, image).unwrap();
    }
    grid(&mut app, entity).set_cell((3, 0), &TerminalCell::new("D"));
    app.update();
    assert!(matches!(status(&app), TerminalStatus::Ready(_)));
    drain_pending(&mut app);
    let output = app
        .world()
        .get::<BatchMainState>(entity)
        .unwrap()
        .output
        .id();
    let mut other = App::new();
    other
        .add_plugins(bevy::asset::AssetPlugin::default())
        .init_asset::<Image>();
    let mut stale: Vec<Handle<Image>> = Vec::new();
    while stale.last().is_none_or(|handle| handle.id() != output) {
        assert!(stale.len() < 4096, "the output's slot is reached");
        let mut images = other.world_mut().resource_mut::<Assets<Image>>();
        stale.push(images.add(Image::default()));
    }
    drop(stale);
    other.update();
    let freed = other
        .world_mut()
        .remove_resource::<Assets<Image>>()
        .unwrap();
    *app.world_mut().resource_mut::<Assets<Image>>() = freed;
    grid(&mut app, entity).set_cell((2, 0), &TerminalCell::new("B"));
    app.update();
    assert_eq!(
        status(&app),
        TerminalStatus::Failed(TerminalFailure::OutputUnavailable)
    );
    let unpublished = stats(&app);
    assert_eq!(payload(unpublished), [0; 4], "{unpublished}");
}

#[cfg(feature = "timings")]
#[test]
fn a_failed_scene_reports_the_time_it_took() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 2));
    write_text(&mut terminal, "AB");
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    let stats = |app: &App| *app.world().get::<TerminalStats>(entity).unwrap();
    grid(&mut app, entity).set_cell((2, 0), &TerminalCell::new("A"));
    app.update();
    assert!(stats(&app).scene_ns > 0, "a drawn scene is timed");

    // "A" is shaped again from a Bevy atlas that has gone.
    let atlases = app.world().resource::<FontAtlasSet>().values().flatten();
    let textures: Vec<_> = atlases.map(|atlas| atlas.texture.id()).collect();
    let mut images = app.world_mut().resource_mut::<Assets<Image>>();
    for id in textures {
        images.remove(id).unwrap();
    }
    let mut state = app.world_mut().get_mut::<BatchMainState>(entity).unwrap();
    state.shapes.clear();
    grid(&mut app, entity).set_cell((3, 0), &TerminalCell::new("A"));
    app.update();
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().status,
        TerminalStatus::Failed(TerminalFailure::ShapingFailed)
    );
    let failed = stats(&app);
    assert!(failed.shape_misses > 0, "a scene was attempted: {failed}");
    assert!(failed.scene_ns > 0, "the failed scene took time: {failed}");
}

#[test]
fn full_rebuilds_merge_identical_backgrounds_vertically() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 3));
    for row in 0..3 {
        for column in 0..4 {
            let mut cell = TerminalCell::new(" ");
            cell.style = TerminalStyle::new().bg(crate::scene::TerminalColor::Rgb(200, 30, 30));
            terminal.set_cell((column, row), &cell);
        }
    }
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    // Force a full rebuild and check the uniform background collapsed into
    // a single quad instead of one per row.
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .sizing = super::super::TerminalSizing::FitCellWidth(Vec2::new(12.0, 22.0));
    app.update();
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.changed_rows, 3, "{stats}");
    assert_eq!(stats.solid_quads, 1, "{stats}");
}

#[test]
fn ascii_and_non_ascii_symbols_reuse_the_shape_cache() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 1));
    write_text(&mut terminal, "abéé");
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    // Re-shuffling the same symbols shapes nothing new: the ASCII fast
    // path and the map fallback both hit.
    write_text(&mut grid(&mut app, entity), "ébéa");
    app.update();
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.shape_misses, 0, "{stats}");
    assert_eq!(stats.changed_rows, 1, "{stats}");
    // A genuinely new symbol still misses once.
    write_text(&mut grid(&mut app, entity), "cbéa");
    app.update();
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.shape_misses, 1, "{stats}");
}

/// Instances are uploaded as their floats, so their layout must be what
/// `gpu::instance_layout` declares: four tightly packed fields, 52 bytes.
#[test]
fn quad_instances_are_the_shaders_52_byte_vertex_layout() {
    let instance = QuadInstance::raw(
        [1.0, 2.0, 3.0, 4.0],
        [5.0, 6.0, 7.0, 8.0],
        [9.0, 10.0, 11.0, 12.0],
        13.0,
    );
    assert_eq!(size_of::<QuadInstance>(), 52);
    assert_eq!(
        instance.floats(),
        [
            1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0
        ]
    );
}

#[test]
fn invalid_scale_settles_without_idle_redraws() {
    let mut app = text_app();
    let mut entities = Vec::new();
    for (scale, expected) in [
        (f32::NAN, 1.0),
        (f32::INFINITY, 1.0),
        (f32::NEG_INFINITY, 1.0),
        (0.0, 1.0),
        (-1.0, 1.0),
        (0.5, 0.5),
        (9.0, 8.0),
    ] {
        let mut terminal = TerminalGrid::new((4, 2));
        write_text(&mut terminal, "A");
        let entity = app
            .world_mut()
            .spawn((
                terminal,
                TerminalRenderConfig {
                    raster: super::super::RasterConfig { scale, ..default() },
                    blink: super::super::BlinkConfig {
                        slow_hz: Some(f32::NAN),
                        rapid_hz: Some(f32::INFINITY),
                    },
                    ..default()
                },
            ))
            .id();
        entities.push((entity, expected));
    }
    for _ in 0..4 {
        app.update();
    }
    for (entity, expected) in entities {
        let output = app.world().get::<TerminalTexture>(entity).unwrap();
        assert!(output.measured().is_some());
        assert_eq!(output.measured().unwrap().raster_scale(), expected);
        let generation = app
            .world()
            .get::<BatchMainState>(entity)
            .unwrap()
            .submissions
            .generation;
        for _ in 0..3 {
            // Even touching the raw component without changing its effective
            // value must not turn NaN into a perpetual invalidation.
            app.world_mut()
                .get_mut::<TerminalRenderConfig>(entity)
                .unwrap()
                .set_changed();
            app.update();
            assert_eq!(
                app.world()
                    .get::<BatchMainState>(entity)
                    .unwrap()
                    .submissions
                    .generation,
                generation
            );
            assert_eq!(
                *app.world().get::<TerminalStats>(entity).unwrap(),
                TerminalStats::default()
            );
        }
    }
}

#[test]
fn stats_reset_when_font_starts_loading() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 2));
    write_text(&mut terminal, "A");
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    write_text(&mut grid(&mut app, entity), "B");
    app.update();
    let previous = app
        .world()
        .get::<TerminalStats>(entity)
        .unwrap()
        .changed_rows;
    assert!(previous > 0);
    let missing = app.world().resource::<Assets<Font>>().reserve_handle();
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .font = super::super::FontFaces::regular(missing);
    for _ in 0..3 {
        app.update();
        assert_eq!(
            app.world().get::<TerminalTexture>(entity).unwrap().status,
            TerminalStatus::Loading
        );
        assert_eq!(
            app.world()
                .get::<TerminalStats>(entity)
                .unwrap()
                .changed_rows,
            0
        );
        assert!(queued(app.world(), entity).is_none());
    }
}

#[test]
fn idle_terminals_do_not_rescan_fonts_or_publish_statistics() {
    #[derive(Resource, Default)]
    struct StatsChanges(usize);
    let mut app = text_app();
    app.init_resource::<StatsChanges>().add_systems(
        PostUpdate,
        (|changed: Query<Entity, Changed<TerminalStats>>, mut count: ResMut<StatsChanges>| {
            count.0 += changed.iter().count();
        })
        .after(super::super::TerminalSystems::Sync),
    );
    app.world_mut().spawn(TerminalGrid::new((4, 2)));
    for _ in 0..4 {
        app.update();
    }
    let scans = app.world().resource::<FontCatalog>().scans;
    assert!(scans > 0);
    app.world_mut().resource_mut::<StatsChanges>().0 = 0;
    for _ in 0..5 {
        app.update();
    }
    assert_eq!(app.world().resource::<FontCatalog>().scans, scans);
    assert_eq!(app.world().resource::<StatsChanges>().0, 0);
}

#[test]
fn glyph_atlas_stays_small_until_actual_glyphs_are_drawn() {
    let mut app = text_app();
    let terminal = TerminalGrid::new((4, 2));
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    // Solid-only terminals queue no atlas pixels and retain no CPU image.
    let image_bytes = |app: &App| -> usize {
        app.world()
            .resource::<Assets<Image>>()
            .iter()
            .map(|(_, image)| image.data.as_ref().map_or(0, Vec::len))
            .sum()
    };
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    let atlas = state.glyph_atlas.id;
    assert!(state.glyph_atlas.glyphs.is_empty());
    let empty = image_bytes(&app);
    write_text(&mut grid(&mut app, entity), "A");
    app.update();
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    assert_eq!(state.glyph_atlas.id, atlas, "the atlas keeps its identity");
    let scene = queued(app.world(), entity).expect("a scene with the new glyph");
    assert_eq!(scene.atlas, atlas);
    assert_eq!(scene.atlas_uploads.len(), 1, "one glyph's pixels travel");
    // The atlas texture lives in the render world; the main world grows only
    // by Bevy's own glyph cache.
    assert!(
        image_bytes(&app) - empty < 2 * 1024 * 1024,
        "{} bytes",
        image_bytes(&app) - empty
    );
}

/// Ink rectangle of the cached run for `text` over `columns` cells, in cell
/// coordinates before the uniform text offset, read back from the unified
/// atlas the way the scene draws it.
fn cached_ink(app: &App, entity: Entity, text: &str, columns: u16) -> Rect {
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    let index = state
        .shapes
        .lookup_current(Face::Regular, text, columns)
        .unwrap_or_else(|| panic!("{text:?} over {columns} cells is cached"));
    let data = &state.glyph_atlas.shadow;
    let mut ink: Option<Rect> = None;
    for glyph in &state.shapes.entries[index] {
        assert_eq!(glyph.texture, state.glyph_atlas.id);
        let atlas_size = state.glyph_atlas.size;
        let rect = glyph.uv * atlas_size as f32;
        for y in 0..glyph.size.y as u32 {
            for x in 0..glyph.size.x as u32 {
                let offset = ((rect.y as u32 + y) * atlas_size + rect.x as u32 + x) as usize * 4;
                if data[offset + 3] == 0 {
                    continue;
                }
                let pixel = glyph.offset + Vec2::new(x as f32, y as f32);
                let pixel = Rect::from_corners(pixel, pixel + Vec2::ONE);
                ink = Some(ink.map_or(pixel, |ink| ink.union(pixel)));
            }
        }
    }
    ink.unwrap_or_else(|| panic!("{text:?} has ink"))
}

#[test]
fn wide_symbols_are_rescaled_to_their_cells_and_ordinary_text_overflows() {
    let mut app = text_app();
    // Regular Iosevka's double-advance `↔∑∞◆★`: symbols and ordinary text
    // whose ink is twice as wide as the one cell the terminal assigns them.
    let regular = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/fidelity/FidelityWideSymbols.ttf").to_vec(),
        ));
    let mut terminal = TerminalGrid::new((8, 1));
    write_text(&mut terminal, "↔ ↔↔∑ ★x");
    let entity = app
        .world_mut()
        .spawn((
            terminal,
            TerminalRenderConfig {
                font: super::super::FontFaces::regular(regular),
                sizing: TerminalSizing::FitCellWidth(Vec2::new(11.0, 20.0)),
                ..default()
            },
        ))
        .id();
    for _ in 0..6 {
        app.update();
    }
    let raster = app.world().get::<BatchMainState>(entity).unwrap().raster();
    let cell = raster.cell_size;
    assert!(raster.font_size > 20.0, "{raster:?}");
    let inside = |ink: Rect, columns: f32| {
        ink.min.x >= 0.0
            && ink.max.x <= columns * cell.x
            && ink.min.y + raster.glyph_offset >= 0.0
            && ink.max.y + raster.glyph_offset <= cell.y
    };

    // A symbol before a blank cell keeps its size and spreads into that cell.
    let spread = cached_ink(&app, entity, "↔", 2);
    assert!(
        spread.width() > cell.x && inside(spread, 2.0),
        "{spread:?} {cell:?}"
    );
    // Before another symbol it is rescaled to its own cell: complete, uniform
    // and no smaller than needed.
    let fitted = cached_ink(&app, entity, "↔", 1);
    assert!(inside(fitted, 1.0), "{fitted:?} {cell:?}");
    assert!(
        fitted.width() >= cell.x - 2.0,
        "{fitted:?} is smaller than needed"
    );
    assert!(
        fitted.height() < spread.height(),
        "{fitted:?} vs {spread:?}"
    );
    let aspect = (fitted.width() / fitted.height()) / (spread.width() / spread.height());
    assert!(
        (0.8..=1.25).contains(&aspect),
        "non-uniform rescale: {aspect}"
    );
    let star = cached_ink(&app, entity, "★", 1);
    assert!(
        inside(star, 1.0) && star.width() >= cell.x - 2.0,
        "{star:?}"
    );
    // Ordinary text is drawn as shaped; the wide `∑` overflows its neighbour.
    let sum = cached_ink(&app, entity, "∑", 1);
    assert!(sum.width() > cell.x && sum.min.x >= 0.0, "{sum:?} {cell:?}");
    assert!(
        app.world()
            .get::<BatchMainState>(entity)
            .unwrap()
            .shapes
            .lookup_current(Face::Regular, "∑", 2)
            .is_none()
    );

    // Blanking the cell after `★` widens its allowance: a new shape; the
    // one-cell shape is kept for when the neighbour is written again.
    {
        let mut u = grid(&mut app, entity);
        u.set_cell((7, 0), &TerminalCell::new(" "));
    }
    app.update();
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!((stats.shape_misses, stats.changed_rows), (1, 1), "{stats}");
    let spread_star = cached_ink(&app, entity, "★", 2);
    assert!(spread_star.width() > star.width() && inside(spread_star, 2.0));
    {
        let mut u = grid(&mut app, entity);
        u.set_cell((7, 0), &TerminalCell::new("x"));
    }
    app.update();
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!((stats.shape_misses, stats.changed_rows), (0, 1), "{stats}");
}

/// Coverage is blended against each background under it: a glyph overflowing
/// into a differently coloured cell is drawn as one piece per background,
/// side by side, together covering it once.
#[test]
fn coverage_is_split_where_its_background_changes() {
    let mut app = text_app();
    let regular = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/fidelity/FidelityWideSymbols.ttf").to_vec(),
        ));
    let backgrounds = [(200, 30, 30), (20, 20, 120)];
    // The coverage quads of `∑` over a cell of each background.
    let mut pieces = |backgrounds: [(u8, u8, u8); 2]| -> Vec<QuadInstance> {
        let mut terminal = TerminalGrid::new((2, 1));
        for (x, (symbol, (r, g, b))) in ["∑", " "].into_iter().zip(backgrounds).enumerate() {
            let style = TerminalStyle::new().bg(crate::scene::TerminalColor::Rgb(r, g, b));
            terminal.set_cell((x as u16, 0), &TerminalCell::new(symbol).with_style(style));
        }
        let config = TerminalRenderConfig {
            font: super::super::FontFaces::regular(regular.clone()),
            sizing: TerminalSizing::FitCellWidth(Vec2::new(11.0, 20.0)),
            ..default()
        };
        let entity = app.world_mut().spawn((terminal, config)).id();
        for _ in 0..6 {
            app.update();
        }
        let scene = queued(app.world(), entity).unwrap();
        (scene.instances.iter())
            .filter(|quad| !quad.is_solid() && !quad.is_color())
            .copied()
            .collect()
    };
    let luminance = |(r, g, b)| luminance(Color::srgb_u8(r, g, b));
    let [left, right] = pieces(backgrounds)[..] else {
        panic!("one piece per background");
    };
    assert_eq!(left.rect()[2], right.rect()[0], "the pieces abut");
    assert!(left.rect()[0] < left.rect()[2] && right.rect()[0] < right.rect()[2]);
    for (piece, background) in [left, right].into_iter().zip(backgrounds) {
        assert!((piece.background() - luminance(background)).abs() < 1e-6);
    }
    // Over one background the glyph is a single quad; the pieces cover its
    // box and its texels, each the part of them on its side of the seam.
    let [whole] = pieces([backgrounds[0]; 2])[..] else {
        panic!("one piece over one background");
    };
    let ([x0, top, x1, bottom], [u0, v0, u1, v1]) = (whole.rect(), whole.uv());
    assert_eq!([left.rect()[0], right.rect()[2]], [x0, x1]);
    assert_eq!([left.uv()[0], right.uv()[2]], [u0, u1]);
    for piece in [left, right] {
        assert_eq!([piece.rect()[1], piece.rect()[3]], [top, bottom]);
        assert_eq!([piece.uv()[1], piece.uv()[3]], [v0, v1]);
    }
    let seam = u0 + (u1 - u0) * (left.rect()[2] - x0) / (x1 - x0);
    assert!(u0 < seam && seam < u1, "{seam} in {u0}..{u1}");
    for u in [left.uv()[2], right.uv()[0]] {
        assert!((u - seam).abs() < 1e-6, "{u} at the seam {seam}");
    }
}

/// A sprite without atlas room is blank, and cached so: the overflow it
/// reports has the sync start the atlas afresh, which draws it again.
#[test]
fn sprites_without_atlas_room_are_blank_until_the_atlas_restarts() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let config = TerminalRenderConfig {
        sizing: TerminalSizing::Fixed {
            cell_size: Vec2::new(10.0, 20.0),
            font_size: 16.0,
        },
        ..default()
    };
    let (raster, _) = initial(&config, 38.4);
    let mut atlas = UnifiedGlyphAtlas {
        cursor: UVec2::new(1, GLYPH_ATLAS_SIZE - 4),
        row_height: 3,
        ..default()
    };
    let mut shapes = ShapeCaches::default();
    let mut stats = TerminalStats::default();
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    let mut cx = text.context();
    let mut context = ShapeContext {
        layout: RunLayout {
            config: &config,
            raster,
            viewport: Vec2::splat(100.0),
        },
        cx: &mut cx,
        shapes: &mut shapes,
        atlas: &mut atlas,
        stats: &mut stats,
    };
    let run = cached_shape(
        &mut context,
        Run {
            text: "\u{2592}",
            face: Face::Regular,
            columns: 1,
        },
    );
    assert!(run.is_empty());
    drop(run);
    // The blank run is cached; the overflow has the sync start the atlas
    // afresh, which forgets it.
    assert!(atlas.overflowed, "the overflow triggers a rebuild");
    assert!(
        shapes
            .lookup_current(Face::Regular, "\u{2592}", 1)
            .is_some()
    );
}

/// Shaping draws single sprite codepoints over their whole cell span, and
/// offers the unallocated U+1FB93 and multi-codepoint text to the font.
#[test]
fn only_single_sprite_codepoints_are_drawn_as_sprites() {
    use bevy::ecs::system::SystemState;
    let mut app = text_app();
    let config = TerminalRenderConfig {
        sizing: TerminalSizing::Fixed {
            cell_size: Vec2::new(10.0, 20.0),
            font_size: 16.0,
        },
        ..default()
    };
    let (raster, _) = initial(&config, 38.4);
    let mut atlas = UnifiedGlyphAtlas::default();
    let mut shapes = ShapeCaches::default();
    let mut stats = TerminalStats::default();
    let mut resources = SystemState::<TextResources>::new(app.world_mut());
    let mut text = resources.get_mut(app.world_mut()).unwrap();
    let mut cx = text.context();
    let mut context = ShapeContext {
        layout: RunLayout {
            config: &config,
            raster,
            viewport: Vec2::splat(100.0),
        },
        cx: &mut cx,
        shapes: &mut shapes,
        atlas: &mut atlas,
        stats: &mut stats,
    };
    for (symbol, columns) in [
        ("\u{1fb92}", 1),
        ("\u{1fb93}", 1),
        ("\u{1fb94}", 2),
        ("\u{2502}\u{2502}", 1),
    ] {
        let run = Run {
            text: symbol,
            face: Face::Regular,
            columns,
        };
        drop(cached_shape(&mut context, run));
    }
    let cell = raster.cell_size.as_uvec2();
    let mut sprites: Vec<_> = (atlas.glyphs.keys())
        .filter_map(|key| match key {
            AtlasKey::Sprite { codepoint, size } => Some((*codepoint, *size)),
            _ => None,
        })
        .collect();
    sprites.sort_by_key(|(codepoint, _)| *codepoint);
    let wide = UVec2::new(2 * cell.x, cell.y);
    assert_eq!(sprites, [(0x1fb92, cell), (0x1fb94, wide)]);
}

/// The renderer's components follow the grid as soon as commands apply,
/// without waiting for an update: they appear on spawn, go when the grid is
/// removed, and come back (with a new image) when it returns.
#[test]
fn renderer_components_follow_the_grid_without_an_update() {
    let mut app = text_app();
    let entity = app.world_mut().spawn(TerminalGrid::new((4, 2))).id();
    let has_all = |app: &App| {
        let entity = app.world().entity(entity);
        [
            entity.contains::<TerminalTexture>(),
            entity.contains::<TerminalStats>(),
            entity.contains::<BatchMainState>(),
        ]
    };
    assert_eq!(has_all(&app), [true; 3]);
    let first = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .image
        .clone();
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().status,
        TerminalStatus::Loading
    );
    for _ in 0..3 {
        app.update();
    }
    app.world_mut().entity_mut(entity).remove::<TerminalGrid>();
    assert_eq!(has_all(&app), [false; 3]);
    app.world_mut()
        .entity_mut(entity)
        .insert(TerminalGrid::new((4, 2)));
    assert_eq!(has_all(&app), [true; 3]);
    let second = &app.world().get::<TerminalTexture>(entity).unwrap().image;
    assert_ne!(&first, second);
    // Despawning a terminal releases its components with the entity.
    app.world_mut().despawn(entity);
    app.update();
}

/// A scene the render world took but did not draw is superseded when its
/// terminal switches grids; the replacing scene still carries the atlas
/// entries the superseded one brought, since the glyphs stay cached.
#[test]
fn withdrawn_scenes_hand_their_atlas_entries_to_the_next_scene() {
    let mut app = text_app();
    let mut first = TerminalGrid::new((4, 1));
    write_text(&mut first, "AB");
    let entity = app.world_mut().spawn(first).id();
    for _ in 0..4 {
        app.update();
    }
    let output = app
        .world()
        .get::<BatchMainState>(entity)
        .unwrap()
        .output
        .id();
    let mut pending = PendingBatchScenes::default();
    collect_batch_scenes(app.world_mut(), &mut pending);
    let carried = pending.scenes[&output].atlas_uploads.len();
    assert!(carried >= 2, "the first scene brings A and B");

    // The same text in another grid: the glyphs are cached, so the new
    // scene brings no entries of its own.
    let mut second = TerminalGrid::new((4, 1));
    write_text(&mut second, "AB");
    app.world_mut().entity_mut(entity).insert(second);
    app.update();
    assert!(
        queued(app.world(), entity)
            .unwrap()
            .atlas_uploads
            .is_empty()
    );
    collect_batch_scenes(app.world_mut(), &mut pending);
    let scene = &pending.scenes[&output];
    assert!(scene.clear.is_some() && !scene.instances.is_empty());
    assert_eq!(scene.atlas_uploads.len(), carried);
}

/// A full scene with one instance whose atlas uploads are tagged by their x
/// origins.
fn tagged_scene(uploads: &[u32], fresh: bool) -> BatchScene {
    BatchScene {
        submission: Some((Arc::new(AtomicU64::new(0)), 1)),
        destination: AssetId::default(),
        atlas: AssetId::default(),
        atlas_size: 64,
        atlas_uploads: uploads
            .iter()
            .map(|&x| AtlasUpload {
                origin: UVec2::new(x, 0),
                size: UVec2::ONE,
                pixels: vec![0; 4],
            })
            .collect(),
        atlas_fresh: fresh,
        destination_size: UVec2::ONE,
        instances: vec![QuadInstance::raw([0.0; 4], [0.0; 4], [1.0; 4], 0.0)],
        batches: Vec::new(),
        clear: Some(Color::BLACK),
    }
}

fn upload_tags(scene: &BatchScene) -> (Vec<u32>, bool) {
    let tags = scene.atlas_uploads.iter().map(|u| u.origin.x).collect();
    (tags, scene.atlas_fresh)
}

/// A newer scene replaces an undrawn older one in the main world's queue
/// and among extracted scenes alike: the older uploads come first, unless the
/// newer scene restarted the atlas, which drops entries predating it.
#[test]
fn superseding_scenes_carry_older_uploads_chronologically() {
    let target = AssetId::<Image>::default();
    let cases = [
        // Complete older, incremental newer: still complete.
        ((vec![1, 2], true), (vec![3], false), (vec![1, 2, 3], true)),
        ((vec![1], false), (vec![2], false), (vec![1, 2], false)),
        // Newer after a restart.
        ((vec![1, 2], true), (vec![5], true), (vec![5], true)),
        ((vec![1], false), (vec![], true), (vec![], true)),
    ];
    for ((old, old_fresh), (new, new_fresh), expected) in cases {
        let mut queue = SceneQueue::default();
        supersede(&mut queue.scenes, tagged_scene(&old, old_fresh));
        supersede(&mut queue.scenes, tagged_scene(&new, new_fresh));
        assert_eq!(upload_tags(&queue.scenes[&target]), expected);

        let mut world = World::new();
        world.init_resource::<SceneQueue>();
        let mut pending = PendingBatchScenes::default();
        for (uploads, fresh) in [(&old, old_fresh), (&new, new_fresh)] {
            let scene = tagged_scene(uploads, fresh);
            supersede(&mut world.resource_mut::<SceneQueue>().scenes, scene);
            collect_batch_scenes(&mut world, &mut pending);
        }
        assert_eq!(upload_tags(&pending.scenes[&target]), expected);
    }
}

/// A withdrawn extracted scene keeps its uploads without clearing or
/// acknowledging; a replacement in the same extraction carries them, unless
/// it restarted the atlas.
#[test]
fn withdrawn_then_replaced_scenes_keep_chronological_uploads() {
    let target = AssetId::<Image>::default();
    for (newer, expected) in [
        (None, (vec![1], true)),
        (Some((vec![2], false)), (vec![1, 2], true)),
        (Some((vec![3], true)), (vec![3], true)),
    ] {
        let mut world = World::new();
        world.init_resource::<SceneQueue>();
        let mut pending = PendingBatchScenes::default();
        let mut queue = world.resource_mut::<SceneQueue>();
        supersede(&mut queue.scenes, tagged_scene(&[1], true));
        collect_batch_scenes(&mut world, &mut pending);
        let mut queue = world.resource_mut::<SceneQueue>();
        queue.withdrawn.insert(target);
        if let Some((uploads, fresh)) = &newer {
            supersede(&mut queue.scenes, tagged_scene(uploads, *fresh));
        }
        collect_batch_scenes(&mut world, &mut pending);
        let scene = &pending.scenes[&target];
        assert_eq!(upload_tags(scene), expected);
        // Only a replacement draws, clears and is acknowledged.
        let replaced = newer.is_some();
        assert_eq!(scene.clear.is_some(), replaced);
        assert_eq!(scene.submission.is_some(), replaced);
        assert_eq!(scene.instances.is_empty(), !replaced);
    }
}

/// Readiness is recorded by the sync, so `Changed<TerminalTexture>` fires
/// exactly when geometry or status change: not for content, and once for a
/// resize, after which `measured()` describes the new grid.
#[test]
fn texture_changes_track_geometry_not_content() {
    #[derive(Resource, Default)]
    struct Changes(usize);
    let mut app = text_app();
    app.init_resource::<Changes>().add_systems(
        PostUpdate,
        (|changed: Query<(), Changed<TerminalTexture>>, mut count: ResMut<Changes>| {
            count.0 += changed.iter().count();
        })
        .after(super::super::TerminalSystems::Sync),
    );
    let terminal = TerminalGrid::new((4, 2));
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..4 {
        app.update();
    }
    let texture = |app: &App| app.world().get::<TerminalTexture>(entity).unwrap().clone();
    assert_eq!(
        texture(&app).measured().unwrap().grid(),
        GridSize::new(4, 2)
    );
    app.world_mut().resource_mut::<Changes>().0 = 0;
    write_text(&mut grid(&mut app, entity), "text");
    app.update();
    assert_eq!(
        app.world().resource::<Changes>().0,
        0,
        "content is not geometry"
    );
    {
        let mut update = grid(&mut app, entity);
        update.resize((6, 3));
    }
    app.update();
    app.update();
    assert_eq!(
        app.world().resource::<Changes>().0,
        1,
        "one change per resize"
    );
    assert_eq!(
        texture(&app).measured().unwrap().grid(),
        GridSize::new(6, 3)
    );
}

/// Failures are typed until logged, with the messages they always had.
#[test]
fn shaping_failures_format_only_when_logged() {
    let font = FontSource::family("mono");
    let failure = ShapingFailure::Advance {
        font: font.clone(),
        error: super::metrics::AdvanceError::Invalid(0.0),
    };
    assert_eq!(
        failure.to_string(),
        "advance measurement for Family(\"mono\"): font produced invalid advance 0"
    );
    assert_eq!(
        ShapingFailure::Layout {
            font,
            error: bevy::text::TextError::NoSuchFont
        }
        .to_string(),
        "layout for Family(\"mono\"): font not found"
    );
    assert_ne!(
        failure,
        ShapingFailure::Advance {
            font: FontSource::from("mono"),
            error: super::metrics::AdvanceError::Invalid(1.0),
        }
    );
}

#[test]
fn custom_source_auto_requires_render_config() {
    #[derive(Component)]
    struct CustomSource(TerminalGrid);

    impl TerminalSource for CustomSource {
        fn grid(&self) -> &TerminalGrid {
            &self.0
        }
    }

    let mut app = text_app();
    app.add_plugins(TerminalSourcePlugin::<CustomSource>::default());
    let entity = app
        .world_mut()
        .spawn(CustomSource(TerminalGrid::new((4, 2))))
        .id();
    assert!(app.world().get::<TerminalRenderConfig>(entity).is_some());
    assert!(app.world().get::<TerminalTexture>(entity).is_some());
    app.update();
    assert_eq!(
        app.world()
            .get::<TerminalTexture>(entity)
            .and_then(TerminalTexture::measured)
            .map(TerminalGeometry::grid),
        Some(GridSize::new(4, 2))
    );
}

#[test]
fn a_source_removed_while_it_is_added_leaves_no_terminal_behind() {
    use bevy::ecs::{lifecycle::HookContext, world::DeferredWorld};
    #[derive(Component)]
    struct CustomSource(TerminalGrid);

    impl TerminalSource for CustomSource {
        fn grid(&self) -> &TerminalGrid {
            &self.0
        }
    }

    #[derive(Component)]
    #[component(on_add = cancel)]
    struct Cancel;

    fn cancel(mut world: DeferredWorld, context: HookContext) {
        let mut commands = world.commands();
        commands.entity(context.entity).remove::<TerminalGrid>();
    }

    let mut app = text_app();
    app.add_plugins(TerminalSourcePlugin::<CustomSource>::default());
    let entity = app
        .world_mut()
        .spawn((Cancel, TerminalGrid::new((4, 2))))
        .id();
    app.update();
    assert!(app.world().get::<TerminalGrid>(entity).is_none());
    let abandoned = app.world().get::<TerminalTexture>(entity).is_some();
    // The entity's only source from here on is drawn.
    app.world_mut()
        .entity_mut(entity)
        .insert(CustomSource(TerminalGrid::new((5, 3))));
    for _ in 0..3 {
        app.update();
    }
    let texture = app.world().get::<TerminalTexture>(entity);
    let drawn = texture.and_then(TerminalTexture::measured);
    assert_eq!(
        (abandoned, drawn.map(TerminalGeometry::grid)),
        (false, Some(GridSize::new(5, 3)))
    );
}

#[test]
fn second_source_on_same_entity_does_not_clobber_or_tear_down_first() {
    #[derive(Component)]
    struct ExtraSource(TerminalGrid);

    impl TerminalSource for ExtraSource {
        fn grid(&self) -> &TerminalGrid {
            &self.0
        }
    }

    let mut app = text_app();
    app.add_plugins(TerminalSourcePlugin::<ExtraSource>::default());
    let entity = app.world_mut().spawn(TerminalGrid::new((5, 2))).id();
    let original_image = app
        .world()
        .get::<TerminalTexture>(entity)
        .unwrap()
        .image()
        .id();
    app.world_mut()
        .entity_mut(entity)
        .insert(ExtraSource(TerminalGrid::new((9, 4))));
    app.update();

    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(texture.image().id(), original_image);
    assert_eq!(
        texture.measured().map(TerminalGeometry::grid),
        Some(GridSize::new(5, 2))
    );

    // Removing the ignored second source must leave the first source intact.
    app.world_mut().entity_mut(entity).remove::<ExtraSource>();
    assert!(app.world().get::<TerminalTexture>(entity).is_some());
    assert_eq!(
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .image()
            .id(),
        original_image
    );
}

#[test]
fn update_draws_are_synced_in_the_same_frame_without_manual_ordering() {
    let mut app = text_app();
    let entity = app.world_mut().spawn(TerminalGrid::new((4, 1))).id();
    app.add_systems(Update, move |mut grids: Query<&mut TerminalGrid>| {
        if let Ok(mut grid) = grids.get_mut(entity) {
            write_text(&mut grid, "hi");
        }
    });
    app.update();
    assert_eq!(
        app.world()
            .get::<TerminalTexture>(entity)
            .and_then(TerminalTexture::measured)
            .map(TerminalGeometry::grid),
        Some(GridSize::new(4, 1))
    );
    let scene = queued(app.world(), entity).expect("same-frame scene queued");
    assert!(scene.batches.iter().any(|batch| batch.count > 0));
}

#[test]
fn publish_failure_reports_output_unavailable() {
    let mut app = App::new();
    app.add_plugins(AssetPlugin::default())
        .init_asset::<Image>();
    let removed_id = {
        let mut images = app.world_mut().resource_mut::<Assets<Image>>();
        let handle = images.add(make_target_image(UVec2::ONE));
        handle.id()
    };
    app.update();
    let geometry = TerminalGeometry {
        grid: GridSize::new(4, 2),
        size: UVec2::new(32, 32),
        physical_cell_size: Vec2::new(8.0, 16.0),
        physical_font_size: 16.0,
        raster_scale: 1.0,
    };
    let mut images = app.world_mut().resource_mut::<Assets<Image>>();
    assert!(matches!(
        publish(&mut images, removed_id, geometry),
        Err(SyncError::Failed(TerminalFailure::OutputUnavailable))
    ));
}

#[test]
fn same_bundle_dual_sources_keep_first_source_without_clobbering() {
    #[derive(Component)]
    struct ExtraSource(TerminalGrid);

    impl TerminalSource for ExtraSource {
        fn grid(&self) -> &TerminalGrid {
            &self.0
        }
    }

    let mut app = text_app();
    app.add_plugins(TerminalSourcePlugin::<ExtraSource>::default());
    let entity = app
        .world_mut()
        .spawn((
            TerminalGrid::new((5, 2)),
            ExtraSource(TerminalGrid::new((9, 4))),
        ))
        .id();
    let image_count = app.world().resource::<Assets<Image>>().len();
    app.update();

    let texture = app.world().get::<TerminalTexture>(entity).unwrap();
    assert_eq!(
        texture.measured().map(TerminalGeometry::grid),
        Some(GridSize::new(5, 2)),
        "first source in a same-bundle spawn must own the terminal"
    );
    // Only one output image should have been allocated for the entity.
    assert_eq!(image_count, 1);

    // Removing the ignored second source must leave the first source intact.
    app.world_mut().entity_mut(entity).remove::<ExtraSource>();
    assert!(app.world().get::<TerminalTexture>(entity).is_some());
}

#[test]
fn output_unavailable_stays_idle_until_inputs_change() {
    #[derive(Resource, Default)]
    struct Changes(usize);
    type Published = Or<(Changed<TerminalTexture>, Changed<TerminalStats>)>;

    let mut app = text_app();
    app.init_resource::<Changes>().add_systems(
        PostUpdate,
        (|changed: Query<(), Published>, mut count: ResMut<Changes>| {
            count.0 += changed.iter().count();
        })
        .after(super::super::TerminalSystems::Sync),
    );
    let entity = app.world_mut().spawn(TerminalGrid::new((4, 2))).id();
    app.update();
    assert!(
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .measured()
            .is_some()
    );

    // Put the terminal into OutputUnavailable; subsequent idle updates must stay idle.
    app.world_mut()
        .get_mut::<TerminalTexture>(entity)
        .unwrap()
        .status = TerminalStatus::Failed(TerminalFailure::OutputUnavailable);
    app.update();
    app.world_mut().resource_mut::<Changes>().0 = 0;
    for _ in 0..5 {
        app.update();
    }
    assert_eq!(
        app.world().resource::<Changes>().0,
        0,
        "OutputUnavailable terminal must stay idle until inputs change"
    );
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().status(),
        &TerminalStatus::Failed(TerminalFailure::OutputUnavailable)
    );
}

#[test]
fn font_source_list_waits_for_all_handles_and_resolves_fallbacks() {
    let mut app = text_app();
    // Isolate from host fonts so only our explicit FontSource::List handles exist.
    {
        let mut cx = app.world_mut().resource_mut::<bevy::text::FontCx>();
        cx.collection = fontique::Collection::new(fontique::CollectionOptions {
            system_fonts: false,
            ..default()
        });
    }
    let primary = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(super::probe::asset(
            "jetbrains-mono/JetBrainsMono-Regular.ttf",
        )));
    let pending_fallback: Handle<Font> = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .reserve_handle();
    let list_source = FontSource::list([
        FontSource::from(primary.clone()),
        FontSource::list([FontSource::from(pending_fallback.clone())]),
    ]);
    assert_eq!(
        FontUse::of(&super::super::FontFaces::regular(list_source.clone())).ids,
        vec![primary.id(), pending_fallback.id()]
    );

    let mut grid_data = TerminalGrid::new((8, 1));
    grid_data.set_cell((0, 0), &TerminalCell::from('A'));
    grid_data.set_cell((1, 0), &TerminalCell::wide("汉", 2));
    grid_data.set_cell((3, 0), &TerminalCell::wide("🚀", 2));
    let entity = app
        .world_mut()
        .spawn((
            grid_data,
            TerminalRenderConfig {
                font: super::super::FontFaces::regular(list_source),
                ..default()
            },
        ))
        .id();

    // While the fallback handle inside `FontSource::List` is unloaded, the
    // terminal stays in `Loading` instead of failing with `ShapingFailed`.
    app.update();
    assert_eq!(
        app.world().get::<TerminalTexture>(entity).unwrap().status(),
        &TerminalStatus::Loading
    );

    // Insert the CJK fallback into the reserved handle and add a Color Emoji
    // fallback; once registered, the terminal reaches `Ready` and shapes all
    // three scripts without host fonts.
    let emoji = {
        let mut fonts = app.world_mut().resource_mut::<Assets<Font>>();
        let _ = fonts.insert(
            pending_fallback.id(),
            Font::from_bytes(super::probe::asset("fidelity/FidelityCJK.otf")),
        );
        fonts.add(Font::from_bytes(super::probe::asset(
            "fidelity/FidelityColorEmoji.ttf",
        )))
    };
    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .font = super::super::FontFaces::regular(FontSource::list([
        FontSource::from(primary),
        FontSource::from(pending_fallback),
        FontSource::from(emoji),
    ]));
    app.update();

    let status = app.world().get::<TerminalTexture>(entity).unwrap().status();
    assert!(
        matches!(status, TerminalStatus::Ready(_)),
        "expected Ready after all FontSource::List handles registered, got {status:?}"
    );

    // Verify all three graphemes (Latin, CJK, Color Emoji) produced non-empty
    // cached glyphs, with the emoji rasterized as a color glyph (`!alpha_mask`).
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    let cjk_index = state
        .shapes
        .lookup_current(Face::Regular, "汉", 2)
        .expect("CJK grapheme should shape from FontSource::List");
    assert!(
        !state.shapes.entries[cjk_index].is_empty(),
        "CJK grapheme should produce at least one glyph"
    );
    let emoji_index = state
        .shapes
        .lookup_current(Face::Regular, "🚀", 2)
        .expect("emoji grapheme should shape from FontSource::List");
    let emoji_glyphs = &state.shapes.entries[emoji_index];
    assert!(
        emoji_glyphs.iter().any(|glyph| !glyph.alpha_mask),
        "expected color emoji glyph (`alpha_mask == false`) from FontSource::List"
    );
}

/// The render world is set up when the app finishes building, so a render
/// plugin added after the terminal's is found.
#[test]
fn the_render_world_is_set_up_whatever_the_plugin_order() {
    let mut app = App::new();
    app.init_resource::<Assets<Image>>()
        .init_resource::<Assets<bevy::shader::Shader>>()
        .add_plugins(TerminalPlugin)
        .insert_sub_app(RenderApp, bevy::app::SubApp::new());
    app.finish();
    let render = app.sub_app(RenderApp).world();
    assert!(render.contains_resource::<PendingBatchScenes>());
    assert_eq!(
        app.world().resource::<Assets<bevy::shader::Shader>>().len(),
        1
    );
}

/// A font swap in the update that also makes the terminal too large must not
/// leave the old font's metrics and glyphs in use once it fits again.
#[test]
fn a_font_swapped_while_too_large_is_shaped_once_the_terminal_fits() {
    let mut app = text_app();
    let mut load = |path: &str| {
        let bytes = std::fs::read(format!(
            "{}/assets/fonts/{path}",
            env!("CARGO_MANIFEST_DIR")
        ));
        app.world_mut()
            .resource_mut::<Assets<Font>>()
            .add(Font::from_bytes(bytes.unwrap()))
    };
    let first = load("jetbrains-mono/JetBrainsMono-Regular.ttf");
    let second = load("dejavu-sans-mono/DejaVuSansMono.ttf");
    let mut terminal = TerminalGrid::new((4, 2));
    write_text(&mut terminal, "test");
    let config = TerminalRenderConfig {
        font: super::super::FontFaces::regular(first),
        sizing: TerminalSizing::Fixed {
            cell_size: Vec2::new(12.0, 24.0),
            font_size: 20.0,
        },
        ..default()
    };
    let entity = app.world_mut().spawn((terminal, config)).id();
    for _ in 0..3 {
        app.update();
    }
    let status = |app: &App| {
        app.world()
            .get::<TerminalTexture>(entity)
            .unwrap()
            .status
            .clone()
    };
    assert!(matches!(status(&app), TerminalStatus::Ready(_)));

    app.world_mut()
        .get_mut::<TerminalRenderConfig>(entity)
        .unwrap()
        .font = super::super::FontFaces::regular(second);
    grid(&mut app, entity).resize((1000, 2));
    app.update();
    assert_eq!(
        status(&app),
        TerminalStatus::Failed(TerminalFailure::TextureTooLarge)
    );

    grid(&mut app, entity).resize((4, 2));
    app.update();
    assert!(matches!(status(&app), TerminalStatus::Ready(_)));
    let stats = app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.shape_misses, 3, "`t`, `e` and `s` are shaped anew");
}

/// Editing every row of an acknowledged grid promotes the update to a full
/// scene (`LoadOp::Clear` + vertical background merging), while editing a
/// proper subset stays partial.
#[test]
fn all_rows_changed_promotes_to_full_scene() {
    let mut app = text_app();
    let mut terminal = TerminalGrid::new((4, 3));
    terminal.set_cursor_visible(false);
    let entity = app.world_mut().spawn(terminal).id();
    for _ in 0..3 {
        app.update();
    }
    drain_pending(&mut app);

    // Editing one row of three stays a partial repaint.
    grid(&mut app, entity).set_cell((0, 0), &TerminalCell::new("A"));
    app.update();
    let partial = queued(app.world(), entity).unwrap();
    assert!(partial.clear.is_none());
    drain_pending(&mut app);

    // Editing every row promotes to a full repaint with hardware clear and
    // merged vertical backgrounds.
    let styled = TerminalCell::new("B")
        .with_style(TerminalStyle::new().bg(crate::scene::TerminalColor::Rgb(20, 40, 80)));
    for row in 0..3 {
        grid(&mut app, entity).set_cell((0, row), &styled);
    }
    app.update();
    let full = queued(app.world(), entity).unwrap();
    assert!(full.clear.is_some());
    let stats = *app.world().get::<TerminalStats>(entity).unwrap();
    assert_eq!(stats.changed_rows, 3);
    assert_eq!(
        stats.solid_quads, 1,
        "identical backgrounds merge into one vertical quad"
    );

    // A single-row grid editing its only row also promotes to a full repaint.
    let mut one_row = TerminalGrid::new((4, 1));
    one_row.set_cursor_visible(false);
    one_row.set_cell((0, 0), &TerminalCell::new("█"));
    let one_row_entity = app.world_mut().spawn(one_row).id();
    for _ in 0..3 {
        app.update();
    }
    drain_pending(&mut app);
    grid(&mut app, one_row_entity).set_cell((1, 0), &TerminalCell::new("█"));
    app.update();
    let one_row_full = queued(app.world(), one_row_entity).unwrap();
    assert!(one_row_full.clear.is_some());
    let one_row_stats = *app.world().get::<TerminalStats>(one_row_entity).unwrap();
    assert_eq!(one_row_stats.solid_quads, 0);
    assert_eq!(one_row_stats.draw_batches, 1);
}

/// Zero-area shaped bitmaps (such as non-breaking spaces) emit no quad and do
/// not fall back to Bevy's font atlas texture or split draw batches.
#[test]
fn zero_area_shaped_bitmaps_do_not_split_draw_batches() {
    let mut app = text_app();
    let font = app
        .world_mut()
        .resource_mut::<Assets<Font>>()
        .add(Font::from_bytes(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .to_vec(),
        ));
    let mut terminal = TerminalGrid::new((3, 1));
    terminal.set_cursor_visible(false);
    terminal.set_cell((0, 0), &TerminalCell::new("A"));
    terminal.set_cell((1, 0), &TerminalCell::new("\u{00a0}"));
    terminal.set_cell((2, 0), &TerminalCell::new("B"));
    let entity = app
        .world_mut()
        .spawn((
            terminal,
            TerminalRenderConfig {
                font: super::super::FontFaces::regular(font),
                sizing: TerminalSizing::Fixed {
                    cell_size: Vec2::new(10.0, 20.0),
                    font_size: 16.0,
                },
                ..default()
            },
        ))
        .id();
    for _ in 0..3 {
        app.update();
    }
    let scene = queued(app.world(), entity).unwrap();
    assert!(
        scene
            .batches
            .iter()
            .all(|batch| batch.texture == scene.atlas),
        "zero-area glyph must not emit a non-atlas fallback batch: {:?}",
        scene.batches.len()
    );
    assert_eq!(scene.instances.len(), 2);
    assert_eq!(scene.batches.len(), 1);
    let state = app.world().get::<BatchMainState>(entity).unwrap();
    let nbsp = state
        .shapes
        .lookup_current(Face::Regular, "\u{00a0}", 1)
        .expect("non-breaking space should be cached");
    assert!(state.shapes.entries[nbsp].is_empty());
}
