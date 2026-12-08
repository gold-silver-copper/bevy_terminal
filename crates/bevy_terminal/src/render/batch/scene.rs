//! CPU scene construction, glyph fitting, and quad geometry.
use super::super::{CursorStyle, pixel_rect};
use super::quad::{ClipScale, Ink};
#[cfg(test)]
use super::shaping::CachedGlyph;
use super::shaping::{
    CachedRun, Run, RunLayout, ShapeCaches, ShapeContext, UnifiedGlyphAtlas, block_key, cached_run,
    is_powerline, is_symbol,
};
use super::sprite::{self, sprite_codepoint};
use super::{
    BatchScene, Blend, BlinkPhases, DrawBatch, Face, Palette, QuadInstance, RasterMetrics,
    ResolvedStyle, TerminalRenderConfig, TerminalStats, TextContext, terminal_pixel_size,
    visible_cursor,
};
use crate::grid::TerminalGrid;
use crate::scene::{StyleFlags, TerminalCell, TerminalStyle};
use bevy::prelude::*;
use std::borrow::Cow;
use std::ops::Range;

#[derive(Default)]
pub(super) struct SceneScratch {
    /// Background rectangles in pixel space, so adjoining rows can merge
    /// before conversion to clip-space quads.
    pub(super) background_rects: Vec<(Rect, LinearRgba)>,
    /// Indices into `background_rects` emitted for the previous row.
    pub(super) prev_runs: Vec<usize>,
    /// Indices into `background_rects` emitted for the current row.
    pub(super) current_runs: Vec<usize>,
    pub(super) decorations: Vec<QuadInstance>,
    /// Resolved styles for rows touched in this scene, indexed per row via
    /// [`RowPaint::styles`].
    pub(super) styles: Vec<ResolvedStyle>,
    /// What this scene does with each row.
    pub(super) painting: Vec<RowPaint>,
    /// Glyphs of the last full scene before clipping, recorded for the probe.
    #[cfg(test)]
    pub(super) probe: Option<super::probe::ProbeRecord>,
}

/// What a scene does with one row.
#[derive(Default)]
pub(super) struct RowPaint {
    /// Whether the scene repaints the row's band.
    repaint: bool,
    /// Whether the row holds blinking text (valid once `styles` is populated).
    blinks: bool,
    /// Slice of `SceneScratch::styles` holding this row's resolved styles.
    styles: Option<Range<usize>>,
    /// The row's background runs, once its backgrounds are laid out.
    backgrounds: Vec<BackgroundRun>,
}

impl SceneScratch {
    pub(super) fn clear(&mut self) {
        self.background_rects.clear();
        self.prev_runs.clear();
        self.current_runs.clear();
        self.decorations.clear();
        self.styles.clear();
        for row in &mut self.painting {
            row.repaint = false;
            row.blinks = false;
            row.styles = None;
            row.backgrounds.clear();
        }
    }
}

/// Has the scene repaint `rows`.
fn mark_repaint(painting: &mut [RowPaint], rows: Range<usize>) {
    for row in painting.get_mut(rows).unwrap_or_default() {
        row.repaint = true;
    }
}

/// Records a background run, extending an identically aligned run from the
/// previous row into one taller rectangle when possible.
///
/// Both rows' runs come in column order, so `prev_runs` only moves forward:
/// the runs left of this one are dropped from it.
pub(super) fn merge_background_rect(
    rects: &mut Vec<(Rect, LinearRgba)>,
    prev_runs: &mut &[usize],
    current_runs: &mut Vec<usize>,
    geometry: Rect,
    color: LinearRgba,
) {
    while let Some((&index, rest)) = prev_runs.split_first()
        && let Some((rect, existing)) = rects.get_mut(index)
        && rect.min.x <= geometry.min.x
    {
        *prev_runs = rest;
        if *existing == color
            && rect.min.x == geometry.min.x
            && rect.width() == geometry.width()
            && (rect.max.y - geometry.min.y).abs() < 0.01
        {
            // Anchor the merged bottom edge on the current row's own geometry
            // so accumulated float error cannot drift the rectangle.
            rect.max.y = geometry.max.y;
            current_runs.push(index);
            return;
        }
    }
    rects.push((geometry, color));
    current_runs.push(rects.len() - 1);
}

/// A run of a row's cells whose backgrounds share one luminance, as
/// `[left, right)` texture pixels.
#[derive(Clone, Copy, Debug)]
pub(super) struct BackgroundRun {
    left: f32,
    right: f32,
    /// Linear luminance, against which glyphs over the run are corrected.
    luminance: f32,
}

/// How many rows above and below its own a row's glyph ink reaches.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct RowReach {
    pub(super) up: u16,
    pub(super) down: u16,
}

impl RowReach {
    /// The rows `row`'s ink covers, cut to a grid `height` rows tall.
    pub(super) fn rows(self, row: u16, height: u16) -> Range<usize> {
        usize::from(row.saturating_sub(self.up))
            ..usize::from(row.saturating_add(self.down).saturating_add(1).min(height))
    }

    /// The reach of ink spanning `top..bottom` pixels from a row of `cell_height`.
    pub(super) fn of(top: f32, bottom: f32, cell_height: f32) -> Self {
        let rows = |pixels: f32| {
            (pixels.max(0.0) / cell_height)
                .ceil()
                .min(f32::from(u16::MAX)) as u16
        };
        Self {
            up: rows(-top),
            down: rows(bottom - cell_height),
        }
    }

    pub(super) fn union(self, other: Self) -> Self {
        Self {
            up: self.up.max(other.up),
            down: self.down.max(other.down),
        }
    }
}

/// What the last layout of each row left behind: how far its ink reaches,
/// and whether it holds blinking text, so blink phases repaint only those rows.
#[derive(Default)]
pub(super) struct RowStates {
    rows: Vec<RowState>,
}

#[derive(Clone, Copy, Default)]
struct RowState {
    reach: RowReach,
    blinks: bool,
}

impl RowStates {
    /// Forgets every row; `height` rows start with no reach and no blinking.
    fn reset(&mut self, height: u16) {
        self.rows.clear();
        self.rows.resize(usize::from(height), RowState::default());
    }

    pub(super) fn reach(&self, row: u16) -> RowReach {
        self.rows
            .get(usize::from(row))
            .map(|state| state.reach)
            .unwrap_or_default()
    }

    fn set(&mut self, row: u16, reach: RowReach, blinks: bool) {
        if let Some(state) = self.rows.get_mut(usize::from(row)) {
            *state = RowState { reach, blinks };
        }
    }

    /// The rows holding `SLOW_BLINK` or `RAPID_BLINK` text.
    pub(super) fn blinking(&self) -> impl Iterator<Item = u16> + '_ {
        (0..)
            .zip(&self.rows)
            .filter(|(_, state)| state.blinks)
            .map(|(row, _)| row)
    }

    #[cfg(test)]
    pub(super) fn reaches(&self) -> impl Iterator<Item = RowReach> + '_ {
        self.rows.iter().map(|row| row.reach)
    }
}

/// One placed glyph geometry passed to band clipping/emission helpers.
#[derive(Clone, Copy)]
struct GlyphPiece {
    texture: AssetId<Image>,
    geometry: Rect,
    uv: Vec4,
    color: LinearRgba,
    ink: GlyphInk,
}

/// Output buffers written while emitting rows in Pass 2.
struct RowOutput<'a> {
    quads: &'a mut SceneQuads,
    decorations: Option<&'a mut Vec<QuadInstance>>,
    #[cfg(test)]
    probe: Option<&'a mut super::probe::ProbeRecord>,
}

/// What a glyph quad draws in [`emit_glyph_in_band`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GlyphInk {
    /// A solid rectangle (an opaque block element) rather than atlas texels.
    Solid,
    /// Atlas coverage in the glyph's colour.
    Coverage,
    /// Atlas colour texels (emoji).
    Color,
}

/// Resolves `row`'s cell styles into `styles` once, caching the resulting
/// slice range and blink flag on `paint`.
fn ensure_row_styles(
    grid: &TerminalGrid,
    palette: &Palette,
    row: u16,
    styles: &mut Vec<ResolvedStyle>,
    paint: &mut RowPaint,
) -> Range<usize> {
    if let Some(range) = paint.styles.clone() {
        return range;
    }
    let start = styles.len();
    let mut blinks = false;
    let mut prev: Option<(TerminalStyle, ResolvedStyle)> = None;
    for cell in grid.row(row) {
        let resolved = match prev {
            Some((style, resolved)) if style == cell.style => resolved,
            _ => {
                let resolved = ResolvedStyle::new(cell, palette);
                prev = Some((cell.style, resolved));
                resolved
            }
        };
        blinks |= resolved.any(StyleFlags::SLOW_BLINK | StyleFlags::RAPID_BLINK);
        styles.push(resolved);
    }
    let range = start..styles.len();
    paint.styles = Some(range.clone());
    paint.blinks = blinks;
    range
}

/// Looks up or shapes the cached run for one cell, using direct array tables
/// for single-byte ASCII and Block Elements (`U+2580..=U+259F`).
#[inline]
fn lookup_cell_run<'s>(
    shape: &'s mut ShapeContext<'_, '_>,
    symbol: &str,
    face: Face,
    columns: u16,
    ascii_byte: Option<u8>,
    block_idx: Option<u8>,
) -> Cow<'s, CachedRun> {
    if columns == 1 {
        let cached = ascii_byte
            .and_then(|byte| shape.shapes.lookup_ascii_index(face, byte))
            .or_else(|| block_idx.and_then(|block| shape.shapes.lookup_block_index(face, block)));
        if let Some(index) = cached {
            return match shape.shapes.run(index) {
                Some(run) => Cow::Borrowed(run),
                None => Cow::Owned(CachedRun::empty()),
            };
        }
    }
    cached_run(
        shape,
        Run {
            text: symbol,
            face,
            columns,
        },
    )
}

/// Builds the scene that repaints the rows `repaint` names.
///
/// Glyph ink is not confined to its row: like Ghostty, accents, stacked marks
/// and tall scripts overflow into the rows above and below, and only the
/// texture's edges clip them. Rows remain the unit of repaint, so a partial
/// scene must reproduce exactly what a full one draws in the rows it repaints:
///
/// - a changed row also repaints the rows its previous and its new ink reach
///   (`reach` records, per row, how far its drawn ink reaches);
/// - Pass 1 lays out the repainted rows' clears, backgrounds and luminance
///   runs, and writes the background quads first;
/// - Pass 2 walks rows in ascending row-major order and emits glyphs directly
///   into `SceneQuads` (using Pass 1's background runs for any row a glyph
///   touches), followed by merged decorations and the cursor.
pub(super) fn build_scene(
    input: SceneInput<'_>,
    cx: &mut TextContext<'_>,
    shapes: &mut ShapeCaches,
    glyph_atlas: &mut UnifiedGlyphAtlas,
    scratch: &mut SceneScratch,
    rows: &mut RowStates,
    stats: &mut TerminalStats,
) -> BatchScene {
    let SceneInput {
        grid,
        config,
        palette,
        raster,
        repaint,
        destination,
        blink,
    } = input;
    let full = matches!(repaint, Repaint::Full);
    let size = terminal_pixel_size(grid.size(), &raster).as_vec2();
    let clip_scale = ClipScale::new(size);
    let height = grid.size().height;
    let cell_width = raster.cell_size.x;
    let cell_height = raster.cell_size.y;
    scratch.clear();
    // The probe records full scenes only.
    #[cfg(test)]
    let mut probe = scratch.probe.take().map(|mut probe| {
        if full {
            probe.clear();
        }
        probe
    });
    if full || rows.rows.len() != usize::from(height) {
        // Nothing drawn before a full scene survives it.
        rows.reset(height);
    }
    let SceneScratch {
        background_rects,
        prev_runs,
        current_runs,
        decorations,
        styles,
        painting,
        ..
    } = scratch;
    painting.resize_with(usize::from(height), RowPaint::default);

    let mut shape = ShapeContext {
        layout: RunLayout {
            config,
            raster,
            viewport: size,
        },
        cx: &mut *cx,
        shapes: &mut *shapes,
        atlas: &mut *glyph_atlas,
        stats: &mut *stats,
    };

    // Determine the complete set of rows whose bands are repainted.
    match repaint {
        Repaint::Full => mark_repaint(painting, 0..usize::from(height)),
        Repaint::Rows(changed) => {
            for &row in changed {
                mark_repaint(painting, rows.reach(row).rows(row, height));
            }
            for &row in changed {
                let Some(paint) = painting.get_mut(usize::from(row)) else {
                    continue;
                };
                let style_range = ensure_row_styles(grid, palette, row, styles, paint);
                let blinks = paint.blinks;
                let row_styles = styles.get(style_range).unwrap_or_default();
                let row_reach =
                    measure_row_reach(grid.row(row), row_styles, raster, blink, &mut shape);
                rows.set(row, row_reach, blinks);
                mark_repaint(painting, row_reach.rows(row, height));
            }
        }
    }

    // Pass 1: lay out backgrounds and luminance runs for every repainted row
    // in ascending row order.
    let theme_background = palette.background.linear;
    let mut painted_rows = 0usize;
    for row in 0..height {
        let Some(paint) = painting.get_mut(usize::from(row)) else {
            continue;
        };
        if !paint.repaint {
            continue;
        }
        painted_rows += 1;
        let style_range = ensure_row_styles(grid, palette, row, styles, paint);
        let row_styles = styles.get(style_range).unwrap_or_default();
        if !full {
            // Partial repaints interleave a per-row clear with that row's runs,
            // so later rows' clears would overwrite runs merged upward; merge
            // vertically only in full rebuilds (which have no per-row clears).
            background_rects.push((
                pixel_rect(0.0, f32::from(row) * cell_height, size.x, cell_height),
                theme_background,
            ));
        }
        current_runs.clear();
        let mut prev_slice = &prev_runs[..];
        let mut start = 0;
        for run in row_styles.chunk_by(|a, b| a.background == b.background) {
            let Some(first_style) = run.first() else {
                continue;
            };
            let color = first_style.background;
            let end = start + run.len();
            // Adjacent runs of equal luminance correct identically: merge them.
            let left = start as f32 * cell_width;
            let right = end as f32 * cell_width;
            let run_luminance = first_style.background_luminance;
            match paint.backgrounds.last_mut() {
                Some(last) if last.luminance == run_luminance && last.right == left => {
                    last.right = right;
                }
                _ => paint.backgrounds.push(BackgroundRun {
                    left,
                    right,
                    luminance: run_luminance,
                }),
            }
            // The theme background is already there: cleared by a full scene,
            // replaced by a partial one's band clear.
            if color != theme_background {
                let geometry = pixel_rect(
                    left,
                    f32::from(row) * cell_height,
                    run.len() as f32 * cell_width,
                    cell_height,
                );
                if full {
                    merge_background_rect(
                        background_rects,
                        &mut prev_slice,
                        current_runs,
                        geometry,
                        color,
                    );
                } else {
                    background_rects.push((geometry, color));
                }
            }
            start = end;
        }
        std::mem::swap(prev_runs, current_runs);
    }

    // Write quads once, in paint order: backgrounds, glyphs, decorations, cursor.
    let primary_atlas = shape.atlas.id;
    let estimated_glyphs = painted_rows.saturating_mul(usize::from(grid.size().width));
    let mut quads = SceneQuads::with_capacity(background_rects.len() + estimated_glyphs + 1);
    quads.extend(
        primary_atlas,
        Blend::Replace,
        background_rects
            .iter()
            .map(|&(geometry, color)| QuadInstance::solid_scaled(geometry, color, clip_scale)),
    );
    let background_quads = quads.instances.len();

    // Pass 2: emit glyphs directly in ascending row-major order, plus merged
    // horizontal decorations for repainted rows.
    let frame = SceneFrame {
        raster,
        size,
        clip_scale,
        height,
        blink,
    };
    for row in 0..height {
        let repaint_row = painting
            .get(usize::from(row))
            .is_some_and(|paint| paint.repaint);
        if !repaint_row {
            let row_reach = rows.reach(row);
            if row_reach == RowReach::default()
                || !painting
                    .get(row_reach.rows(row, height))
                    .is_some_and(|band| band.iter().any(|reached| reached.repaint))
            {
                continue;
            }
            if let Some(paint) = painting.get_mut(usize::from(row)) {
                ensure_row_styles(grid, palette, row, styles, paint);
            }
        }
        let Some((style_range, blinks)) = painting
            .get(usize::from(row))
            .and_then(|paint| Some((paint.styles.clone()?, paint.blinks)))
        else {
            continue;
        };
        let row_styles = styles.get(style_range).unwrap_or_default();
        let row_reach = emit_row(
            frame,
            RowInput {
                row,
                repaint_row,
                cells: grid.row(row),
                styles: row_styles,
            },
            painting,
            &mut shape,
            RowOutput {
                quads: &mut quads,
                decorations: repaint_row.then_some(decorations),
                #[cfg(test)]
                probe: probe.as_mut().filter(|_| full),
            },
        );
        if full {
            rows.set(row, row_reach, blinks);
        }
    }

    #[cfg(test)]
    if let Some(probe) = probe.as_mut().filter(|_| full) {
        probe.quads = quads.instances.clone();
        probe.target = size;
    }

    quads.extend(primary_atlas, Blend::Alpha, decorations.iter().copied());
    let mut solid_quads = background_quads + decorations.len();

    if let Some(position) = visible_cursor(grid)
        && !blink.cursor_hidden
        && painting
            .get(usize::from(position.y))
            .is_some_and(|paint| paint.repaint)
    {
        let cell = raster.cell_size;
        let thickness = raster.scale.round().max(1.0) * 2.0;
        // How far below its cell's top the cursor starts, and its size.
        let (top, extent) = match config.cursor.style {
            CursorStyle::Block => (0.0, cell),
            CursorStyle::Bar => (0.0, Vec2::new(thickness.min(cell.x), cell.y)),
            CursorStyle::Underline => (
                (cell.y - thickness).max(0.0),
                Vec2::new(cell.x, thickness.min(cell.y)),
            ),
        };
        let origin =
            Vec2::new(f32::from(position.x), f32::from(position.y)) * cell + Vec2::new(0.0, top);
        let cursor = Rect::from_corners(origin, origin + extent);
        solid_quads += 1;
        quads.push(
            primary_atlas,
            Blend::Alpha,
            QuadInstance::solid_scaled(cursor, config.cursor.color, clip_scale),
        );
    }

    #[cfg(test)]
    {
        scratch.probe = probe;
    }
    stats.changed_rows = u32::try_from(painted_rows).unwrap_or(u32::MAX);
    stats.solid_quads = u32::try_from(solid_quads).unwrap_or(u32::MAX);
    stats.glyph_quads = u32::try_from(quads.instances.len() - solid_quads).unwrap_or(u32::MAX);
    let SceneQuads { instances, batches } = quads;
    let (atlas_uploads, atlas_fresh) = glyph_atlas.take_uploads();
    BatchScene {
        submission: None,
        destination,
        atlas: glyph_atlas.id,
        atlas_size: glyph_atlas.size,
        atlas_uploads,
        atlas_fresh,
        destination_size: size.as_uvec2(),
        instances,
        batches,
        clear: full.then_some(config.theme.background),
    }
}

/// What a scene draws: a grid with its configuration,
/// resolved theme and raster metrics, the rows to repaint, the target
/// texture and the blink phases.
#[derive(Clone, Copy)]
pub(super) struct SceneInput<'a> {
    pub(super) grid: &'a TerminalGrid,
    pub(super) config: &'a TerminalRenderConfig,
    pub(super) palette: &'a Palette,
    pub(super) raster: RasterMetrics,
    pub(super) repaint: Repaint<'a>,
    pub(super) destination: AssetId<Image>,
    pub(super) blink: BlinkPhases,
}

/// The rows a scene repaints.
#[derive(Clone, Copy)]
pub(super) enum Repaint<'a> {
    /// Every row, on a cleared texture.
    Full,
    /// These rows (and those their ink reaches), over what is drawn.
    Rows(&'a [u16]),
}

/// Per-scene constants shared across Pass 2 row emission.
#[derive(Clone, Copy)]
struct SceneFrame {
    raster: RasterMetrics,
    size: Vec2,
    clip_scale: ClipScale,
    height: u16,
    blink: BlinkPhases,
}

/// Inputs for emitting one row in Pass 2.
#[derive(Clone, Copy)]
struct RowInput<'a> {
    row: u16,
    repaint_row: bool,
    cells: &'a [TerminalCell],
    styles: &'a [ResolvedStyle],
}

/// Pre-measures a changed row's vertical ink reach on partial repaints (also
/// warming `ShapeCaches` so Pass 2 hits the cache).
fn measure_row_reach(
    cells: &[TerminalCell],
    row_styles: &[ResolvedStyle],
    raster: RasterMetrics,
    blink: BlinkPhases,
    shape: &mut ShapeContext<'_, '_>,
) -> RowReach {
    let cell_width = raster.cell_size.x;
    let cell_height = raster.cell_size.y;
    let mut row_reach = RowReach::default();
    let mut column = 0;
    while let (Some(cell), Some(&style)) = (cells.get(column), row_styles.get(column)) {
        if cell.is_continuation() {
            column += 1;
            continue;
        }
        let width = usize::from(cell.occupancy().columns());
        if style.any(StyleFlags::HIDDEN) || blink.hides(&style) {
            column += width;
            continue;
        }
        let symbol = cell.symbol();
        let bytes = symbol.as_bytes();
        if let [byte] = *bytes
            && byte < 0x80
        {
            if byte != b' ' {
                let shaped =
                    lookup_cell_run(shape, symbol, style.face(), width as u16, Some(byte), None);
                row_reach = row_reach.union(shaped.reach);
            }
        } else if !bytes.is_empty() {
            let block_idx = block_key(symbol);
            let sprite = block_idx
                .map(|b| 0x2580 + u32::from(b))
                .or_else(|| sprite_codepoint(symbol));
            if let Some([x0, y0, x1, y1]) = sprite.and_then(|codepoint| {
                sprite::solid_block(
                    codepoint,
                    sprite::Metrics {
                        cell_width: cell_width as u32 * width as u32,
                        cell_height: cell_height as u32,
                        box_thickness: raster.box_thickness,
                    },
                )
            }) {
                if x0 < x1 && y0 < y1 {
                    row_reach = row_reach.union(RowReach::of(y0 as f32, y1 as f32, cell_height));
                }
            } else {
                let columns = if sprite.is_some() {
                    width
                } else {
                    visual_columns(cells, column, width)
                };
                let shaped =
                    lookup_cell_run(shape, symbol, style.face(), columns as u16, None, block_idx);
                row_reach = row_reach.union(shaped.reach);
            }
        }
        column += width;
    }
    row_reach
}

/// Emits one row's glyphs directly into `out.quads` and (when `out.decorations`
/// is `Some`) records its merged horizontal underlines and strike-throughs.
fn emit_row(
    frame: SceneFrame,
    input: RowInput<'_>,
    painting: &[RowPaint],
    shape: &mut ShapeContext<'_, '_>,
    mut out: RowOutput<'_>,
) -> RowReach {
    let RowInput {
        row,
        repaint_row,
        cells,
        styles: row_styles,
    } = input;
    let SceneFrame {
        raster,
        size,
        clip_scale,
        blink,
        ..
    } = frame;
    let cell_width = raster.cell_size.x;
    let cell_height = raster.cell_size.y;
    let cell_y = f32::from(row) * cell_height;
    let band = pixel_rect(0.0, cell_y, size.x, cell_height);
    let row_backgrounds = painting
        .get(usize::from(row))
        .map_or(&[][..], |paint| &paint.backgrounds);
    let thickness = raster.scale.round().max(1.0).min(cell_height);
    let underline_y = cell_y
        + (cell_height - 2.0 * thickness)
            .max(0.0)
            .min(cell_height - thickness);
    let strike_y = cell_y + (cell_height * 0.55).min(cell_height - thickness);
    let mut active_underline: Option<(f32, f32, LinearRgba)> = None;
    let mut active_strike: Option<(f32, f32, LinearRgba)> = None;
    let flush_line = |active: &mut Option<(f32, f32, LinearRgba)>,
                      y: f32,
                      out: &mut Option<&mut Vec<QuadInstance>>| {
        if let (Some((left, right, color)), Some(out)) = (active.take(), out.as_deref_mut()) {
            let rect = pixel_rect(left, y, right - left, thickness);
            out.push(QuadInstance::solid_scaled(rect, color, clip_scale));
        }
    };

    let mut row_reach = RowReach::default();
    let mut column = 0;
    while let (Some(cell), Some(&style)) = (cells.get(column), row_styles.get(column)) {
        if cell.is_continuation() {
            column += 1;
            continue;
        }
        // The grid clips every wide anchor's span to its row.
        let width = usize::from(cell.occupancy().columns());
        if style.any(StyleFlags::HIDDEN) || blink.hides(&style) {
            flush_line(&mut active_underline, underline_y, &mut out.decorations);
            flush_line(&mut active_strike, strike_y, &mut out.decorations);
            column += width;
            continue;
        }
        let cell_x = column as f32 * cell_width;
        let symbol = cell.symbol();
        let bytes = symbol.as_bytes();

        if let [byte] = *bytes
            && byte < 0x80
        {
            if byte != b' ' {
                let shaped =
                    lookup_cell_run(shape, symbol, style.face(), width as u16, Some(byte), None);
                row_reach = row_reach.union(shaped.reach);
                emit_run(
                    frame,
                    CellPlacement {
                        row,
                        repaint_row,
                        column,
                        width,
                        columns: width,
                        cell_x,
                        cell_y,
                        band,
                        symbol,
                        style,
                        sprite: false,
                    },
                    &shaped,
                    row_backgrounds,
                    painting,
                    out.quads,
                    #[cfg(test)]
                    out.probe.as_deref_mut(),
                );
            }
        } else if !bytes.is_empty() {
            let block_idx = block_key(symbol);
            let sprite = block_idx
                .map(|b| 0x2580 + u32::from(b))
                .or_else(|| sprite_codepoint(symbol));
            if let Some([x0, y0, x1, y1]) = sprite.and_then(|codepoint| {
                sprite::solid_block(
                    codepoint,
                    sprite::Metrics {
                        cell_width: cell_width as u32 * width as u32,
                        cell_height: cell_height as u32,
                        box_thickness: raster.box_thickness,
                    },
                )
            }) {
                // Opaque single-rectangle block elements are Ghostty's sprite
                // rectangles, drawn as solid quads in the glyphs' paint order
                // (combined quadrants overlap at odd sizes, so they are drawn
                // from the atlas instead).
                if x0 < x1 && y0 < y1 {
                    let geometry = pixel_rect(
                        cell_x + x0 as f32,
                        cell_y + y0 as f32,
                        (x1 - x0) as f32,
                        (y1 - y0) as f32,
                    );
                    if repaint_row
                        && y0 >= 0
                        && (y1 as f32) <= cell_height
                        && geometry.min.x >= 0.0
                        && geometry.max.x <= size.x
                    {
                        out.quads.push(
                            shape.atlas.id,
                            Blend::Alpha,
                            QuadInstance::solid_scaled(geometry, style.foreground, clip_scale),
                        );
                    } else {
                        row_reach =
                            row_reach.union(RowReach::of(y0 as f32, y1 as f32, cell_height));
                        emit_glyph_multiband(
                            out.quads,
                            GlyphPiece {
                                texture: shape.atlas.id,
                                geometry,
                                uv: Vec4::ZERO,
                                color: style.foreground,
                                ink: GlyphInk::Solid,
                            },
                            frame,
                            painting,
                        );
                    }
                }
            } else {
                // Sprites span their cells, like Ghostty's `gridWidth`; other
                // runs may use Ghostty's `constraintWidth`.
                let is_sprite = sprite.is_some();
                let columns = if is_sprite {
                    width
                } else {
                    visual_columns(cells, column, width)
                };
                let shaped =
                    lookup_cell_run(shape, symbol, style.face(), columns as u16, None, block_idx);
                row_reach = row_reach.union(shaped.reach);
                emit_run(
                    frame,
                    CellPlacement {
                        row,
                        repaint_row,
                        column,
                        width,
                        columns,
                        cell_x,
                        cell_y,
                        band,
                        symbol,
                        style,
                        sprite: is_sprite,
                    },
                    &shaped,
                    row_backgrounds,
                    painting,
                    out.quads,
                    #[cfg(test)]
                    out.probe.as_deref_mut(),
                );
            }
        }

        if out.decorations.is_some() {
            let cell_right = cell_x + width as f32 * cell_width;
            if style.any(StyleFlags::UNDERLINED) {
                match active_underline.as_mut() {
                    Some((_, right, color))
                        if *color == style.underline && (*right - cell_x).abs() < 0.01 =>
                    {
                        *right = cell_right;
                    }
                    _ => {
                        flush_line(&mut active_underline, underline_y, &mut out.decorations);
                        active_underline = Some((cell_x, cell_right, style.underline));
                    }
                }
            } else {
                flush_line(&mut active_underline, underline_y, &mut out.decorations);
            }
            if style.any(StyleFlags::CROSSED_OUT) {
                match active_strike.as_mut() {
                    Some((_, right, color))
                        if *color == style.foreground && (*right - cell_x).abs() < 0.01 =>
                    {
                        *right = cell_right;
                    }
                    _ => {
                        flush_line(&mut active_strike, strike_y, &mut out.decorations);
                        active_strike = Some((cell_x, cell_right, style.foreground));
                    }
                }
            } else {
                flush_line(&mut active_strike, strike_y, &mut out.decorations);
            }
        }
        column += width;
    }
    flush_line(&mut active_underline, underline_y, &mut out.decorations);
    flush_line(&mut active_strike, strike_y, &mut out.decorations);
    row_reach
}

/// Per-cell placement arguments for [`emit_run`].
#[derive(Clone, Copy)]
struct CellPlacement<'a> {
    row: u16,
    repaint_row: bool,
    column: usize,
    width: usize,
    columns: usize,
    cell_x: f32,
    cell_y: f32,
    band: Rect,
    symbol: &'a str,
    style: ResolvedStyle,
    sprite: bool,
}

/// Emits one [`CachedRun`] directly into `quads`, choosing the tightest path
/// its precomputed bounds allow:
/// 1. In-cell fast path: single quad with `style.background_luminance`.
/// 2. Horizontal-only overflow: clipped to `row`'s band and `row_backgrounds`.
/// 3. Multi-row vertical overflow: clipped across every repainted band touched.
#[inline]
fn emit_run(
    frame: SceneFrame,
    cell: CellPlacement<'_>,
    shaped: &CachedRun,
    row_backgrounds: &[BackgroundRun],
    painting: &[RowPaint],
    quads: &mut SceneQuads,
    #[cfg(test)] mut probe: Option<&mut super::probe::ProbeRecord>,
) {
    let CellPlacement {
        row,
        repaint_row,
        column,
        width,
        columns,
        cell_x,
        cell_y,
        band,
        symbol,
        style,
        sprite,
    } = cell;
    #[cfg(not(test))]
    let _ = (row, column, symbol);
    #[cfg(test)]
    let probe_active = probe.is_some();
    #[cfg(not(test))]
    let probe_active = false;

    let foreground = style.foreground;
    let y_shift = if sprite {
        0.0
    } else {
        frame.raster.glyph_offset
    };

    // Fast path: every glyph fits inside its own cell, so there is no edge
    // shift, no clipping, no row overflow, and one background luminance.
    if shaped.in_cell && columns == width && repaint_row && !probe_active {
        let bg_l = style.background_luminance;
        for glyph in &shaped.glyphs {
            let geometry = pixel_rect(
                cell_x + glyph.offset.x,
                cell_y + glyph.offset.y + y_shift,
                glyph.size.x,
                glyph.size.y,
            );
            let ink = if glyph.alpha_mask {
                Ink::Coverage { background: bg_l }
            } else {
                Ink::Color
            };
            quads.push(
                glyph.texture,
                Blend::Alpha,
                QuadInstance::glyph_scaled(geometry, glyph.uv, foreground, ink, frame.clip_scale),
            );
        }
        return;
    }

    let shift_x = if sprite {
        0.0
    } else {
        run_edge_shift(shaped.ink_x, cell_x, frame.size.x)
    };
    let single_row = shaped.reach == RowReach::default() && repaint_row;

    for glyph in &shaped.glyphs {
        let geometry = pixel_rect(
            cell_x + glyph.offset.x + shift_x,
            cell_y + glyph.offset.y + y_shift,
            glyph.size.x,
            glyph.size.y,
        );
        #[cfg(test)]
        let first_quad = quads.instances.len();
        let ink = if glyph.alpha_mask {
            GlyphInk::Coverage
        } else {
            GlyphInk::Color
        };

        if single_row {
            let clipped = if geometry.min.x >= 0.0 && geometry.max.x <= frame.size.x {
                Some((geometry, glyph.uv))
            } else {
                clip_glyph_to_row(geometry, glyph.uv, band)
            };
            if let Some((piece, uv)) = clipped {
                emit_glyph_in_band(
                    quads,
                    GlyphPiece {
                        texture: glyph.texture,
                        geometry: piece,
                        uv,
                        color: foreground,
                        ink,
                    },
                    band,
                    row_backgrounds,
                    frame.clip_scale,
                );
            }
        } else {
            emit_glyph_multiband(
                quads,
                GlyphPiece {
                    texture: glyph.texture,
                    geometry,
                    uv: glyph.uv,
                    color: foreground,
                    ink,
                },
                frame,
                painting,
            );
        }

        #[cfg(test)]
        if let Some(probe) = probe.as_deref_mut() {
            let placed = probe.glyphs.len();
            probe.glyphs.push(super::probe::ProbeGlyph {
                symbol: symbol.to_owned(),
                row,
                column: column as u16,
                columns: columns as u16,
                sprite,
                color: !glyph.alpha_mask,
                texture: glyph.texture,
                uv: glyph.uv,
                geometry,
                placed,
                shift: shift_x,
            });
            probe.emitted.push(first_quad..quads.instances.len());
        }
    }
}

/// Clips `glyph.geometry` across every repainted row band it touches and emits
/// the resulting quads against each band's background runs.
fn emit_glyph_multiband(
    quads: &mut SceneQuads,
    glyph: GlyphPiece,
    frame: SceneFrame,
    painting: &[RowPaint],
) {
    let cell_height = frame.raster.cell_size.y;
    let first = (glyph.geometry.min.y / cell_height).floor().max(0.0) as u16;
    let last = ((glyph.geometry.max.y / cell_height).ceil() as u16).min(frame.height);
    let inside = last.checked_sub(first) == Some(1)
        && glyph.geometry.min.x >= 0.0
        && glyph.geometry.max.x <= frame.size.x;
    let rows = painting.get(first.into()..last.into()).unwrap_or_default();
    for (row, paint) in (first..last).zip(rows) {
        if !paint.repaint {
            continue;
        }
        let band = pixel_rect(0.0, f32::from(row) * cell_height, frame.size.x, cell_height);
        let clipped = if inside {
            Some((glyph.geometry, glyph.uv))
        } else {
            clip_glyph_to_row(glyph.geometry, glyph.uv, band)
        };
        let Some((piece, uv)) = clipped else {
            continue;
        };
        emit_glyph_in_band(
            quads,
            GlyphPiece {
                geometry: piece,
                uv,
                ..glyph
            },
            band,
            &paint.backgrounds,
            frame.clip_scale,
        );
    }
}

/// Emits one clipped glyph piece into `quads`, splitting coverage glyphs
/// across `backgrounds` when a piece spans multiple background luminances.
#[inline]
fn emit_glyph_in_band(
    quads: &mut SceneQuads,
    glyph: GlyphPiece,
    band: Rect,
    backgrounds: &[BackgroundRun],
    clip_scale: ClipScale,
) {
    let GlyphPiece {
        texture,
        geometry: piece,
        uv,
        color,
        ink,
    } = glyph;
    match ink {
        GlyphInk::Solid => {
            quads.push(
                texture,
                Blend::Alpha,
                QuadInstance::solid_scaled(piece, color, clip_scale),
            );
        }
        GlyphInk::Color => {
            quads.push(
                texture,
                Blend::Alpha,
                QuadInstance::glyph_scaled(piece, uv, color, Ink::Color, clip_scale),
            );
        }
        GlyphInk::Coverage => {
            // Runs are sorted and disjoint: coverage starts at the first one
            // the piece reaches and stops past its right edge. A piece inside
            // one run is drawn as it is.
            let first = backgrounds.partition_point(|run| run.right <= piece.min.x);
            for run in backgrounds
                .iter()
                .skip(first)
                .take_while(|run| run.left < piece.max.x)
            {
                let ink = Ink::Coverage {
                    background: run.luminance,
                };
                let part = if run.left <= piece.min.x && run.right >= piece.max.x {
                    Some((piece, uv))
                } else {
                    let run = Rect {
                        min: Vec2::new(run.left, band.min.y),
                        max: Vec2::new(run.right, band.max.y),
                    };
                    clip_glyph_to_row(piece, uv, run)
                };
                if let Some((part, uv)) = part {
                    quads.push(
                        texture,
                        Blend::Alpha,
                        QuadInstance::glyph_scaled(part, uv, color, ink, clip_scale),
                    );
                }
            }
        }
    }
}

/// Number of cells a run at `column` may visually occupy, after Ghostty's
/// `constraintWidth`: its declared `span`, except that a one-cell symbol
/// ([`is_symbol`]) followed by a blank cell may spread into that cell, unless
/// it is the row's last cell or directly follows another symbol that is not a
/// Powerline graphic (so runs of icons stay aligned). Logical occupancy is
/// unchanged: the blank neighbour still belongs to the terminal.
pub(super) fn visual_columns(cells: &[TerminalCell], column: usize, span: usize) -> usize {
    let symbol = |column: usize| cells.get(column).map(TerminalCell::symbol);
    let Some(next) =
        symbol(column + 1).filter(|_| span == 1 && symbol(column).is_some_and(is_symbol))
    else {
        return span;
    };
    if column
        .checked_sub(1)
        .and_then(symbol)
        .is_some_and(|previous| is_symbol(previous) && !is_powerline(previous))
    {
        return 1;
    }
    if next.is_empty() || next == " " || next == "\u{2002}" {
        2
    } else {
        1
    }
}

/// O(1) version of [`edge_shift`] using a [`CachedRun`]'s precomputed
/// horizontal ink extent.
#[inline]
fn run_edge_shift(ink_x: (f32, f32), x: f32, width: f32) -> f32 {
    let (left, right) = (x + ink_x.0, x + ink_x.1);
    if right <= left || right - left > width {
        0.0
    } else if left < 0.0 {
        super::metrics::snap(-left)
    } else if right > width {
        super::metrics::snap(width - right)
    } else {
        0.0
    }
}

/// Whole-pixel shift keeping a run drawn at `x` inside a texture `width`
/// pixels wide. Ordinary text keeps its bearings, like Ghostty, and overflows
/// into neighbouring cells; only ink that would cross the texture's outer
/// edge, where Ghostty has window padding, is pushed back in. A run wider
/// than the texture keeps its place.
#[cfg(test)]
pub(super) fn edge_shift(glyphs: &[CachedGlyph], x: f32, width: f32) -> f32 {
    let (left, right) = glyphs.iter().filter(|g| !g.ink.is_empty()).fold(
        (f32::INFINITY, f32::NEG_INFINITY),
        |(l, r), g| {
            (
                l.min(x + g.offset.x + g.ink.left),
                r.max(x + g.offset.x + g.ink.right),
            )
        },
    );
    if right <= left || right - left > width {
        0.0
    } else if left < 0.0 {
        super::metrics::snap(-left)
    } else if right > width {
        super::metrics::snap(width - right)
    } else {
        0.0
    }
}

/// Linear luminance of a colour, as Ghostty computes it.
#[cfg(test)]
pub(super) fn luminance(color: impl Into<LinearRgba>) -> f32 {
    let linear = color.into();
    0.2126 * linear.red + 0.7152 * linear.green + 0.0722 * linear.blue
}

/// Crops a glyph quad to the band it is drawn in (its row, or its cells for
/// grid graphics), adjusting its atlas coordinates so the visible texels stay
/// in place.
pub(super) fn clip_glyph_to_row(glyph: Rect, uv: Vec4, cell: Rect) -> Option<(Rect, Vec4)> {
    let clipped = glyph.intersect(cell);
    if clipped.is_empty() {
        return None;
    }
    let u_span = uv.z - uv.x;
    let v_span = uv.w - uv.y;
    let clipped_uv = Vec4::new(
        ((clipped.min.x - glyph.min.x) / glyph.width()).mul_add(u_span, uv.x),
        ((clipped.min.y - glyph.min.y) / glyph.height()).mul_add(v_span, uv.y),
        ((clipped.max.x - glyph.min.x) / glyph.width()).mul_add(u_span, uv.x),
        ((clipped.max.y - glyph.min.y) / glyph.height()).mul_add(v_span, uv.y),
    );
    Some((clipped, clipped_uv))
}

/// Rounds a rectangle's edges to whole pixels, as the GPU rasterizes them.
#[cfg(test)]
pub(super) fn snap_geometry(geometry: Rect) -> IRect {
    let left = super::metrics::snap(geometry.min.x);
    let top = super::metrics::snap(geometry.min.y);
    let right = super::metrics::snap(geometry.max.x).max(left);
    let bottom = super::metrics::snap(geometry.max.y).max(top);
    IRect::new(left as i32, top as i32, right as i32, bottom as i32)
}

/// A whole-pixel rectangle of a `target`-sized texture in clip space, as
/// `[left, top, right, bottom]`.
#[cfg(test)]
pub(super) fn clip_rect(geometry: IRect, target: Vec2) -> Vec4 {
    let rect = geometry.as_rect();
    let left = rect.min.x / target.x * 2.0 - 1.0;
    let right = rect.max.x / target.x * 2.0 - 1.0;
    let top = 1.0 - rect.min.y / target.y * 2.0;
    let bottom = 1.0 - rect.max.y / target.y * 2.0;
    Vec4::new(left, top, right, bottom)
}

/// A scene's quads in paint order and the draw batches over them. Each
/// quad is written once; it joins the previous batch when that uses the
/// same texture and blending.
pub(super) struct SceneQuads {
    pub(super) instances: Vec<QuadInstance>,
    pub(super) batches: Vec<DrawBatch>,
}

impl SceneQuads {
    pub(super) fn with_capacity(quads: usize) -> Self {
        Self {
            instances: Vec::with_capacity(quads),
            batches: Vec::new(),
        }
    }

    #[inline]
    pub(super) fn push(&mut self, texture: AssetId<Image>, blend: Blend, quad: QuadInstance) {
        let index = self.instances.len() as u32;
        self.instances.push(quad);
        match self.batches.last_mut() {
            Some(batch)
                if batch.texture == texture
                    && batch.blend == blend
                    && batch.start + batch.count == index =>
            {
                batch.count += 1;
            }
            _ => self.batches.push(DrawBatch {
                texture,
                start: index,
                count: 1,
                blend,
            }),
        }
    }

    pub(super) fn extend(
        &mut self,
        texture: AssetId<Image>,
        blend: Blend,
        quads: impl IntoIterator<Item = QuadInstance>,
    ) {
        let start = self.instances.len() as u32;
        self.instances.extend(quads);
        let count = self.instances.len() as u32 - start;
        if count == 0 {
            return;
        }
        match self.batches.last_mut() {
            Some(batch)
                if batch.texture == texture
                    && batch.blend == blend
                    && batch.start + batch.count == start =>
            {
                batch.count += count;
            }
            _ => self.batches.push(DrawBatch {
                texture,
                start,
                count,
                blend,
            }),
        }
    }
}

#[cfg(test)]
#[test]
fn empty_eighth_blocks_keep_background_and_decorations_without_shaping() {
    use super::{TextResources, metrics::initial};
    use crate::render::TerminalSizing;
    use crate::scene::{TerminalColor, TerminalStyle};
    use bevy::ecs::system::SystemState;

    let mut app = App::new();
    app.add_plugins((bevy::asset::AssetPlugin::default(), bevy::text::TextPlugin))
        .init_asset::<Image>();
    let mut system = SystemState::<TextResources>::new(app.world_mut());
    let mut text = system.get_mut(app.world_mut()).unwrap();
    let mut cx = text.context();
    for (symbol, extent, glyph_quads) in [
        ("▁", Vec2::new(12.0, 3.0), 0),
        ("▏", Vec2::new(3.0, 12.0), 0),
        ("█", Vec2::new(12.0, 24.0), 1),
    ] {
        let config = TerminalRenderConfig {
            sizing: TerminalSizing::Fixed {
                cell_size: extent,
                font_size: 10.0,
            },
            ..default()
        };
        let (raster, _) = initial(&config, 38.4);
        assert_eq!(raster.cell_size, extent);
        let mut grid = TerminalGrid::new((1, 1));
        let mut cell = TerminalCell::new(symbol);
        cell.style = TerminalStyle::new().bg(TerminalColor::Rgb(20, 40, 80));
        cell.style.flags = StyleFlags::UNDERLINED | StyleFlags::CROSSED_OUT;
        grid.set_cell((0, 0), &cell);
        let mut scratch = SceneScratch::default();
        let mut stats = TerminalStats::default();
        let scene = build_scene(
            SceneInput {
                grid: &grid,
                config: &config,
                palette: &Palette::new(&config.theme),
                raster,
                repaint: Repaint::Full,
                destination: AssetId::default(),
                blink: BlinkPhases {
                    cursor_hidden: true,
                    ..default()
                },
            },
            &mut cx,
            &mut ShapeCaches::default(),
            &mut UnifiedGlyphAtlas::default(),
            &mut scratch,
            &mut RowStates::default(),
            &mut stats,
        );
        assert_eq!(stats.shape_misses, 0, "{symbol}");
        assert_eq!(scratch.background_rects.len(), 1, "{symbol}");
        assert_eq!(scratch.decorations.len(), 2, "{symbol}");
        assert_eq!(stats.glyph_quads, glyph_quads, "{symbol}");
        assert_eq!(scene.instances.len(), 3 + glyph_quads as usize, "{symbol}");
        if glyph_quads == 1 {
            assert!(scene.instances[1].is_solid());
            assert_eq!(scene.instances[1].rect(), [-1.0, 1.0, 1.0, -1.0]);
        }
    }
}

#[cfg(test)]
#[test]
fn fast_path_matches_general_path_and_merges_decorations() {
    use super::{TextResources, metrics::initial};
    use crate::render::TerminalSizing;
    use crate::scene::{TerminalColor, TerminalStyle};
    use bevy::ecs::system::SystemState;

    let mut app = App::new();
    app.add_plugins((bevy::asset::AssetPlugin::default(), bevy::text::TextPlugin))
        .init_asset::<Image>();
    let mut system = SystemState::<TextResources>::new(app.world_mut());
    let mut text = system.get_mut(app.world_mut()).unwrap();
    let mut cx = text.context();
    let config = TerminalRenderConfig {
        sizing: TerminalSizing::Fixed {
            cell_size: Vec2::new(10.0, 20.0),
            font_size: 16.0,
        },
        ..default()
    };
    let (raster, _) = initial(&config, 16.0);
    let mut grid = TerminalGrid::new((8, 3));
    let underlined_red = TerminalStyle::new()
        .fg(TerminalColor::RED)
        .bg(TerminalColor::BLUE)
        .with(StyleFlags::UNDERLINED | StyleFlags::CROSSED_OUT);
    let underlined_green = TerminalStyle::new()
        .fg(TerminalColor::GREEN)
        .with(StyleFlags::UNDERLINED);
    for (x, ch) in "ABCD".chars().enumerate() {
        grid.set_cell(
            (x as u16, 0),
            &TerminalCell::from(ch).with_style(underlined_red),
        );
    }
    for (x, ch) in "EFGH".chars().enumerate() {
        grid.set_cell(
            (x as u16 + 4, 0),
            &TerminalCell::from(ch).with_style(underlined_green),
        );
    }
    grid.set_cell((0, 1), &TerminalCell::new("█").with_style(underlined_red));
    grid.set_cell((1, 1), &TerminalCell::new("▓").with_style(underlined_green));

    let palette = Palette::new(&config.theme);
    let input = SceneInput {
        grid: &grid,
        config: &config,
        palette: &palette,
        raster,
        repaint: Repaint::Full,
        destination: AssetId::default(),
        blink: BlinkPhases {
            cursor_hidden: true,
            ..default()
        },
    };
    let mut shapes = ShapeCaches::default();
    let mut atlas = UnifiedGlyphAtlas::default();

    let mut fast_scratch = SceneScratch::default();
    let mut fast_stats = TerminalStats::default();
    let fast_scene = build_scene(
        input,
        &mut cx,
        &mut shapes,
        &mut atlas,
        &mut fast_scratch,
        &mut RowStates::default(),
        &mut fast_stats,
    );
    // Row 0: two merged underline runs (ABCD, EFGH) + one merged strike run (ABCD);
    // row 1: two 1-cell underline runs + one 1-cell strike run = 6 decorations total.
    assert_eq!(fast_scratch.decorations.len(), 6);

    // Enabling `probe` exercises the non-fast-path emission on the same scene.
    let mut general_scratch = SceneScratch {
        probe: Some(super::probe::ProbeRecord::default()),
        ..default()
    };
    let mut general_stats = TerminalStats::default();
    let general_scene = build_scene(
        input,
        &mut cx,
        &mut shapes,
        &mut atlas,
        &mut general_scratch,
        &mut RowStates::default(),
        &mut general_stats,
    );

    assert_eq!(fast_scene.instances, general_scene.instances);
    assert_eq!(fast_scene.batches, general_scene.batches);
    assert_eq!(fast_stats.solid_quads, general_stats.solid_quads);
    assert_eq!(fast_stats.glyph_quads, general_stats.glyph_quads);
}
