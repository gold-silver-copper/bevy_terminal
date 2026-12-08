//! CPU scene construction, glyph fitting, and quad geometry.
use super::super::{CursorStyle, pixel_rect};
use super::quad::{ClipScale, Ink};
use super::shaping::{
    CachedGlyph, Run, RunLayout, ShapeCaches, ShapeContext, UnifiedGlyphAtlas, cached_shape,
    is_powerline, is_symbol,
};
use super::sprite::{self, sprite_codepoint};
use super::{
    BatchScene, Blend, BlinkPhases, DrawBatch, Palette, QuadInstance, RasterMetrics, ResolvedStyle,
    TerminalRenderConfig, TerminalStats, TextContext, terminal_pixel_size, visible_cursor,
};
use crate::grid::TerminalGrid;
use crate::scene::{StyleFlags, TerminalCell, TerminalStyle};
use bevy::prelude::*;
use std::borrow::Cow;

#[derive(Default)]
pub(super) struct SceneScratch {
    /// Background rectangles in pixel space, so adjoining rows can merge
    /// before conversion to clip-space quads.
    pub(super) background_rects: Vec<(Rect, LinearRgba)>,
    /// Indices into `background_rects` emitted for the previous row.
    pub(super) prev_runs: Vec<usize>,
    /// Indices into `background_rects` emitted for the current row.
    pub(super) current_runs: Vec<usize>,
    /// Glyphs of the laid-out rows before clipping to the repainted bands.
    pub(super) placed: Vec<PlacedGlyph>,
    pub(super) decorations: Vec<QuadInstance>,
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
    /// Whether the row's backgrounds, glyphs and decorations are laid out.
    painted: bool,
    /// The row's background runs, once painted.
    backgrounds: Vec<BackgroundRun>,
}

impl SceneScratch {
    pub(super) fn clear(&mut self) {
        self.background_rects.clear();
        self.prev_runs.clear();
        self.current_runs.clear();
        self.placed.clear();
        self.decorations.clear();
        self.styles.clear();
        for row in &mut self.painting {
            row.repaint = false;
            row.painted = false;
            row.backgrounds.clear();
        }
    }
}

/// Has the scene repaint `rows`.
fn mark_repaint(painting: &mut [RowPaint], rows: std::ops::Range<usize>) {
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
    pub(super) fn rows(self, row: u16, height: u16) -> std::ops::Range<usize> {
        usize::from(row.saturating_sub(self.up))
            ..usize::from(row.saturating_add(self.down).saturating_add(1).min(height))
    }

    /// The reach of ink spanning `top..bottom` pixels from a row of `cell_height`.
    fn of(top: f32, bottom: f32, cell_height: f32) -> Self {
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

    fn union(self, other: Self) -> Self {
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

/// A glyph bitmap placed in texture pixels, before clipping.
#[derive(Clone, Copy, Debug)]
pub(super) struct PlacedGlyph {
    pub(super) row: u16,
    pub(super) texture: AssetId<Image>,
    pub(super) geometry: Rect,
    pub(super) uv: Vec4,
    pub(super) color: LinearRgba,
    pub(super) ink: PlacedInk,
}

/// What a placed glyph draws.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PlacedInk {
    /// A solid rectangle (an opaque block element) rather than atlas texels.
    Solid,
    /// Atlas coverage in the glyph's colour.
    Coverage,
    /// Atlas colour texels (emoji).
    Color,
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
/// - the repainted bands are cleared and get their backgrounds first, then the
///   glyphs of every row whose ink reaches a repainted band are drawn, clipped
///   to those bands, in the row-major order of a full scene, then
///   decorations and the cursor.
///
/// Rows without overflowing ink add no work: their reach is zero, so the
/// repainted set is the changed set and no neighbour is laid out.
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
    scratch.clear();
    // The probe records full scenes only.
    #[cfg(test)]
    let mut probe = scratch.probe.take().map(|mut probe| {
        if full {
            probe.clear();
        }
        probe
    });
    #[cfg(test)]
    let probe_glyphs = probe
        .as_mut()
        .filter(|_| full)
        .map(|probe| &mut probe.glyphs);
    if full || rows.rows.len() != usize::from(height) {
        // Nothing drawn before a full scene survives it.
        rows.reset(height);
    }
    let SceneScratch {
        background_rects,
        prev_runs,
        current_runs,
        placed,
        decorations,
        styles,
        painting,
        ..
    } = scratch;
    painting.resize_with(usize::from(height), RowPaint::default);
    let mut painter = RowPainter {
        grid,
        palette,
        raster,
        size,
        clip_scale,
        full,
        blink,
        shape: ShapeContext {
            layout: RunLayout {
                config,
                raster,
                viewport: size,
            },
            cx: &mut *cx,
            shapes: &mut *shapes,
            atlas: &mut *glyph_atlas,
            stats: &mut *stats,
        },
        styles: &mut *styles,
        styles_row: None,
        styles_blinks: false,
        prev_runs,
        current_runs,
        #[cfg(test)]
        probe: probe_glyphs,
    };

    // A full scene changes every row.
    let (changed, every_row) = match repaint {
        Repaint::Full => (&[][..], 0..height),
        Repaint::Rows(changed) => (changed, 0..0),
    };
    let changed = changed.iter().copied().chain(every_row);
    // Changed rows and every row their previous ink reached.
    for row in changed.clone() {
        mark_repaint(painting, rows.reach(row).rows(row, height));
    }
    let cell_height = raster.cell_size.y;
    for row in changed {
        let Some(paint) = painting.get_mut(usize::from(row)) else {
            continue;
        };
        paint.painted = true;
        painter.backgrounds(row, background_rects, &mut paint.backgrounds);
        let first = placed.len();
        painter.cells(row, placed, Some(decorations));
        let row_top = f32::from(row) * cell_height;
        let row_reach = placed
            .iter()
            .skip(first)
            .fold(RowReach::default(), |reach, glyph| {
                reach.union(RowReach::of(
                    glyph.geometry.min.y - row_top,
                    glyph.geometry.max.y - row_top,
                    cell_height,
                ))
            });
        rows.set(row, row_reach, painter.styles_blinks);
        mark_repaint(painting, row_reach.rows(row, height));
    }
    // Unchanged rows repainted because changed ink reaches or reached them.
    let mut reordered = false;
    for (row, paint) in (0..height).zip(painting.iter_mut()) {
        if paint.repaint && !paint.painted {
            painter.backgrounds(row, background_rects, &mut paint.backgrounds);
            painter.cells(row, placed, Some(decorations));
            paint.painted = true;
            reordered = true;
        }
    }
    // Unchanged rows whose ink reaches into a repainted band.
    for (row, paint) in (0..height).zip(painting.iter()) {
        let row_reach = rows.reach(row);
        if !paint.painted
            && row_reach != RowReach::default()
            && painting
                .get(row_reach.rows(row, height))
                .is_some_and(|band| band.iter().any(|reached| reached.repaint))
        {
            painter.cells(row, placed, None);
            reordered = true;
        }
    }
    let painted_rows = painting.iter().filter(|paint| paint.painted).count();
    if reordered {
        // A full scene draws glyphs in row-major order; the sort is stable.
        placed.sort_by_key(|glyph| glyph.row);
    }
    // Quads are written once, in paint order: backgrounds (whose runs are
    // all known by now), glyphs, decorations, the cursor.
    let primary_atlas = glyph_atlas.id;
    let mut quads =
        SceneQuads::with_capacity(background_rects.len() + placed.len() + decorations.len() + 1);
    quads.extend(
        primary_atlas,
        Blend::Replace,
        background_rects
            .iter()
            .map(|&(geometry, color)| QuadInstance::solid_scaled(geometry, color, clip_scale)),
    );
    let background_quads = quads.instances.len();

    // Each repainted row's part of a glyph is drawn over that row's cell
    // backgrounds; coverage glyphs are split where the background changes
    // so every piece is blended against the background under it.
    for glyph in placed.iter() {
        #[cfg(test)]
        let first_quad = quads.instances.len();
        let first = (glyph.geometry.min.y / cell_height).floor().max(0.0) as u16;
        let last = ((glyph.geometry.max.y / cell_height).ceil() as u16).min(height);
        // Most glyphs lie inside their row and the texture: no clip needed.
        let inside = last.checked_sub(first) == Some(1)
            && glyph.geometry.min.x >= 0.0
            && glyph.geometry.max.x <= size.x;
        let rows = painting.get(first.into()..last.into()).unwrap_or_default();
        for (row, paint) in (first..last).zip(rows) {
            if !paint.repaint {
                continue;
            }
            let band = pixel_rect(0.0, f32::from(row) * cell_height, size.x, cell_height);
            let clipped = if inside {
                Some((glyph.geometry, glyph.uv))
            } else {
                clip_glyph_to_row(glyph.geometry, glyph.uv, band)
            };
            let Some((piece, uv)) = clipped else {
                continue;
            };
            let mut push = |quad| quads.push(glyph.texture, Blend::Alpha, quad);
            match glyph.ink {
                PlacedInk::Solid => {
                    push(QuadInstance::solid_scaled(piece, glyph.color, clip_scale))
                }
                PlacedInk::Color => push(QuadInstance::glyph_scaled(
                    piece,
                    uv,
                    glyph.color,
                    Ink::Color,
                    clip_scale,
                )),
                PlacedInk::Coverage => {
                    // Runs are sorted and disjoint: coverage starts at the
                    // first one the piece reaches and stops past its right
                    // edge. A piece inside one run is drawn as it is.
                    let runs = &paint.backgrounds;
                    let first = runs.partition_point(|run| run.right <= piece.min.x);
                    for run in runs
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
                            push(QuadInstance::glyph_scaled(
                                part,
                                uv,
                                glyph.color,
                                ink,
                                clip_scale,
                            ));
                        }
                    }
                }
            }
        }
        #[cfg(test)]
        if let Some(probe) = probe.as_mut().filter(|_| full) {
            probe.emitted.push(first_quad..quads.instances.len());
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

/// Lays out the rows of one scene.
struct RowPainter<'a, 'w> {
    grid: &'a TerminalGrid,
    palette: &'a Palette,
    raster: RasterMetrics,
    size: Vec2,
    clip_scale: ClipScale,
    full: bool,
    blink: BlinkPhases,
    /// Shapes the runs, with the configuration for them.
    shape: ShapeContext<'a, 'w>,
    styles: &'a mut Vec<ResolvedStyle>,
    /// The row `styles` currently holds.
    styles_row: Option<u16>,
    /// Whether the row `styles` currently holds contains blinking text.
    styles_blinks: bool,
    /// The previous row's background runs, which a full scene's runs merge
    /// with, and the current row's.
    prev_runs: &'a mut Vec<usize>,
    current_runs: &'a mut Vec<usize>,
    #[cfg(test)]
    probe: Option<&'a mut Vec<super::probe::ProbeGlyph>>,
}

impl RowPainter<'_, '_> {
    fn resolve_styles(&mut self, row: u16) {
        if self.styles_row == Some(row) {
            return;
        }
        self.styles_row = Some(row);
        self.styles.clear();
        let mut blinks = false;
        let mut prev: Option<(TerminalStyle, ResolvedStyle)> = None;
        for cell in self.grid.row(row) {
            let resolved = match prev {
                Some((style, resolved)) if style == cell.style => resolved,
                _ => {
                    let resolved = ResolvedStyle::new(cell, self.palette);
                    prev = Some((cell.style, resolved));
                    resolved
                }
            };
            blinks |= resolved.any(StyleFlags::SLOW_BLINK | StyleFlags::RAPID_BLINK);
            self.styles.push(resolved);
        }
        self.styles_blinks = blinks;
    }

    /// Records the band clear (partial scenes) and background runs of `row`,
    /// merging runs with identical runs of the previous row in full scenes.
    fn backgrounds(
        &mut self,
        row: u16,
        rects: &mut Vec<(Rect, LinearRgba)>,
        luminances: &mut Vec<BackgroundRun>,
    ) {
        let raster = self.raster;
        let theme_background = self.palette.background.linear;
        if !self.full {
            // Partial repaints interleave a per-row clear with that row's runs,
            // so later rows' clears would overwrite runs merged upward; merge
            // vertically only in full rebuilds (which have no per-row clears).
            rects.push((
                pixel_rect(
                    0.0,
                    f32::from(row) * raster.cell_size.y,
                    self.size.x,
                    raster.cell_size.y,
                ),
                theme_background,
            ));
        }
        self.resolve_styles(row);
        self.current_runs.clear();
        let mut prev_runs = &self.prev_runs[..];
        let mut start = 0;
        for run in self.styles.chunk_by(|a, b| a.background == b.background) {
            let Some(first_style) = run.first() else {
                continue;
            };
            let color = first_style.background;
            let end = start + run.len();
            // Adjacent runs of equal luminance correct identically: merge them.
            let left = start as f32 * raster.cell_size.x;
            let right = end as f32 * raster.cell_size.x;
            let run_luminance = first_style.background_luminance;
            match luminances.last_mut() {
                Some(last) if last.luminance == run_luminance && last.right == left => {
                    last.right = right;
                }
                _ => luminances.push(BackgroundRun {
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
                    f32::from(row) * raster.cell_size.y,
                    run.len() as f32 * raster.cell_size.x,
                    raster.cell_size.y,
                );
                if self.full {
                    merge_background_rect(
                        rects,
                        &mut prev_runs,
                        self.current_runs,
                        geometry,
                        color,
                    );
                } else {
                    rects.push((geometry, color));
                }
            }
            start = end;
        }
        std::mem::swap(self.prev_runs, self.current_runs);
    }

    /// Places `row`'s glyphs into `placed`; with `decorations`, also records
    /// its block elements, underlines and strike-throughs.
    fn cells(
        &mut self,
        row: u16,
        placed: &mut Vec<PlacedGlyph>,
        mut decorations: Option<&mut Vec<QuadInstance>>,
    ) {
        self.resolve_styles(row);
        let raster = self.raster;
        let size = self.size;
        let cells = self.grid.row(row);
        let mut column = 0;
        while let (Some(cell), Some(style)) = (cells.get(column), self.styles.get(column)) {
            if cell.is_continuation() {
                column += 1;
                continue;
            }
            // The grid clips every wide anchor's span to its row.
            let width = usize::from(cell.occupancy().columns());
            let symbol = cell.symbol();
            if style.any(StyleFlags::HIDDEN) || self.blink.hides(style) {
                column += width;
                continue;
            }
            let cell_x = column as f32 * raster.cell_size.x;
            let cell_y = f32::from(row) * raster.cell_size.y;
            let ascii_byte = match *symbol.as_bytes() {
                [byte] if byte < 0x80 => Some(byte),
                _ => None,
            };
            let sprite = if ascii_byte.is_some() {
                None
            } else {
                sprite_codepoint(symbol)
            };
            // A wide cell is drawn as one cell spanning its columns.
            let solid_block = sprite.and_then(|codepoint| {
                sprite::solid_block(
                    codepoint,
                    sprite::Metrics {
                        cell_width: raster.cell_size.x as u32 * width as u32,
                        cell_height: raster.cell_size.y as u32,
                        box_thickness: raster.box_thickness,
                    },
                )
            });
            if let Some([x0, y0, x1, y1]) = solid_block {
                // Opaque single-rectangle block elements are Ghostty's sprite
                // rectangles, drawn as solid quads in the glyphs' paint order
                // (combined quadrants overlap at odd sizes, so they are drawn
                // from the atlas instead).
                if x0 < x1 && y0 < y1 {
                    placed.push(PlacedGlyph {
                        row,
                        texture: self.shape.atlas.id,
                        geometry: pixel_rect(
                            cell_x + x0 as f32,
                            cell_y + y0 as f32,
                            (x1 - x0) as f32,
                            (y1 - y0) as f32,
                        ),
                        uv: Vec4::ZERO,
                        color: style.foreground,
                        ink: PlacedInk::Solid,
                    });
                }
            } else if symbol != " " && !symbol.is_empty() {
                // Sprites span their cells, like Ghostty's `gridWidth`; other
                // runs may use Ghostty's `constraintWidth`.
                let is_sprite = sprite.is_some();
                let columns = if ascii_byte.is_some() || is_sprite {
                    width
                } else {
                    visual_columns(cells, column, width)
                };
                let face = style.face();
                let shaped: Cow<'_, [CachedGlyph]> = if let Some(byte) = ascii_byte
                    && columns == 1
                    && let Some(glyphs) = self.shape.shapes.lookup_ascii(face, byte)
                {
                    Cow::Borrowed(glyphs)
                } else {
                    cached_shape(
                        &mut self.shape,
                        Run {
                            text: symbol,
                            face,
                            columns: columns as u16,
                        },
                    )
                };
                // Sprites are drawn in cell pixels; text shares the centered
                // baseline and keeps its bearings, pushed in only at the
                // texture's edges.
                let foreground = style.foreground;
                let shift = if is_sprite {
                    Vec2::ZERO
                } else {
                    Vec2::new(edge_shift(&shaped, cell_x, size.x), raster.glyph_offset)
                };
                for glyph in shaped.iter() {
                    let geometry = pixel_rect(
                        cell_x + glyph.offset.x + shift.x,
                        cell_y + glyph.offset.y + shift.y,
                        glyph.size.x,
                        glyph.size.y,
                    );
                    #[cfg(test)]
                    if self.full
                        && let Some(probe) = self.probe.as_deref_mut()
                    {
                        probe.push(super::probe::ProbeGlyph {
                            symbol: symbol.to_owned(),
                            row,
                            column: column as u16,
                            columns: columns as u16,
                            sprite: is_sprite,
                            color: !glyph.alpha_mask,
                            texture: glyph.texture,
                            uv: glyph.uv,
                            geometry,
                            placed: placed.len(),
                            shift: shift.x,
                        });
                    }
                    placed.push(PlacedGlyph {
                        row,
                        texture: glyph.texture,
                        geometry,
                        uv: glyph.uv,
                        color: foreground,
                        ink: if glyph.alpha_mask {
                            PlacedInk::Coverage
                        } else {
                            PlacedInk::Color
                        },
                    });
                }
            }
            if let Some(decorations) = decorations.as_deref_mut() {
                // A line `offset` below the row's top, kept inside the row:
                // rows are the unit of repaint, and only glyph ink is tracked
                // beyond them.
                let thickness = raster.scale.round().max(1.0).min(raster.cell_size.y);
                let line = |offset: f32| {
                    pixel_rect(
                        cell_x,
                        cell_y + offset.min(raster.cell_size.y - thickness),
                        width as f32 * raster.cell_size.x,
                        thickness,
                    )
                };
                if style.any(StyleFlags::UNDERLINED) {
                    let underline = line((raster.cell_size.y - 2.0 * thickness).max(0.0));
                    decorations.push(QuadInstance::solid_scaled(
                        underline,
                        style.underline,
                        self.clip_scale,
                    ));
                }
                if style.any(StyleFlags::CROSSED_OUT) {
                    let strike = line(raster.cell_size.y * 0.55);
                    decorations.push(QuadInstance::solid_scaled(
                        strike,
                        style.foreground,
                        self.clip_scale,
                    ));
                }
            }
            column += width;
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

/// Whole-pixel shift keeping a run drawn at `x` inside a texture `width`
/// pixels wide. Ordinary text keeps its bearings, like Ghostty, and overflows
/// into neighbouring cells; only ink that would cross the texture's outer
/// edge, where Ghostty has window padding, is pushed back in. A run wider
/// than the texture keeps its place.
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
            assert_eq!(scratch.placed.len(), 1);
            assert_eq!(scratch.placed[0].ink, PlacedInk::Solid);
            assert_eq!(
                scratch.placed[0].geometry,
                pixel_rect(0.0, 0.0, extent.x, extent.y)
            );
        }
    }
}
