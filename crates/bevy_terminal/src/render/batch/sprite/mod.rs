//! Procedurally drawn grid graphics, ported from Ghostty's sprite font
//! (`src/font/sprite/`) at `b40acce58dcf77df52231c3798ea58e924647c89`:
//! box drawing, block elements and shades, Braille, four geometric
//! triangles, the Powerline and branch-drawing subsets, and Symbols for
//! Legacy Computing (with its supplement).
//!
//! Ghostty is MIT licensed: Copyright (c) 2024 Mitchell Hashimoto, Ghostty
//! contributors.
//!
//! Glyphs are drawn at the exact cell size from the grid metrics, so they
//! tile without seams whatever the font's own outlines look like. Shades
//! depart from Ghostty: they are dithered rather than translucent (see
//! [`canvas::Shade`]).

mod box_drawing;
mod canvas;
mod legacy;
mod shapes;

use bevy::math::DVec2;
pub(crate) use canvas::Sprite;
use canvas::{Canvas, Shade};
pub(crate) use shapes::solid_block;

/// Coefficient approximating a quarter circle with a cubic curve.
const ARC_KAPPA: f64 = (std::f64::consts::SQRT_2 - 1.0) * 4.0 / 3.0;

/// The grid metrics sprites are drawn with, in physical pixels.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Metrics {
    pub(crate) cell_width: u32,
    pub(crate) cell_height: u32,
    /// Ghostty's `box_thickness`: the font's underline thickness, rounded up.
    pub(crate) box_thickness: u32,
}

impl Metrics {
    fn size(self) -> (f64, f64) {
        (f64::from(self.cell_width), f64::from(self.cell_height))
    }

    /// The snapped light-line center and the largest radius inside the cell.
    fn line_circle(self) -> (DVec2, f64) {
        let (w, h) = self.size();
        let t = self.box_thickness;
        // Oversized light bands start at zero; intersect them with the cell.
        let center =
            |side: u32| f64::from(side.saturating_sub(t) / 2) + f64::from(t.min(side)) / 2.0;
        let (cx, cy) = (center(self.cell_width), center(self.cell_height));
        (
            DVec2::new(cx, cy),
            cx.min(cy).min(w - cx).min(h - cy).max(0.0),
        )
    }
}

/// A fraction of the cell, with Ghostty's rounding: a minimum edge rounds the
/// complementary distance from the far edge, so adjoining fills meet exactly.
#[derive(Clone, Copy, Debug)]
struct Fraction(f64);

impl Fraction {
    const ZERO: Self = Self(0.0);
    const THIRD: Self = Self(1.0 / 3.0);
    const HALF: Self = Self(0.5);
    const TWO_THIRDS: Self = Self(2.0 / 3.0);
    const ONE: Self = Self(1.0);

    fn eighths(n: u32) -> Self {
        Self(f64::from(n) / 8.0)
    }

    fn quarters(n: u32) -> Self {
        Self(f64::from(n) / 4.0)
    }

    fn min(self, size: u32) -> i32 {
        let size = f64::from(size);
        (size - ((1.0 - self.0) * size).round()) as i32
    }

    fn max(self, size: u32) -> i32 {
        (self.0 * f64::from(size)).round() as i32
    }

    fn float(self, size: u32) -> f64 {
        self.0 * f64::from(size)
    }
}

/// Fills the part of the cell between two horizontal and two vertical fractions.
fn fill(
    metrics: Metrics,
    canvas: &mut Canvas,
    x0: Fraction,
    x1: Fraction,
    y0: Fraction,
    y1: Fraction,
) {
    canvas.box_(
        x0.min(metrics.cell_width),
        y0.min(metrics.cell_height),
        x1.max(metrics.cell_width),
        y1.max(metrics.cell_height),
        Shade::On,
    );
}

/// The rectangle `[x0, y0, x1, y1]` of cell `index` (row-major) of a grid
/// two cells wide and `rows` tall over the cell.
fn grid_cell(metrics: Metrics, index: u32, rows: u32) -> [i32; 4] {
    let (column, row) = (index % 2, index / 2);
    let x = |n: u32| Fraction(f64::from(n) / 2.0);
    let y = |n: u32| Fraction(f64::from(n) / f64::from(rows));
    let (width, height) = (metrics.cell_width, metrics.cell_height);
    [
        x(column).min(width),
        y(row).min(height),
        x(column + 1).max(width),
        y(row + 1).max(height),
    ]
}

/// Fills the cells of a two-column, `rows`-row grid whose bits (row-major)
/// are set in `bits`: quadrants, sextants and octants.
fn fill_grid(metrics: Metrics, canvas: &mut Canvas, bits: u32, rows: u32) {
    for index in (0..2 * rows).filter(|index| bits & (1 << index) != 0) {
        let [x0, y0, x1, y1] = grid_cell(metrics, index, rows);
        canvas.box_(x0, y0, x1, y1, Shade::On);
    }
}

/// Where a figure sits in the cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Horizontal {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Vertical {
    Top,
    Middle,
    Bottom,
}

/// Corners of a cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Edges of a cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Edge {
    Top,
    Left,
    Bottom,
    Right,
}

/// Whether Ghostty draws `codepoint` as a sprite.
pub(crate) fn is_sprite(codepoint: u32) -> bool {
    matches!(
        codepoint,
        0x2500..=0x259f
            | 0x25e2..=0x25e5
            | 0x25f8..=0x25fa
            | 0x25ff
            | 0x2800..=0x28ff
            | 0xe0b0..=0xe0bf
            | 0xe0d2
            | 0xe0d4
            | 0xf5d0..=0xf60d
            // U+1FB93 is unallocated.
            | 0x1fb00..=0x1fb92
            | 0x1fb94..=0x1fbaf
            | 0x1fbbd..=0x1fbbf
            | 0x1fbce..=0x1fbef
            | 0x1cc1b..=0x1cc1e
            | 0x1cc21..=0x1cc3f
            | 0x1cd00..=0x1cde5
            | 0x1ce00
            | 0x1ce01
            | 0x1ce0b
            | 0x1ce0c
            | 0x1ce16..=0x1ce19
            | 0x1ce51..=0x1ceaf
    )
}

/// The single codepoint of `text` when Ghostty draws it as a sprite.
pub(crate) fn sprite_codepoint(text: &str) -> Option<u32> {
    let mut chars = text.chars();
    let codepoint = u32::from(chars.next()?);
    (chars.next().is_none() && is_sprite(codepoint)).then_some(codepoint)
}

/// Draws `codepoint` in the metrics' cell (a cell, or a wide cell's span);
/// `None` when it is not a sprite, draws nothing, or the cell or its line
/// thickness is zero.
pub(crate) fn draw(codepoint: u32, metrics: Metrics) -> Option<Sprite> {
    let empty = metrics.cell_width == 0 || metrics.cell_height == 0 || metrics.box_thickness == 0;
    if !is_sprite(codepoint) || empty {
        return None;
    }
    let mut canvas = Canvas::new(metrics.cell_width, metrics.cell_height);
    match codepoint {
        0x2500..=0x257f => box_drawing::draw(codepoint, &mut canvas, metrics),
        0x2580..=0x259f => shapes::block_element(codepoint, &mut canvas, metrics),
        0x25e2..=0x25ff => shapes::geometric(codepoint, &mut canvas, metrics),
        0x2800..=0x28ff => shapes::braille(codepoint, &mut canvas, metrics),
        0xe0b0..=0xe0d4 => shapes::powerline(codepoint, &mut canvas, metrics),
        0xf5d0..=0xf60d => shapes::branch(codepoint, &mut canvas, metrics),
        _ => legacy::draw(codepoint, &mut canvas, metrics),
    }
    canvas.finish()
}

#[cfg(test)]
mod tests;
