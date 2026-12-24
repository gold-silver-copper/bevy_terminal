//! An 8-bit coverage canvas with rectangles and anti-aliased paths, after
//! Ghostty's `font/sprite/canvas.zig` (which draws paths with z2d).
//!
//! Paths are flattened to polygons and filled with exact area coverage
//! (non-zero winding for non-overlapping contours); strokes are filled
//! outlines with butt caps and miter joins. The canvas keeps a quarter-cell
//! margin on each side so drawings may overshoot the cell, as in Ghostty.
//!
//! Unlike Ghostty, which fills shades with uniform translucency, shades are
//! dithered: opaque dots in the classic VGA `░▒▓` patterns, scaled to the
//! cell so they tile seamlessly across neighbouring cells.

use bevy::math::{DVec2, IVec2, UVec2};

/// Ink density of a fill: solid, or one of the three dithered shades.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Shade {
    /// A quarter of the dots, as the VGA `░` (`0x22`/`0x88` rows).
    Light,
    /// Half of the dots in a checkerboard, as the VGA `▒` (`0x55`/`0xaa`).
    Medium,
    /// Three quarters of the dots, as the VGA `▓` (`0xdd`/`0x77`).
    Dark,
    /// Every pixel.
    On,
}

/// Dot columns per cell of the shade patterns: the VGA glyph width, which
/// holds a whole number of every pattern's horizontal periods.
const DOT_COLUMNS: u32 = 8;

/// The columns and rows of about square dots a pattern divides a `cell`
/// into, at most `columns` (a power of two) across.
///
/// Both are even, so the dots of adjoining cells continue each other, and
/// neither exceeds the cell's pixels (from two up), so no dot is left out.
pub(super) fn dot_grid(columns: u32, cell: UVec2) -> UVec2 {
    let cell = cell.max(UVec2::ONE);
    let columns = columns.min(1 << cell.x.max(2).ilog2());
    let pairs = (columns / 2 * cell.y + cell.x / 2) / cell.x;
    UVec2::new(columns, 2 * pairs.clamp(1, (cell.y / 2).max(1)))
}

impl Shade {
    /// Whether the shade inks the pixel at `x`, `y` (cell coordinates) of a
    /// `cell`-sized cell.
    ///
    /// The dots divide the cell into the [`dot_grid`] of [`DOT_COLUMNS`], so
    /// every pattern period fits the cell a whole number of times (in a cell
    /// under four pixels wide, a two-column half of it keeps the density).
    fn inks(self, cell: UVec2, x: i32, y: i32) -> bool {
        if self == Shade::On {
            return true;
        }
        let dots = dot_grid(DOT_COLUMNS, cell);
        let dot = |position: i32, size: u32, count: u32| {
            (i64::from(position) * i64::from(count))
                .div_euclid(i64::from(size))
                .rem_euclid(i64::from(count)) as u32
        };
        let (column, row) = (dot(x, cell.x, dots.x), dot(y, cell.y, dots.y));
        let light = (column + 2 * (row % 2)) % 4 == 2;
        match self {
            Shade::Light => light,
            Shade::Medium => (column + row) % 2 == 1,
            Shade::Dark => !light,
            Shade::On => true,
        }
    }
}

/// A path of straight and cubic segments in cell pixels.
#[derive(Clone, Debug, Default)]
pub(crate) struct Path {
    contours: Vec<(Vec<DVec2>, bool)>,
}

impl Path {
    /// A straight contour; fill closes it implicitly, stroke honors `closed`.
    pub(super) fn polyline(points: impl IntoIterator<Item = DVec2>, closed: bool) -> Self {
        Self {
            contours: vec![(points.into_iter().collect(), closed)],
        }
    }

    pub(crate) fn move_to(&mut self, x: f64, y: f64) -> &mut Self {
        self.contours.push((vec![DVec2::new(x, y)], false));
        self
    }

    pub(crate) fn line_to(&mut self, x: f64, y: f64) -> &mut Self {
        match self.contours.last_mut() {
            Some((points, _)) => points.push(DVec2::new(x, y)),
            None => return self.move_to(x, y),
        }
        self
    }

    pub(crate) fn curve_to(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        x3: f64,
        y3: f64,
    ) -> &mut Self {
        let Some((points, _)) = self.contours.last_mut() else {
            return self.move_to(x3, y3);
        };
        let (p1, p2, p3) = (DVec2::new(x1, y1), DVec2::new(x2, y2), DVec2::new(x3, y3));
        let p0 = points.last().copied().unwrap_or(p3);
        let length = p0.distance(p1) + p1.distance(p2) + p2.distance(p3);
        let steps = (length * 2.0).ceil().clamp(4.0, 256.0) as usize;
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            let u = 1.0 - t;
            points.push(
                p0 * (u * u * u)
                    + p1 * (3.0 * u * u * t)
                    + p2 * (3.0 * u * t * t)
                    + p3 * (t * t * t),
            );
        }
        self
    }

    /// A full circle as a closed contour.
    fn circle(&mut self, center: DVec2, radius: f64) -> &mut Self {
        let steps = (radius * std::f64::consts::TAU).ceil().clamp(16.0, 512.0) as usize;
        let points = (0..steps)
            .map(|step| {
                let angle = step as f64 / steps as f64 * std::f64::consts::TAU;
                center + DVec2::new(angle.cos(), angle.sin()) * radius
            })
            .collect();
        self.contours.push((points, true));
        self
    }

    pub(crate) fn close(&mut self) -> &mut Self {
        if let Some(contour) = self.contours.last_mut() {
            contour.1 = true;
        }
        self
    }
}

/// An alpha-only drawing surface for one sprite.
pub(crate) struct Canvas {
    width: u32,
    height: u32,
    padding: UVec2,
    /// Whether the output leaves out everything outside the cell.
    clipped: bool,
    pixels: Vec<u8>,
}

/// A drawn sprite: its trimmed coverage and where its top-left pixel lies
/// relative to the cell's top-left corner.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Sprite {
    pub(crate) offset: IVec2,
    pub(crate) size: UVec2,
    pub(crate) alpha: Vec<u8>,
}

impl Sprite {
    /// White RGBA8 texels carrying the coverage in alpha.
    pub(crate) fn pixels(&self) -> Vec<u8> {
        (self.alpha.iter())
            .flat_map(|&a| [255, 255, 255, a])
            .collect()
    }
}

impl Canvas {
    /// A canvas for a `width` × `height` cell with a quarter-cell margin.
    pub(crate) fn new(width: u32, height: u32) -> Self {
        let padding = UVec2::new(width / 4, height / 4);
        let size = UVec2::new(width, height) + 2 * padding;
        Self {
            width,
            height,
            padding,
            clipped: false,
            pixels: vec![0; (size.x * size.y) as usize],
        }
    }

    fn stride(&self) -> u32 {
        self.width + 2 * self.padding.x
    }

    fn rows(&self) -> u32 {
        self.height + 2 * self.padding.y
    }

    fn cell(&self) -> UVec2 {
        UVec2::new(self.width, self.height)
    }

    /// The pixel at `x`, `y` in canvas coordinates; zero outside.
    fn at(&self, x: u32, y: u32) -> u8 {
        self.pixels
            .get((y * self.stride() + x) as usize)
            .copied()
            .unwrap_or(0)
    }

    /// Excludes everything outside the cell from the output.
    pub(crate) fn clip_to_cell(&mut self) {
        self.clipped = true;
    }

    /// Sets one pixel (cell coordinates) to `alpha`.
    pub(crate) fn pixel(&mut self, x: i32, y: i32, alpha: u8) {
        let x = u32::try_from(x + self.padding.x as i32);
        let y = u32::try_from(y + self.padding.y as i32);
        let stride = self.stride();
        if let (Ok(x), Ok(y)) = (x, y)
            && x < stride
            && let Some(pixel) = self.pixels.get_mut((y * stride + x) as usize)
        {
            *pixel = alpha;
        }
    }

    /// Sets the pixels that `shade` inks of the rectangle from the top-left
    /// corner `x0`, `y0` to the bottom-right corner `x1`, `y1` (exclusive),
    /// leaving the others as they are. Reversed corners fill nothing.
    pub(crate) fn box_(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, shade: Shade) {
        let cell = self.cell();
        // An empty canvas has no pixels, and no dot grid to shade them by.
        if cell.min_element() == 0 {
            return;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                if shade.inks(cell, x, y) {
                    self.pixel(x, y, 0xff);
                }
            }
        }
    }

    /// Coverage of `path` in canvas pixels, clamped to one.
    fn coverage(&self, path: &Path) -> Vec<f32> {
        let (stride, rows) = (self.stride() as usize, self.rows() as usize);
        // Signed area per pixel; a prefix sum along each row gives coverage.
        let mut accumulation = vec![0.0f32; stride * rows];
        let offset = self.padding.as_dvec2();
        for (points, _) in &path.contours {
            if points.len() < 2 {
                continue;
            }
            for (a, b) in points.iter().zip(points.iter().cycle().skip(1)) {
                accumulate(&mut accumulation, stride, rows, *a + offset, *b + offset);
            }
        }
        // A zero-width canvas has no rows, but `chunks_mut` needs a length.
        for row in accumulation.chunks_mut(stride.max(1)) {
            let mut sum = 0.0;
            for value in row {
                sum += *value;
                *value = sum.abs().min(1.0);
            }
        }
        accumulation
    }

    /// Composites coverage over the canvas where `shade` inks.
    fn composite(&mut self, coverage: &[f32], shade: Shade) {
        let stride = self.stride() as usize;
        let padding = self.padding.as_ivec2();
        let cell = self.cell();
        for (index, (pixel, coverage)) in self.pixels.iter_mut().zip(coverage).enumerate() {
            let x = (index % stride) as i32 - padding.x;
            let y = (index / stride) as i32 - padding.y;
            if !shade.inks(cell, x, y) {
                continue;
            }
            let destination = f32::from(*pixel) / 255.0;
            *pixel = ((coverage + destination * (1.0 - coverage)) * 255.0).round() as u8;
        }
    }

    /// Fills `path` (every contour closed) with non-zero winding.
    pub(crate) fn fill_path(&mut self, path: &Path, shade: Shade) {
        let coverage = self.coverage(path);
        self.composite(&coverage, shade);
    }

    /// Strokes `path` with butt caps and miter joins.
    pub(crate) fn stroke_path(&mut self, path: &Path, width: f64, shade: Shade) {
        let coverage = self.coverage(&stroke_outline(path, width));
        self.composite(&coverage, shade);
    }

    /// Strokes `path` inside its own outline: the band of the given width
    /// inside the filled (closed) path along its edges.
    pub(crate) fn inner_stroke_path(&mut self, path: &Path, width: f64, shade: Shade) {
        let band = self.coverage(&stroke_outline(path, 2.0 * width));
        let inside = self.coverage(path);
        let coverage: Vec<f32> = band.iter().zip(&inside).map(|(a, b)| a * b).collect();
        self.composite(&coverage, shade);
    }

    pub(crate) fn triangle(&mut self, points: [DVec2; 3], shade: Shade) {
        self.fill_path(&Path::polyline(points, true), shade);
    }

    /// A circle of `radius`: filled, or stroked inside its edge `stroke`
    /// pixels wide. A stroke as wide as the radius leaves no hole, so the
    /// circle is filled.
    pub(crate) fn circle(&mut self, center: DVec2, radius: f64, stroke: Option<f64>) {
        let mut path = Path::default();
        match stroke {
            Some(width) if width < radius => {
                path.circle(center, radius - width / 2.0);
                self.stroke_path(&path, width, Shade::On);
            }
            _ => {
                path.circle(center, radius);
                self.fill_path(&path, Shade::On);
            }
        }
    }

    /// Strokes a straight line with butt caps.
    pub(crate) fn line(&mut self, from: DVec2, to: DVec2, width: f64, shade: Shade) {
        self.stroke_path(&Path::polyline([from, to], false), width, shade);
    }

    pub(crate) fn invert(&mut self) {
        for pixel in &mut self.pixels {
            *pixel = 255 - *pixel;
        }
    }

    /// Mirrors the whole padded canvas; the cell's margins are equal, so the
    /// cell stays in place.
    pub(crate) fn flip_horizontal(&mut self) {
        let stride = self.stride().max(1) as usize;
        for row in self.pixels.chunks_mut(stride) {
            row.reverse();
        }
    }

    /// The drawing, trimmed to its non-transparent pixels inside the clip.
    pub(crate) fn finish(&self) -> Option<Sprite> {
        let margin = if self.clipped {
            self.padding
        } else {
            UVec2::ZERO
        };
        let xs = margin.x..self.stride() - margin.x;
        let ys = margin.y..self.rows() - margin.y;
        let inked = |x: u32, y: u32| self.at(x, y) != 0;
        let mut columns = xs.clone().filter(|&x| ys.clone().any(|y| inked(x, y)));
        let min_x = columns.next()?;
        let max_x = columns.next_back().unwrap_or(min_x);
        let mut rows = ys.clone().filter(|&y| xs.clone().any(|x| inked(x, y)));
        let min_y = rows.next()?;
        let max_y = rows.next_back().unwrap_or(min_y);
        let size = UVec2::new(max_x + 1 - min_x, max_y + 1 - min_y);
        let alpha = (min_y..=max_y)
            .flat_map(|y| (min_x..=max_x).map(move |x| self.at(x, y)))
            .collect();
        Some(Sprite {
            offset: IVec2::new(min_x as i32, min_y as i32) - self.padding.as_ivec2(),
            size,
            alpha,
        })
    }
}

/// Adds the signed area of the edge `a → b` to the accumulation buffer, the
/// way font-rs accumulates outlines: each pixel receives the area between the
/// edge and its right side, and the pixel to its right the remaining cover.
fn accumulate(accumulation: &mut [f32], stride: usize, rows: usize, a: DVec2, b: DVec2) {
    if (a.y - b.y).abs() < 1e-12 {
        return;
    }
    let (direction, top, bottom) = if a.y < b.y { (1.0, a, b) } else { (-1.0, b, a) };
    let dxdy = (bottom.x - top.x) / (bottom.y - top.y);
    let y_start = top.y.max(0.0);
    let y_end = bottom.y.min(rows as f64);
    if y_start >= y_end {
        return;
    }
    let mut x = top.x + (y_start - top.y) * dxdy;
    for row in y_start.floor() as usize..(y_end.ceil() as usize).min(rows) {
        let row_top = (row as f64).max(y_start);
        let row_bottom = ((row + 1) as f64).min(y_end);
        let dy = row_bottom - row_top;
        let x_next = x + dy * dxdy;
        let d = (dy * direction) as f32;
        let (x0, x1) = if x < x_next { (x, x_next) } else { (x_next, x) };
        let base = row * stride;
        let x0_floor = x0.floor();
        let x0_int = x0_floor as isize;
        let x1_ceil = x1.ceil() as isize;
        if x1_ceil <= x0_int + 1 {
            // The edge stays within one pixel column.
            let xmf = (0.5 * (x + x_next) - x0_floor) as f32;
            add(accumulation, base, stride, x0_int, d - d * xmf);
            add(accumulation, base, stride, x0_int + 1, d * xmf);
        } else {
            let s = (1.0 / (x1 - x0)) as f32;
            let x0f = (x0 - x0_floor) as f32;
            let a0 = 0.5 * s * (1.0 - x0f) * (1.0 - x0f);
            let x1f = (x1 - x1.ceil() + 1.0) as f32;
            let am = 0.5 * s * x1f * x1f;
            add(accumulation, base, stride, x0_int, d * a0);
            if x1_ceil == x0_int + 2 {
                add(accumulation, base, stride, x0_int + 1, d * (1.0 - a0 - am));
            } else {
                let a1 = s * (1.5 - x0f);
                add(accumulation, base, stride, x0_int + 1, d * (a1 - a0));
                for column in x0_int + 2..x1_ceil - 1 {
                    add(accumulation, base, stride, column, d * s);
                }
                let a2 = a1 + (x1_ceil - x0_int - 3) as f32 * s;
                add(accumulation, base, stride, x1_ceil - 1, d * (1.0 - a2 - am));
            }
            add(accumulation, base, stride, x1_ceil, d * am);
        }
        x = x_next;
    }
}

fn add(accumulation: &mut [f32], base: usize, stride: usize, column: isize, value: f32) {
    // Area left of the canvas still counts toward the row's running sum;
    // area right of it no longer matters.
    if column < stride as isize
        && let Some(cell) = accumulation.get_mut(base + column.max(0) as usize)
    {
        *cell += value;
    }
}

/// The outline of `path` stroked with `width`: butt caps, miter joins
/// (bevelled past a miter limit of 10, z2d's default).
fn stroke_outline(path: &Path, width: f64) -> Path {
    let half = width / 2.0;
    let mut outline = Path::default();
    for (points, closed) in &path.contours {
        let mut points: Vec<DVec2> = points.clone();
        points.dedup_by(|a, b| a.distance(*b) < 1e-9);
        if *closed
            && points.len() > 2
            && points
                .first()
                .zip(points.last())
                .is_some_and(|(first, last)| first.distance(*last) < 1e-9)
        {
            points.pop();
        }
        if points.len() < 2 {
            continue;
        }
        // The left normal of each segment.
        let segments = points.len() - usize::from(!*closed);
        let normals: Vec<DVec2> = points
            .iter()
            .zip(points.iter().cycle().skip(1))
            .take(segments)
            .map(|(a, b)| (*b - *a).normalize().perp())
            .collect();
        // Offset points on one side at each vertex.
        let side = |sign: f64| -> Vec<DVec2> {
            let mut result = Vec::with_capacity(points.len() + 2);
            for (i, point) in points.iter().enumerate() {
                let before = match i.checked_sub(1) {
                    Some(previous) => normals.get(previous),
                    None if *closed => normals.last(),
                    None => None,
                };
                let after = normals.get(i);
                match (before.copied(), after.copied()) {
                    (Some(a), Some(b)) => {
                        let miter = a + b;
                        let cos = a.dot(b);
                        if miter.length_squared() > 1e-12 && (2.0 / (1.0 + cos)).sqrt() <= 10.0 {
                            let miter = miter.normalize() * (half / ((1.0 + cos) / 2.0).sqrt());
                            result.push(*point + miter * sign);
                        } else {
                            result.push(*point + a * half * sign);
                            result.push(*point + b * half * sign);
                        }
                    }
                    (Some(a), None) => result.push(*point + a * half * sign),
                    (None, Some(b)) => result.push(*point + b * half * sign),
                    (None, None) => {}
                }
            }
            result
        };
        let left = side(1.0);
        let right = side(-1.0);
        if *closed {
            outline.contours.push((left, true));
            outline
                .contours
                .push((right.into_iter().rev().collect(), true));
        } else {
            let mut contour = left;
            contour.extend(right.into_iter().rev());
            outline.contours.push((contour, true));
        }
    }
    outline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawing_on_an_empty_canvas_draws_nothing() {
        for (width, height) in [(0, 8), (8, 0), (0, 0)] {
            let mut canvas = Canvas::new(width, height);
            for shade in [Shade::Light, Shade::Medium, Shade::Dark, Shade::On] {
                canvas.box_(0, 0, 1, 1, shade);
            }
            canvas.line(DVec2::ZERO, DVec2::splat(4.0), 2.0, Shade::On);
            canvas.flip_horizontal();
            assert!(canvas.finish().is_none());
        }
    }

    #[test]
    fn filled_polygons_have_exact_area_coverage() {
        let mut canvas = Canvas::new(8, 8);
        let mut path = Path::default();
        // A pixel-aligned square is fully opaque with crisp edges.
        path.move_to(1.0, 1.0)
            .line_to(5.0, 1.0)
            .line_to(5.0, 5.0)
            .line_to(1.0, 5.0)
            .close();
        canvas.fill_path(&path, Shade::On);
        let sprite = canvas.finish().unwrap();
        assert_eq!(sprite.offset, IVec2::new(1, 1));
        assert_eq!(sprite.size, UVec2::new(4, 4));
        assert!(sprite.alpha.iter().all(|a| *a == 255));

        // A half-pixel offset halves the edge coverage.
        let mut canvas = Canvas::new(8, 8);
        let mut path = Path::default();
        path.move_to(1.5, 1.0)
            .line_to(3.5, 1.0)
            .line_to(3.5, 2.0)
            .line_to(1.5, 2.0)
            .close();
        canvas.fill_path(&path, Shade::On);
        let sprite = canvas.finish().unwrap();
        assert_eq!(sprite.alpha, vec![128, 255, 128]);

        // A diagonal splits pixels by area.
        let mut canvas = Canvas::new(8, 8);
        canvas.triangle(
            [
                DVec2::new(0.0, 0.0),
                DVec2::new(2.0, 0.0),
                DVec2::new(0.0, 2.0),
            ],
            Shade::On,
        );
        let sprite = canvas.finish().unwrap();
        assert_eq!(sprite.alpha, vec![255, 128, 128, 0]);
    }

    #[test]
    fn strokes_and_inner_strokes_cover_their_bands() {
        let mut canvas = Canvas::new(8, 8);
        canvas.line(DVec2::new(0.0, 4.0), DVec2::new(8.0, 4.0), 2.0, Shade::On);
        let sprite = canvas.finish().unwrap();
        assert_eq!(
            (sprite.offset, sprite.size),
            (IVec2::new(0, 3), UVec2::new(8, 2))
        );
        assert!(sprite.alpha.iter().all(|a| *a == 255));

        // A ring: the stroke of a closed contour leaves its middle empty.
        let mut canvas = Canvas::new(8, 8);
        let mut square = Path::default();
        square
            .move_to(0.0, 0.0)
            .line_to(8.0, 0.0)
            .line_to(8.0, 8.0)
            .line_to(0.0, 8.0)
            .close();
        canvas.inner_stroke_path(&square, 1.0, Shade::On);
        let sprite = canvas.finish().unwrap();
        assert_eq!(sprite.size, UVec2::new(8, 8));
        assert_eq!(sprite.alpha[0], 255);
        assert_eq!(sprite.alpha[9], 0, "inside the one-pixel band");
    }

    #[test]
    fn a_stroke_that_consumes_its_circle_fills_it() {
        let drawn = |size: u32, center: f64, radius: f64, stroke: Option<f64>| {
            let mut canvas = Canvas::new(size, size);
            canvas.circle(DVec2::splat(center), radius, stroke);
            canvas.finish()
        };
        for (size, radius, stroke) in [(1, 0.5, 1.0), (4, 2.0, 2.0), (4, 1.5, 3.0)] {
            let center = f64::from(size) / 2.0;
            let filled = drawn(size, center, radius, None);
            assert!(filled.is_some(), "radius {radius}");
            assert_eq!(drawn(size, center, radius, Some(stroke)), filled);
        }
        // A thin stroke keeps its hole.
        let ring = drawn(8, 4.0, 4.0, Some(1.0)).unwrap();
        let middle = (4 - ring.offset.y) as u32 * ring.size.x + (4 - ring.offset.x) as u32;
        assert_eq!(ring.alpha[middle as usize], 0);
        assert_ne!(Some(ring), drawn(8, 4.0, 4.0, None));
    }

    #[test]
    fn finishing_trims_to_the_ink_in_the_cell_frame() {
        let frame = |sprite: Option<Sprite>| sprite.map(|sprite| (sprite.offset, sprite.size));
        let mut canvas = Canvas::new(8, 4);
        assert_eq!(frame(canvas.finish()), None, "blank");
        canvas.pixel(5, 2, 9);
        assert_eq!(
            frame(canvas.finish()),
            Some((IVec2::new(5, 2), UVec2::ONE)),
            "a lone pixel"
        );
        // Ink only in the margin is clipped away.
        let mut margin = Canvas::new(8, 4);
        margin.box_(-2, -1, 0, 0, Shade::On);
        assert!(margin.finish().is_some());
        margin.clip_to_cell();
        assert_eq!(frame(margin.finish()), None, "clipped away");

        // Asymmetric ink: columns -2..=0 of row 0, and column 5 of row 2.
        // Flipping mirrors the padded 8x4 cell, so cell column x becomes 7 - x.
        canvas.box_(-2, 0, 1, 1, Shade::On);
        let unclipped = (IVec2::new(-2, 0), UVec2::new(8, 3));
        let clipped = (IVec2::new(0, 0), UVec2::new(6, 3));
        let flipped = (IVec2::new(2, 0), UVec2::new(8, 3));
        let flipped_clipped = (IVec2::new(2, 0), UVec2::new(6, 3));
        let mut clip_first = Canvas::new(8, 4);
        clip_first.pixels.clone_from(&canvas.pixels);
        clip_first.clip_to_cell();
        assert_eq!(frame(canvas.finish()), Some(unclipped));
        assert_eq!(frame(clip_first.finish()), Some(clipped));
        canvas.flip_horizontal();
        clip_first.flip_horizontal();
        assert_eq!(frame(canvas.finish()), Some(flipped));
        assert_eq!(frame(clip_first.finish()), Some(flipped_clipped));
        canvas.clip_to_cell();
        assert_eq!(canvas.finish(), clip_first.finish(), "clip after the flip");
    }
}
