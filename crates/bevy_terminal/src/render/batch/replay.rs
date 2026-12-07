//! A CPU replay of batch scenes, to prove that partial repaints produce the
//! same pixels as full ones.
//!
//! The replay follows the GPU path: pixel-aligned quads sampled with nearest
//! filtering, the unified shader's colour rules, straight-alpha blending in
//! linear light and an 8-bit sRGB target, so each draw rounds once as it does
//! on the GPU. It is a reference for scene *equivalence*, not for GPU pixels.

use super::probe::{isolate_fonts, load_faces};
use super::*;
use crate::render::{BlinkConfig, CursorConfig, RasterConfig, TerminalSizing};
use crate::scene::{CellOccupancy, TerminalCell, TerminalColor, TerminalStyle};
use bevy::ecs::system::SystemState;

/// The shader's linear-corrected coverage (Ghostty's `alpha-blending =
/// linear-corrected`).
fn corrected(coverage: f32, foreground: Vec3, background: f32) -> f32 {
    let linearize = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let unlinearize = |v: f32| {
        if v <= 0.003_130_8 {
            v * 12.92
        } else {
            v.powf(1.0 / 2.4) * 1.055 - 0.055
        }
    };
    let fg = foreground.dot(Vec3::new(0.2126, 0.7152, 0.0722));
    if background < 0.0 || (fg - background).abs() <= 0.001 {
        return coverage;
    }
    let blend = linearize(unlinearize(fg) * coverage + unlinearize(background) * (1.0 - coverage));
    ((blend - background) / (fg - background)).clamp(0.0, 1.0)
}

/// An 8-bit sRGB RGBA image.
#[derive(Clone, PartialEq)]
pub(super) struct Canvas {
    pub(super) size: UVec2,
    pub(super) pixels: Vec<[u8; 4]>,
}

impl std::fmt::Debug for Canvas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Canvas({}x{})", self.size.x, self.size.y)
    }
}

fn encode(linear: Vec4) -> [u8; 4] {
    let srgb = Srgba::from(LinearRgba::new(linear.x, linear.y, linear.z, linear.w));
    srgb.to_u8_array()
}

fn decode(pixel: [u8; 4]) -> Vec4 {
    let linear = LinearRgba::from(Srgba::from_u8_array(pixel));
    Vec4::new(linear.red, linear.green, linear.blue, linear.alpha)
}

impl Canvas {
    pub(super) fn new(size: UVec2) -> Self {
        Self {
            size,
            pixels: vec![[0; 4]; (size.x * size.y) as usize],
        }
    }

    /// Draws `scene` over the canvas.
    pub(super) fn apply(&mut self, scene: &BatchScene, atlas: &Atlas, images: &Assets<Image>) {
        assert_eq!(scene.destination_size, self.size, "scene for another size");
        if let Some(color) = scene.clear {
            let clear = encode(Vec4::from_array(color.to_linear().to_f32_array()));
            self.pixels.fill(clear);
        }
        for batch in &scene.batches {
            let texture = if batch.texture == scene.atlas {
                Some((&atlas.pixels[..], atlas.size, atlas.size))
            } else {
                images.get(batch.texture).map(|image| {
                    (
                        &image.data.as_ref().expect("readable atlas")[..],
                        image.width(),
                        image.height(),
                    )
                })
            };
            for instance in
                &scene.instances[batch.start as usize..(batch.start + batch.count) as usize]
            {
                self.draw(instance, texture, batch.blend == Blend::Replace);
            }
        }
    }

    fn draw(&mut self, quad: &QuadInstance, atlas: Option<(&[u8], u32, u32)>, replace: bool) {
        let (rect, uv, color) = (
            Vec4::from_array(quad.rect()),
            Vec4::from_array(quad.uv()),
            Vec4::from_array(quad.color()),
        );
        let size = self.size.as_vec2();
        let x0 = ((rect.x + 1.0) * 0.5 * size.x).round();
        let x1 = ((rect.z + 1.0) * 0.5 * size.x).round();
        let y0 = ((1.0 - rect.y) * 0.5 * size.y).round();
        let y1 = ((1.0 - rect.w) * 0.5 * size.y).round();
        let solid = uv.w < 0.0;
        for y in y0.max(0.0) as u32..y1.min(size.y) as u32 {
            for x in x0.max(0.0) as u32..x1.min(size.x) as u32 {
                let source = if solid {
                    color
                } else {
                    let (data, width, height) = atlas.expect("glyph atlas");
                    let u = uv.x + (x as f32 + 0.5 - x0) / (x1 - x0) * (uv.z - uv.x);
                    let v = uv.y + (y as f32 + 0.5 - y0) / (y1 - y0) * (uv.w - uv.y);
                    let tx = ((u * width as f32).floor() as u32).min(width - 1);
                    let ty = ((v * height as f32).floor() as u32).min(height - 1);
                    let offset = ((ty * width + tx) * 4) as usize;
                    let sample = decode(data[offset..offset + 4].try_into().unwrap());
                    if color.w >= 0.0 {
                        let coverage = corrected(sample.w, color.truncate(), quad.background());
                        color.truncate().extend(color.w * coverage)
                    } else {
                        sample
                    }
                };
                let index = (y * self.size.x + x) as usize;
                let destination = decode(self.pixels[index]);
                let blended = if replace {
                    source
                } else {
                    let a = source.w;
                    (source.truncate() * a + destination.truncate() * (1.0 - a))
                        .extend(a + destination.w * (1.0 - a))
                };
                self.pixels[index] = encode(blended);
            }
        }
    }

    /// Number of differing pixels and the first difference.
    pub(super) fn diff(&self, other: &Canvas) -> (usize, Option<PixelDifference>) {
        assert_eq!(self.size, other.size);
        let mut count = 0;
        let mut first = None;
        for (index, (a, b)) in self.pixels.iter().zip(&other.pixels).enumerate() {
            if a != b {
                count += 1;
                first.get_or_insert((
                    UVec2::new(index as u32 % self.size.x, index as u32 / self.size.x),
                    *a,
                    *b,
                ));
            }
        }
        (count, first)
    }
}

/// A pixel position with its value in two canvases.
pub(super) type PixelDifference = (UVec2, [u8; 4], [u8; 4]);

/// The GPU atlas texture as the render world keeps it: every scene's
/// uploads written in order.
#[derive(Default)]
pub(super) struct Atlas {
    size: u32,
    pixels: Vec<u8>,
}

impl Atlas {
    pub(super) fn upload(&mut self, scene: &BatchScene) {
        if self.size != scene.atlas_size {
            // A grown atlas is a new texture.
            self.size = scene.atlas_size;
            self.pixels = vec![0; (self.size * self.size * 4) as usize];
        }
        let stride = self.size as usize * 4;
        for upload in &scene.atlas_uploads {
            let row_bytes = upload.size.x as usize * 4;
            for row in 0..upload.size.y as usize {
                let start =
                    (upload.origin.y as usize + row) * stride + upload.origin.x as usize * 4;
                self.pixels[start..start + row_bytes]
                    .copy_from_slice(&upload.pixels[row * row_bytes..(row + 1) * row_bytes]);
            }
        }
    }
}

/// A headless terminal whose scenes are replayed onto a persistent canvas.
pub(super) struct Replay {
    pub(super) app: App,
    pub(super) entity: Entity,
    pub(super) canvas: Canvas,
    pub(super) atlas: Atlas,
    pub(super) scenes: usize,
    pub(super) partial_scenes: usize,
    /// The scene the last step replayed.
    pub(super) last: Option<BatchScene>,
}

impl Replay {
    /// A terminal using a bundled family with the isolated fallback fonts.
    pub(super) fn new(family: &str, grid: (u16, u16), sizing: TerminalSizing, scale: f32) -> Self {
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            bevy::asset::AssetPlugin::default(),
            bevy::text::TextPlugin,
            TerminalPlugin,
        ))
        .init_asset::<Image>();
        isolate_fonts(&mut app);
        let faces = load_faces(&mut app, family);
        let entity = app
            .world_mut()
            .spawn((
                TerminalGrid::new(grid),
                TerminalRenderConfig {
                    sizing,
                    font: faces,
                    raster: RasterConfig { scale, ..default() },
                    blink: BlinkConfig::NONE,
                    cursor: CursorConfig {
                        blink_hz: None,
                        ..default()
                    },
                    ..default()
                },
            ))
            .id();
        let mut replay = Self {
            app,
            entity,
            canvas: Canvas::new(UVec2::ONE),
            atlas: Atlas::default(),
            scenes: 0,
            partial_scenes: 0,
            last: None,
        };
        for _ in 0..6 {
            replay.step();
        }
        assert!(
            replay.texture().measured().is_some(),
            "terminal never became ready"
        );
        replay
    }

    pub(super) fn texture(&self) -> &TerminalTexture {
        self.app
            .world()
            .get::<TerminalTexture>(self.entity)
            .unwrap()
    }

    /// Runs one update and replays its scene (acknowledging it as the GPU would).
    pub(super) fn step(&mut self) {
        self.app.update();
        let Some(scene) = take_queued(self.app.world_mut(), self.entity) else {
            return;
        };
        if scene.destination_size != self.canvas.size {
            assert!(
                scene.clear.is_some(),
                "a resized texture starts with a full scene"
            );
            self.canvas = Canvas::new(scene.destination_size);
        }
        self.scenes += 1;
        self.partial_scenes += usize::from(scene.clear.is_none());
        let images = self.app.world().resource::<Assets<Image>>();
        self.atlas.upload(&scene);
        self.canvas.apply(&scene, &self.atlas, images);
        self.last = Some(scene);
    }

    /// The canvas a full scene of the current grid produces, built with
    /// the terminal's own shapes, atlas and metrics but fresh scene state.
    pub(super) fn full_reference(&mut self) -> Canvas {
        let grid = self
            .app
            .world()
            .get::<TerminalGrid>(self.entity)
            .unwrap()
            .clone();
        let mut system = SystemState::<(
            TextResources,
            Query<(&mut BatchMainState, &TerminalRenderConfig)>,
        )>::new(self.app.world_mut());
        let (mut text, mut states) = system.get_mut(self.app.world_mut()).unwrap();
        let (mut state, config) = states.get_mut(self.entity).unwrap();
        let config = config.clone();
        let destination = state.output.id();
        let blink = state.retained.blink;
        let raster = state.raster();
        let BatchMainState {
            palette,
            shapes,
            glyph_atlas,
            ..
        } = &mut *state;
        let mut scratch = SceneScratch::default();
        let mut row_states = RowStates::default();
        let mut stats = TerminalStats::default();
        let mut cx = text.context();
        let input = SceneInput {
            grid: &grid,
            config: &config,
            palette,
            raster,
            repaint: Repaint::Full,
            destination,
            blink,
        };
        let scene = build_scene(
            input,
            &mut cx,
            shapes,
            glyph_atlas,
            &mut scratch,
            &mut row_states,
            &mut stats,
        );
        assert!(cx.failure.is_none());
        self.atlas.upload(&scene);
        let mut canvas = Canvas::new(scene.destination_size);
        canvas.apply(&scene, &self.atlas, &text.images);
        canvas
    }

    /// Updates, replays, and asserts the canvas equals a full repaint.
    pub(super) fn assert_matches_full(&mut self, step: &str) {
        self.step();
        let reference = self.full_reference();
        let (count, first) = self.canvas.diff(&reference);
        assert_eq!(
            count, 0,
            "{step}: partial repaints differ from a full scene in {count} pixels; first {first:?}"
        );
    }

    /// The terminal's grid, to write to between updates.
    pub(super) fn grid(&mut self) -> Mut<'_, TerminalGrid> {
        self.app
            .world_mut()
            .get_mut::<TerminalGrid>(self.entity)
            .unwrap()
    }

    pub(super) fn write(&mut self, row: u16, text: &str, style: TerminalStyle) {
        use unicode_segmentation::UnicodeSegmentation;
        use unicode_width::UnicodeWidthStr;
        let mut grid = self.grid();
        grid.clear_row(row);
        let mut column = 0;
        for grapheme in text.graphemes(true) {
            let width = grapheme.width().max(1) as u16;
            let cell = if width > 1 {
                TerminalCell::wide(grapheme, width)
            } else {
                TerminalCell::new(grapheme)
            };
            grid.set_cell((column, row), &cell.with_style(style));
            column += width;
        }
    }
}

fn background(r: u8, g: u8, b: u8) -> TerminalStyle {
    TerminalStyle::new().bg(TerminalColor::Rgb(r, g, b))
}

#[test]
fn overflowing_ink_reaches_neighbours_and_partial_repaints_match_full_scenes() {
    let mut replay = Replay::new(
        "cascadia-mono",
        (14, 7),
        TerminalSizing::FromFont {
            font_size: 24.0,
            line_height: 0.85,
        },
        1.0,
    );
    let plain = TerminalStyle::new();
    for row in 0..7 {
        replay.write(
            row,
            "abcdefghijklmn",
            background(30 + row as u8 * 20, 40, 60),
        );
    }
    replay.assert_matches_full("initial");
    let tall = "Ẫ\u{302}\u{303}ǺZ\u{302}\u{303}\u{304}ع ح q\u{307}\u{328}";

    // Ink overflowing a row reaches its neighbours in a full scene.
    replay.write(3, tall, background(90, 30, 30));
    replay.assert_matches_full("overflowing content written");
    let reach = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap()
        .rows()
        .reach(3);
    assert!(
        reach.up >= 1 && reach.down >= 1,
        "the stacked marks and the Arabic descenders leave the row: {reach:?}"
    );

    // A neighbour changes under the overflow, including only its background.
    replay.write(2, "ABCDEFGHIJKLMN", background(20, 90, 20));
    replay.assert_matches_full("row above rewritten");
    replay.write(4, "abcdefghijklmn", background(20, 20, 90));
    replay.assert_matches_full("row below background changed");
    replay.write(4, "abcdefghijklmn", background(20, 20, 91));
    replay.assert_matches_full("background-only change");

    // The cursor moves through overflowed rows.
    for row in [2, 3, 4, 0] {
        {
            let mut update = replay.grid();
            update.set_cursor_visible(true);
            update.set_cursor_position((5, row));
        }
        replay.assert_matches_full("cursor moved");
    }

    // Removing overflowing content leaves no stale ink behind.
    replay.write(3, "plain text", plain);
    replay.assert_matches_full("overflowing content removed");

    // Ink that reaches two rows, and overflow at the texture's edges.
    replay.write(
        3,
        "a\u{301}\u{302}\u{303}\u{304}\u{306}\u{307}\u{308}\u{30a}\u{30b}\u{30c}",
        plain,
    );
    replay.write(0, tall, plain);
    replay.write(6, tall, plain);
    replay.assert_matches_full("multi-row reach and edges");
    let reach = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap()
        .rows()
        .reach(3);
    assert!(
        reach.up >= 2,
        "ten stacked marks reach two rows up: {reach:?}"
    );
    replay.write(1, "x", plain);
    replay.assert_matches_full("row between a two-row reach rewritten");

    // Scrolling moves overflowing rows; style-only changes repaint.
    {
        let mut update = replay.grid();
        update.scroll_up(0..7, 1);
    }
    replay.assert_matches_full("scrolled");
    replay.write(
        2,
        tall,
        TerminalStyle::new().fg(TerminalColor::Rgb(255, 200, 0)),
    );
    replay.assert_matches_full("style change");

    // Blinking text hides and shows overflowing ink: each update advances
    // time by half a blink period.
    replay
        .app
        .world_mut()
        .get_mut::<TerminalRenderConfig>(replay.entity)
        .unwrap()
        .blink = BlinkConfig {
        slow_hz: Some(2.0),
        rapid_hz: None,
    };
    replay
        .app
        .insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(250),
        ));
    replay.write(
        5,
        tall,
        TerminalStyle::new().with(crate::scene::StyleFlags::SLOW_BLINK),
    );
    for _ in 0..12 {
        replay.assert_matches_full("blinking");
    }
    assert!(
        replay.partial_scenes >= 10,
        "the sequence must exercise partial scenes ({} of {})",
        replay.partial_scenes,
        replay.scenes
    );
}

#[test]
fn rows_without_overflow_repaint_only_themselves() {
    let mut replay = Replay::new("jetbrains-mono", (10, 5), TerminalSizing::font(18.0), 1.0);
    for row in 0..5 {
        replay.write(row, "plain text", TerminalStyle::new());
    }
    replay.assert_matches_full("initial");
    replay.write(2, "other text", TerminalStyle::new());
    replay.step();
    let stats = *replay
        .app
        .world()
        .get::<TerminalStats>(replay.entity)
        .unwrap();
    assert_eq!(stats.changed_rows, 1, "ordinary text repaints one row");
    let state = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap();
    assert!(
        state
            .rows()
            .reaches()
            .all(|reach| reach == super::scene::RowReach::default())
    );
}

#[test]
fn overflowing_coverage_is_corrected_against_each_background_it_covers() {
    let mut replay = Replay::new("cascadia-mono", (3, 3), TerminalSizing::font(24.0), 1.0);
    let (above, own) = (background(200, 30, 30), background(20, 20, 120));
    replay.write(0, "   ", above);
    replay.write(1, " Z\u{302}\u{303}\u{304}\u{306}\u{307} ", own);
    replay.write(2, "   ", above);
    replay.app.update();
    let scene = queued(replay.app.world(), replay.entity).expect("a scene");
    let theme = crate::render::TerminalTheme::default();
    let luminance = |style: TerminalStyle| {
        super::scene::luminance(theme.resolve(style.background, theme.background))
    };
    let backgrounds: Vec<f32> = scene
        .batches
        .iter()
        .filter(|batch| batch.blend == Blend::Alpha)
        .flat_map(|batch| {
            &scene.instances[batch.start as usize..(batch.start + batch.count) as usize]
        })
        .filter(|quad| !quad.is_solid() && !quad.is_color())
        .map(|quad| quad.background())
        .collect();
    assert!(
        backgrounds
            .iter()
            .any(|b| (b - luminance(own)).abs() < 1e-6)
            && backgrounds
                .iter()
                .any(|b| (b - luminance(above)).abs() < 1e-6),
        "the stacked marks over the row above blend against its background: {backgrounds:?}"
    );
}

#[test]
fn atlas_uploads_reach_the_texture_across_font_switches() {
    let mut replay = Replay::new("cascadia-mono", (8, 4), TerminalSizing::font(23.25), 1.0);
    replay.write(1, "日本語", TerminalStyle::new());
    replay.assert_matches_full("wide text");
    let other = {
        let mut app_fonts = replay.app.world_mut().resource_mut::<Assets<Font>>();
        app_fonts.add(Font::from_bytes(super::probe::asset(
            "dejavu-sans-mono/DejaVuSansMono.ttf",
        )))
    };
    replay
        .app
        .world_mut()
        .get_mut::<TerminalRenderConfig>(replay.entity)
        .unwrap()
        .font = crate::render::FontFaces::regular(other);
    for _ in 0..4 {
        replay.step();
    }
    replay.write(1, "a\u{301}", TerminalStyle::new());
    replay.assert_matches_full("replaced");
    let state = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap();
    let used = (state.glyph_atlas.cursor.y + state.glyph_atlas.row_height + 1) as usize
        * state.glyph_atlas.size as usize
        * 4;
    assert!(
        replay.atlas.pixels[..used] == state.glyph_atlas.shadow[..used],
        "every atlas entry was uploaded"
    );
}

#[test]
fn a_recreated_device_gets_every_atlas_entry_and_row_again() {
    let mut replay = Replay::new("jetbrains-mono", (6, 2), TerminalSizing::font(18.0), 1.0);
    replay.write(0, "abc\u{2592}", TerminalStyle::new());
    replay.assert_matches_full("initial");
    // A recreated render device starts with a blank texture and atlas and
    // counts itself; the idle terminal re-uploads every entry and repaints.
    replay.atlas = Atlas::default();
    replay.canvas = Canvas::new(replay.canvas.size);
    replay
        .app
        .world()
        .resource::<SceneQueue>()
        .device
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    replay.assert_matches_full("after the reset");
    let scene_fresh = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap()
        .glyph_atlas
        .fresh;
    assert!(!scene_fresh, "the rebuilt entries went out with the scene");
}

#[test]
fn wide_and_translucent_block_elements_cover_their_cells_once() {
    // 18 px DejaVu Sans Mono: cells 11 pixels wide, so Ghostty's
    // complementary rounding makes quadrant rectangles overlap.
    let mut replay = Replay::new("dejavu-sans-mono", (5, 1), TerminalSizing::font(18.0), 1.0);
    replay
        .app
        .world_mut()
        .get_mut::<TerminalRenderConfig>(replay.entity)
        .unwrap()
        .theme
        .foreground = Color::srgba(1.0, 1.0, 1.0, 0.5);
    let black = TerminalStyle::new().bg(TerminalColor::Rgb(0, 0, 0));
    {
        let mut update = replay.grid();
        update.set_cell((0, 0), &TerminalCell::wide("█", 2).with_style(black));
        update.set_cell((3, 0), &TerminalCell::new("▙").with_style(black));
    }
    replay.assert_matches_full("blocks");
    let cell = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap()
        .raster()
        .cell_size
        .as_uvec2();
    let pixel = |x: u32, y: u32| replay.canvas.pixels[(y * replay.canvas.size.x + x) as usize];
    assert!(
        cell.x % 2 == 1,
        "an odd width makes quadrants overlap: {cell:?}"
    );
    // The wide full block fills both of its columns.
    let white = pixel(0, 0);
    for x in 0..2 * cell.x {
        for y in 0..cell.y {
            assert_eq!(pixel(x, y), white, "wide block at ({x},{y})");
        }
    }
    // `▙` at an odd cell size: every covered pixel is covered exactly once.
    let covered: Vec<[u8; 4]> = (0..cell.y)
        .flat_map(|y| (0..cell.x).map(move |x| (x, y)))
        .map(|(x, y)| pixel(3 * cell.x + x, y))
        .filter(|p| p[0] > 0)
        .collect();
    assert!(!covered.is_empty());
    assert!(covered.iter().all(|p| *p == covered[0]), "{covered:?}");
    // A wide block cut by a shrink is drawn in the one column left of it.
    replay
        .grid()
        .set_cell((3, 0), &TerminalCell::wide("█", 2).with_style(black));
    replay.assert_matches_full("wide block at the edge");
    replay.grid().resize((4, 1));
    replay.assert_matches_full("wide block clipped by a shrink");
    let clipped = replay.grid().cell((3, 0)).unwrap().occupancy();
    assert_eq!(clipped, CellOccupancy::Single);
    assert_eq!(replay.canvas.size.x, 4 * cell.x);
    for x in 3 * cell.x..4 * cell.x {
        let shown = replay.canvas.pixels[x as usize];
        assert_eq!(shown, white, "clipped block at {x}");
    }
}

#[test]
fn unextracted_scenes_drop_entries_from_before_an_atlas_clear() {
    let mut replay = Replay::new("cascadia-mono", (8, 2), TerminalSizing::font(40.0), 1.0);
    replay.write(0, "日本語中", TerminalStyle::new());
    replay.write(1, "文字漢", TerminalStyle::new());
    // Nothing extracts this scene; then the atlas is cleared, as an
    // overflow rebuild does, and the next scene carries every entry.
    replay.app.update();
    {
        let queued = queued(replay.app.world(), replay.entity);
        assert!(!queued.unwrap().atlas_uploads.is_empty());
        let mut state = replay
            .app
            .world_mut()
            .get_mut::<BatchMainState>(replay.entity)
            .unwrap();
        state.shapes.clear();
        state.glyph_atlas.clear();
    }
    replay.write(0, "a", TerminalStyle::new());
    for _ in 0..4 {
        replay.app.update();
    }
    let scene = queued(replay.app.world(), replay.entity).expect("a pending scene");
    assert!(scene.atlas_fresh);
    // Entries from before the clear would overlap the new ones.
    let uploads = &scene.atlas_uploads;
    for (i, a) in uploads.iter().enumerate() {
        for b in &uploads[i + 1..] {
            let apart = a.origin.x + a.size.x <= b.origin.x
                || b.origin.x + b.size.x <= a.origin.x
                || a.origin.y + a.size.y <= b.origin.y
                || b.origin.y + b.size.y <= a.origin.y;
            assert!(
                apart,
                "overlapping uploads at {} and {}",
                a.origin, b.origin
            );
        }
    }
    replay.step();
    replay.assert_matches_full("after the clear");
}

/// The atlas starts small and grows with the glyphs shown: the grown atlas
/// is a new texture that receives every entry.
#[test]
fn a_grown_atlas_receives_every_entry() {
    let mut replay = Replay::new("jetbrains-mono", (16, 4), TerminalSizing::font(128.0), 1.0);
    replay.write(0, "small", TerminalStyle::new());
    replay.assert_matches_full("before growing");
    assert_eq!(replay.atlas.size, GLYPH_ATLAS_SIZE / 4);
    replay.write(1, "ABCDEFGHIJKLMNOP", TerminalStyle::new());
    replay.write(2, "QRSTUVWXYZabcdef", TerminalStyle::new());
    replay.write(3, "ghijklmnopqrstuv", TerminalStyle::new());
    replay.assert_matches_full("after growing");
    assert!(replay.atlas.size > GLYPH_ATLAS_SIZE / 4);
    let scene_atlas = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap()
        .glyph_atlas
        .size;
    assert_eq!(replay.atlas.size, scene_atlas);
}

/// Decorations are not tracked beyond their row, so they are kept inside it
/// even where a row is a single pixel tall.
#[test]
fn decorations_stay_inside_their_row() {
    let sizing = TerminalSizing::Fixed {
        cell_size: Vec2::new(8.0, 1.0),
        font_size: 1.0,
    };
    let mut replay = Replay::new("jetbrains-mono", (4, 3), sizing, 1.0);
    let lines = StyleFlags::CROSSED_OUT | StyleFlags::UNDERLINED;
    replay.write(0, "    ", TerminalStyle::new().with(lines));
    replay.assert_matches_full("decorated");
    replay.write(0, "    ", TerminalStyle::new());
    replay.assert_matches_full("plain again");
}

/// The last scene's replacing quads (background runs and band clears) in
/// paint order, in cells, with whether each is a full-width theme clear.
fn background_cells(replay: &Replay) -> Vec<(IRect, bool)> {
    let state = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap();
    let cell = state.raster().cell_size;
    let theme = state.palette.background.linear.to_f32_array();
    let scene = replay.last.as_ref().expect("a scene was replayed");
    let size = scene.destination_size.as_vec2();
    let columns = (size.x / cell.x).round() as i32;
    scene
        .batches
        .iter()
        .filter(|batch| batch.blend == Blend::Replace)
        .flat_map(|batch| &scene.instances[batch.start as usize..][..batch.count as usize])
        .map(|quad| {
            let f = quad.floats();
            let min = Vec2::new((f[0] + 1.0) / 2.0 * size.x, (1.0 - f[1]) / 2.0 * size.y);
            let max = Vec2::new((f[2] + 1.0) / 2.0 * size.x, (1.0 - f[3]) / 2.0 * size.y);
            let rect = IRect::from_corners(
                (min / cell).round().as_ivec2(),
                (max / cell).round().as_ivec2(),
            );
            let clear = rect.min.x == 0 && rect.max.x == columns && f[8..12] == theme;
            (rect, clear)
        })
        .collect()
}

/// A full scene merges a background run into the identical, aligned run of
/// the row above; a gap, another color or a shifted span starts a new quad.
/// A partial scene clears each repainted row before its own runs and merges
/// nothing across rows, including rows repainted because old ink reached them.
#[test]
fn backgrounds_merge_across_rows_only_in_full_scenes() {
    let mut replay = Replay::new(
        "cascadia-mono",
        (10, 7),
        TerminalSizing::FromFont {
            font_size: 24.0,
            line_height: 0.85,
        },
        1.0,
    );
    let tall = "Ẫ\u{302}\u{303}ǺZ\u{302}\u{303}\u{304}ع ح q\u{307}\u{328}";
    let (red, green) = (background(200, 30, 30), background(30, 200, 30));
    let spans = [
        (0, 0..3, red),
        (1, 0..3, red),
        (2, 1..4, red),
        (3, 1..4, green),
        (5, 1..4, green),
    ];
    let mut grid = TerminalGrid::new((10, 7));
    grid.set_cursor_visible(false);
    for (row, columns, style) in spans {
        for column in columns {
            grid.set_cell((column, row), &TerminalCell::new(" ").with_style(style));
        }
    }
    replay
        .app
        .world_mut()
        .entity_mut(replay.entity)
        .insert(grid);
    replay.assert_matches_full("full scene");
    let cells = |x0, y0, x1, y1| (IRect::new(x0, y0, x1, y1), false);
    assert_eq!(
        background_cells(&replay),
        [
            cells(0, 0, 3, 2),
            cells(1, 2, 4, 3),
            cells(1, 3, 4, 4),
            cells(1, 5, 4, 6)
        ]
    );

    // Both identical runs repaint: each row is cleared before its own run.
    for row in [0, 1] {
        replay.grid().set_cell((9, row), &TerminalCell::new("x"));
    }
    replay.assert_matches_full("aligned rows repainted");
    let band = |row| (IRect::new(0, row, 10, row + 1), true);
    assert_eq!(
        background_cells(&replay),
        [band(0), cells(0, 0, 3, 1), band(1), cells(0, 1, 3, 2)]
    );

    // Ink overflowing row 3 repaints its neighbours too.
    replay.write(3, tall, green);
    replay.assert_matches_full("overflowing row rewritten");
    let reach = replay
        .app
        .world()
        .get::<BatchMainState>(replay.entity)
        .unwrap()
        .rows()
        .reach(3);
    assert!(reach.up >= 1 && reach.down >= 1, "{reach:?}");
    replay.write(3, "plain", green);
    replay.assert_matches_full("overflow removed");
    let quads = background_cells(&replay);
    let mut rows = Vec::new();
    for (rect, clear) in &quads {
        assert_eq!(rect.height(), 1, "no run spans rows: {quads:?}");
        if *clear {
            rows.push(rect.min.y);
        } else {
            assert_eq!(
                rows.last(),
                Some(&rect.min.y),
                "a run follows its row's clear: {quads:?}"
            );
        }
    }
    for row in [2, 3, 4] {
        assert!(rows.contains(&row), "row {row} repainted: {quads:?}");
    }
}
