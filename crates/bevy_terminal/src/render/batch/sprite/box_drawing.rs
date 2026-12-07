//! Box Drawing, U+2500–257F (Ghostty's `sprite/draw/box.zig`).

use super::canvas::{Canvas, Path, Shade};
use super::{Corner, Metrics};
use bevy::math::DVec2;

/// The style of a line from the cell's center to one edge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Style {
    None,
    Light,
    Heavy,
    Double,
}

use Style::{Double as D, Heavy as H, Light as L, None as N};

pub(super) fn draw(codepoint: u32, canvas: &mut Canvas, metrics: Metrics) {
    let light = metrics.box_thickness;
    let heavy = 2 * light;
    let dashes = |canvas: &mut Canvas, count, thick, gap, vertical| {
        dashes(metrics, canvas, count, thick, gap, vertical);
    };
    match codepoint {
        0x2500 => lines(metrics, canvas, [N, L, N, L]),
        0x2501 => lines(metrics, canvas, [N, H, N, H]),
        0x2502 => lines(metrics, canvas, [L, N, L, N]),
        0x2503 => lines(metrics, canvas, [H, N, H, N]),
        0x250c => lines(metrics, canvas, [N, L, L, N]),
        0x250d => lines(metrics, canvas, [N, H, L, N]),
        0x250e => lines(metrics, canvas, [N, L, H, N]),
        0x250f => lines(metrics, canvas, [N, H, H, N]),
        0x2510 => lines(metrics, canvas, [N, N, L, L]),
        0x2511 => lines(metrics, canvas, [N, N, L, H]),
        0x2512 => lines(metrics, canvas, [N, N, H, L]),
        0x2513 => lines(metrics, canvas, [N, N, H, H]),
        0x2514 => lines(metrics, canvas, [L, L, N, N]),
        0x2515 => lines(metrics, canvas, [L, H, N, N]),
        0x2516 => lines(metrics, canvas, [H, L, N, N]),
        0x2517 => lines(metrics, canvas, [H, H, N, N]),
        0x2518 => lines(metrics, canvas, [L, N, N, L]),
        0x2519 => lines(metrics, canvas, [L, N, N, H]),
        0x251a => lines(metrics, canvas, [H, N, N, L]),
        0x251b => lines(metrics, canvas, [H, N, N, H]),
        0x251c => lines(metrics, canvas, [L, L, L, N]),
        0x251d => lines(metrics, canvas, [L, H, L, N]),
        0x251e => lines(metrics, canvas, [H, L, L, N]),
        0x251f => lines(metrics, canvas, [L, L, H, N]),
        0x2520 => lines(metrics, canvas, [H, L, H, N]),
        0x2521 => lines(metrics, canvas, [H, H, L, N]),
        0x2522 => lines(metrics, canvas, [L, H, H, N]),
        0x2523 => lines(metrics, canvas, [H, H, H, N]),
        0x2524 => lines(metrics, canvas, [L, N, L, L]),
        0x2525 => lines(metrics, canvas, [L, N, L, H]),
        0x2526 => lines(metrics, canvas, [H, N, L, L]),
        0x2527 => lines(metrics, canvas, [L, N, H, L]),
        0x2528 => lines(metrics, canvas, [H, N, H, L]),
        0x2529 => lines(metrics, canvas, [H, N, L, H]),
        0x252a => lines(metrics, canvas, [L, N, H, H]),
        0x252b => lines(metrics, canvas, [H, N, H, H]),
        0x252c => lines(metrics, canvas, [N, L, L, L]),
        0x252d => lines(metrics, canvas, [N, L, L, H]),
        0x252e => lines(metrics, canvas, [N, H, L, L]),
        0x252f => lines(metrics, canvas, [N, H, L, H]),
        0x2530 => lines(metrics, canvas, [N, L, H, L]),
        0x2531 => lines(metrics, canvas, [N, L, H, H]),
        0x2532 => lines(metrics, canvas, [N, H, H, L]),
        0x2533 => lines(metrics, canvas, [N, H, H, H]),
        0x2534 => lines(metrics, canvas, [L, L, N, L]),
        0x2535 => lines(metrics, canvas, [L, L, N, H]),
        0x2536 => lines(metrics, canvas, [L, H, N, L]),
        0x2537 => lines(metrics, canvas, [L, H, N, H]),
        0x2538 => lines(metrics, canvas, [H, L, N, L]),
        0x2539 => lines(metrics, canvas, [H, L, N, H]),
        0x253a => lines(metrics, canvas, [H, H, N, L]),
        0x253b => lines(metrics, canvas, [H, H, N, H]),
        0x253c => lines(metrics, canvas, [L, L, L, L]),
        0x253d => lines(metrics, canvas, [L, L, L, H]),
        0x253e => lines(metrics, canvas, [L, H, L, L]),
        0x253f => lines(metrics, canvas, [L, H, L, H]),
        0x2540 => lines(metrics, canvas, [H, L, L, L]),
        0x2541 => lines(metrics, canvas, [L, L, H, L]),
        0x2542 => lines(metrics, canvas, [H, L, H, L]),
        0x2543 => lines(metrics, canvas, [H, L, L, H]),
        0x2544 => lines(metrics, canvas, [H, H, L, L]),
        0x2545 => lines(metrics, canvas, [L, L, H, H]),
        0x2546 => lines(metrics, canvas, [L, H, H, L]),
        0x2547 => lines(metrics, canvas, [H, H, L, H]),
        0x2548 => lines(metrics, canvas, [L, H, H, H]),
        0x2549 => lines(metrics, canvas, [H, L, H, H]),
        0x254a => lines(metrics, canvas, [H, H, H, L]),
        0x254b => lines(metrics, canvas, [H, H, H, H]),
        0x2550 => lines(metrics, canvas, [N, D, N, D]),
        0x2551 => lines(metrics, canvas, [D, N, D, N]),
        0x2552 => lines(metrics, canvas, [N, D, L, N]),
        0x2553 => lines(metrics, canvas, [N, L, D, N]),
        0x2554 => lines(metrics, canvas, [N, D, D, N]),
        0x2555 => lines(metrics, canvas, [N, N, L, D]),
        0x2556 => lines(metrics, canvas, [N, N, D, L]),
        0x2557 => lines(metrics, canvas, [N, N, D, D]),
        0x2558 => lines(metrics, canvas, [L, D, N, N]),
        0x2559 => lines(metrics, canvas, [D, L, N, N]),
        0x255a => lines(metrics, canvas, [D, D, N, N]),
        0x255b => lines(metrics, canvas, [L, N, N, D]),
        0x255c => lines(metrics, canvas, [D, N, N, L]),
        0x255d => lines(metrics, canvas, [D, N, N, D]),
        0x255e => lines(metrics, canvas, [L, D, L, N]),
        0x255f => lines(metrics, canvas, [D, L, D, N]),
        0x2560 => lines(metrics, canvas, [D, D, D, N]),
        0x2561 => lines(metrics, canvas, [L, N, L, D]),
        0x2562 => lines(metrics, canvas, [D, N, D, L]),
        0x2563 => lines(metrics, canvas, [D, N, D, D]),
        0x2564 => lines(metrics, canvas, [N, D, L, D]),
        0x2565 => lines(metrics, canvas, [N, L, D, L]),
        0x2566 => lines(metrics, canvas, [N, D, D, D]),
        0x2567 => lines(metrics, canvas, [L, D, N, D]),
        0x2568 => lines(metrics, canvas, [D, L, N, L]),
        0x2569 => lines(metrics, canvas, [D, D, N, D]),
        0x256a => lines(metrics, canvas, [L, D, L, D]),
        0x256b => lines(metrics, canvas, [D, L, D, L]),
        0x256c => lines(metrics, canvas, [D, D, D, D]),
        0x2574 => lines(metrics, canvas, [N, N, N, L]),
        0x2575 => lines(metrics, canvas, [L, N, N, N]),
        0x2576 => lines(metrics, canvas, [N, L, N, N]),
        0x2577 => lines(metrics, canvas, [N, N, L, N]),
        0x2578 => lines(metrics, canvas, [N, N, N, H]),
        0x2579 => lines(metrics, canvas, [H, N, N, N]),
        0x257a => lines(metrics, canvas, [N, H, N, N]),
        0x257b => lines(metrics, canvas, [N, N, H, N]),
        0x257c => lines(metrics, canvas, [N, H, N, L]),
        0x257d => lines(metrics, canvas, [L, N, H, N]),
        0x257e => lines(metrics, canvas, [N, L, N, H]),
        0x257f => lines(metrics, canvas, [H, N, L, N]),
        0x2504 => dashes(canvas, 3, light, light.max(4), false),
        0x2505 => dashes(canvas, 3, heavy, light.max(4), false),
        0x2506 => dashes(canvas, 3, light, light.max(4), true),
        0x2507 => dashes(canvas, 3, heavy, light.max(4), true),
        0x2508 => dashes(canvas, 4, light, light.max(4), false),
        0x2509 => dashes(canvas, 4, heavy, light.max(4), false),
        0x250a => dashes(canvas, 4, light, light.max(4), true),
        0x250b => dashes(canvas, 4, heavy, light.max(4), true),
        0x254c => dashes(canvas, 2, light, light, false),
        0x254d => dashes(canvas, 2, heavy, heavy, false),
        0x254e => dashes(canvas, 2, light, heavy, true),
        0x254f => dashes(canvas, 2, heavy, heavy, true),
        0x256d => arc(metrics, canvas, Corner::BottomRight),
        0x256e => arc(metrics, canvas, Corner::BottomLeft),
        0x256f => arc(metrics, canvas, Corner::TopLeft),
        0x2570 => arc(metrics, canvas, Corner::TopRight),
        0x2571 => diagonal(metrics, canvas, true),
        0x2572 => diagonal(metrics, canvas, false),
        // U+2573, the last one.
        _ => {
            diagonal(metrics, canvas, true);
            diagonal(metrics, canvas, false);
        }
    }
}

/// Draws lines from the center to the edges in `[up, right, down, left]`
/// styles, joining heavy, light and doubled strokes as Ghostty does.
pub(super) fn lines(metrics: Metrics, canvas: &mut Canvas, [up, right, down, left]: [Style; 4]) {
    let light = metrics.box_thickness;
    let (width, height) = (metrics.cell_width, metrics.cell_height);

    let (h, v) = (Band::across(height, light), Band::across(width, light));
    let (up_bottom, down_top) = h.limits(left, right, up == down);
    let (left_right, right_left) = v.limits(up, down, left == right);
    // Each arm spans `span` along its axis, between its edge and its limit,
    // centered across it in its band. Each rail of a double arm, the one
    // before the light band and the one after it, spans `joined` instead
    // where the stroke crossing on its side is double too, stopping at the
    // near edge of that stroke's light band.
    for (style, vertical, span, joined) in [
        (up, true, (0, up_bottom), (0, h.light.0)),
        (right, false, (right_left, width), (v.light.1, width)),
        (down, true, (down_top, height), (h.light.1, height)),
        (left, false, (0, left_right), (0, v.light.0)),
    ] {
        // Crossings in rail order: left and right of a vertical arm, above
        // and below a horizontal one.
        let (band, crossings) = if vertical {
            (v, [left, right])
        } else {
            (h, [up, down])
        };
        let mut rect = |(a0, a1): (u32, u32), (s0, s1): (u32, u32)| {
            let [x0, y0, x1, y1] = if vertical {
                [a0, s0, a1, s1]
            } else {
                [s0, a0, s1, a1]
            };
            canvas.box_(x0 as i32, y0 as i32, x1 as i32, y1 as i32, Shade::On);
        };
        match style {
            N => {}
            L => rect(band.light, span),
            H => rect(band.heavy, span),
            D => {
                let rails = [(band.double.0, band.light.0), (band.light.1, band.double.1)];
                for (rail, crossing) in rails.into_iter().zip(crossings) {
                    rect(rail, if crossing == D { joined } else { span });
                }
            }
        }
    }
}

/// The `(start, end)` edges of the light, heavy and double bands centered
/// across one axis of the cell.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Band {
    light: (u32, u32),
    heavy: (u32, u32),
    double: (u32, u32),
}

impl Band {
    fn across(length: u32, light: u32) -> Self {
        let light_start = length.saturating_sub(light) / 2;
        let light_end = light_start.saturating_add(light);
        let heavy_start = length.saturating_sub(2 * light) / 2;
        Self {
            light: (light_start, light_end),
            heavy: (heavy_start, heavy_start.saturating_add(2 * light)),
            double: (
                light_start.saturating_sub(light),
                light_end.saturating_add(light),
            ),
        }
    }

    /// Where the strokes from this band's start side and from its end side
    /// stop, where the band holds the crossing strokes `a` and `b`; `straight`
    /// when the two strokes have one style. They cross a heavy band; a
    /// double or light one unless the crossing strokes are one non-absent
    /// style and the strokes differ, which meet in the light band.
    fn limits(self, a: Style, b: Style, straight: bool) -> (u32, u32) {
        let far = |(start, end)| (end, start);
        if a == H || b == H {
            far(self.heavy)
        } else if a != b || straight {
            far(if a == D || b == D {
                self.double
            } else {
                self.light
            })
        } else if a == N && b == N {
            far(self.light)
        } else {
            self.light
        }
    }
}

/// A cell-spanning diagonal, `╱` from the upper right to the lower left
/// corner when `rising`, otherwise `╲` from the upper left to the lower
/// right; both overshoot the cell along their own slope.
pub(super) fn diagonal(metrics: Metrics, canvas: &mut Canvas, rising: bool) {
    let (width, height) = metrics.size();
    let slope = DVec2::new((width / height).min(1.0), (height / width).min(1.0)) * 0.5;
    let (top, bottom) = (width + slope.x, -slope.x);
    let (top, bottom) = if rising { (top, bottom) } else { (bottom, top) };
    canvas.line(
        DVec2::new(top, -slope.y),
        DVec2::new(bottom, height + slope.y),
        f64::from(metrics.box_thickness),
        Shade::On,
    );
}

/// A rounded light corner joining the center lines towards `corner`'s two edges.
pub(super) fn arc(metrics: Metrics, canvas: &mut Canvas, corner: Corner) {
    let [start, a, c1, c2, b, end] = arc_points(metrics, corner);
    let mut path = Path::default();
    path.move_to(start.x, start.y)
        .line_to(a.x, a.y)
        .curve_to(c1.x, c1.y, c2.x, c2.y, b.x, b.y)
        .line_to(end.x, end.y);
    canvas.stroke_path(&path, f64::from(metrics.box_thickness), Shade::On);
}

/// The two straight segments and the cubic joining their tangencies.
pub(super) fn arc_points(metrics: Metrics, corner: Corner) -> [DVec2; 6] {
    let (width, height) = metrics.size();
    let (DVec2 { x: cx, y: cy }, r) = metrics.line_circle();
    // Fraction away from the center of the middle control points.
    let s = 0.25;
    let (vertical_edge, horizontal_edge, dy, dx) = match corner {
        Corner::TopLeft => (0.0, 0.0, -1.0, -1.0),
        Corner::TopRight => (0.0, width, -1.0, 1.0),
        Corner::BottomLeft => (height, 0.0, 1.0, -1.0),
        Corner::BottomRight => (height, width, 1.0, 1.0),
    };
    let point = DVec2::new;
    [
        point(cx, vertical_edge),
        point(cx, cy + dy * r),
        point(cx, cy + dy * s * r),
        point(cx + dx * s * r, cy),
        point(cx + dx * r, cy),
        point(horizontal_edge, cy),
    ]
}

/// Evenly tiling dashes along the cell: `count` dashes `thick` pixels wide,
/// with half gaps at both ends horizontally and a full gap at the bottom
/// vertically. Cells too small for gaps get a plain light line.
fn dashes(
    metrics: Metrics,
    canvas: &mut Canvas,
    count: u32,
    thick: u32,
    desired_gap: u32,
    vertical: bool,
) {
    let (length, across) = if vertical {
        (metrics.cell_height, metrics.cell_width)
    } else {
        (metrics.cell_width, metrics.cell_height)
    };
    if length < 2 * count {
        let line = if vertical { [L, N, L, N] } else { [N, L, N, L] };
        return lines(metrics, canvas, line);
    }
    let count = count as i32;
    let gap = desired_gap.min(length / (2 * count as u32)) as i32;
    let total_dash = length as i32 - count * gap;
    let (dash, extra) = (total_dash.div_euclid(count), total_dash.rem_euclid(count));
    let (side, thick) = ((across.saturating_sub(thick) / 2) as i32, thick as i32);
    let mut start = if vertical { 0 } else { gap.div_euclid(2) };
    for index in 0..count {
        let end = start + dash + i32::from(index < extra);
        if vertical {
            canvas.box_(side, start, side + thick, end, Shade::On);
        } else {
            canvas.box_(start, side, end, side + thick, Shade::On);
        }
        start = end + gap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::math::IVec2;

    #[test]
    fn strokes_stop_at_the_band_their_crossing_strokes_need() {
        // Every edge distinct, so a wrong pick or a swapped side shows.
        let band = Band {
            light: (10, 11),
            heavy: (20, 22),
            double: (30, 33),
        };
        for a in [N, L, H, D] {
            for b in [N, L, H, D] {
                for straight in [false, true] {
                    // Strokes cross unless they differ into one line that
                    // continues straight across.
                    let crosses = a != b || straight || a == N;
                    let expected = if a == H || b == H {
                        (22, 20)
                    } else if !crosses {
                        (10, 11)
                    } else if a == D || b == D {
                        (33, 30)
                    } else {
                        (11, 10)
                    };
                    let label = format!("{a:?} {b:?} straight {straight}");
                    assert_eq!(band.limits(a, b, straight), expected, "{label}");
                }
            }
        }
    }

    /// The inked pixels of `styles` drawn in a `width` × `height` cell.
    fn inked(width: u32, height: u32, thickness: u32, styles: [Style; 4]) -> Vec<(i32, i32)> {
        let metrics = Metrics {
            cell_width: width,
            cell_height: height,
            box_thickness: thickness,
        };
        let mut canvas = Canvas::new(width, height);
        lines(metrics, &mut canvas, styles);
        let Some(sprite) = canvas.finish() else {
            return Vec::new();
        };
        let size = sprite.size.x as usize;
        (sprite.alpha.iter().enumerate())
            .filter(|(_, alpha)| **alpha > 0)
            .map(|(i, _)| sprite.offset + IVec2::new((i % size) as i32, (i / size) as i32))
            .map(|at| (at.x, at.y))
            .collect()
    }

    #[test]
    fn double_rails_join_the_double_stroke_on_their_own_side() {
        // In a 9x17 cell, inner double rails stop at each other's near light
        // edge, outer rails meet at their corner, and an opposite light arm
        // crosses the double band to the cell edge.
        let (x, y) = (Band::across(9, 1), Band::across(17, 1));
        let (x_outer, y_outer) = (x.double.1 - 1, y.double.1 - 1);
        let pixels = inked(9, 17, 1, [D, L, N, D]);
        let lit = |px: u32, py: u32| pixels.contains(&(px as i32, py as i32));
        // Inner horizontal rail stops before the light column; outer rail connects to the outer
        // vertical rail and stops there.
        assert!(lit(x.double.0, y.double.0));
        assert!(!lit(x.light.0, y.double.0));
        assert!(lit(x.light.0, y_outer));
        assert!(lit(x_outer, y_outer));
        assert!(!lit(x.double.1, y_outer));
        assert!(!lit(x_outer, y.double.1));
        // The right light arm crosses the vertical double band to the right cell edge.
        assert!(lit(x.double.0, y.light.0));
        assert!(lit(x.light.0, y.light.0));
        assert!(lit(8, y.light.0));
        // Without the right light arm, the inner vertical rail visibly stops at the light row
        // while the outer vertical rail continues through it to meet the outer horizontal rail.
        let corner = inked(9, 17, 1, [D, N, N, D]);
        let lit_corner = |px: u32, py: u32| corner.contains(&(px as i32, py as i32));
        assert!(!lit_corner(x.double.0, y.light.0));
        assert!(lit_corner(x_outer, y.light.0));
        assert!(lit_corner(x_outer, y_outer));
    }

    /// Swapping the axes draws the transposed strokes: up and left trade
    /// places, as do down and right.
    #[test]
    fn lines_transpose_with_their_cell() {
        let styles = [N, L, H, D];
        for (width, height, thickness) in [(9, 17, 1), (12, 7, 2), (11, 20, 3), (4, 4, 1)] {
            for index in 0..256 {
                let [up, right, down, left] =
                    [0, 2, 4, 6].map(|shift| styles[(index >> shift) & 3]);
                let mut transposed: Vec<_> =
                    inked(width, height, thickness, [up, right, down, left])
                        .into_iter()
                        .map(|(x, y)| (y, x))
                        .collect();
                transposed.sort_by_key(|(x, y)| (*y, *x));
                let label = format!(
                    "{:?} at {width}x{height}+{thickness}",
                    [up, right, down, left]
                );
                assert_eq!(
                    transposed,
                    inked(height, width, thickness, [left, down, right, up]),
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn half_lines_reach_the_far_side_of_the_light_band() {
        let metrics = Metrics {
            cell_width: 9,
            cell_height: 17,
            box_thickness: 1,
        };
        // U+2575, U+2576, U+2577 and U+2574: the light band is column 4 and
        // row 8, and nothing crosses it.
        for (styles, columns, rows) in [
            ([L, N, N, N], 4..=4, 0..=8),
            ([N, L, N, N], 4..=8, 8..=8),
            ([N, N, L, N], 4..=4, 8..=16),
            ([N, N, N, L], 0..=4, 8..=8),
        ] {
            let mut canvas = Canvas::new(9, 17);
            lines(metrics, &mut canvas, styles);
            let sprite = canvas.finish().unwrap();
            let width = sprite.size.x as usize;
            let ink: Vec<_> = (sprite.alpha.iter().enumerate())
                .filter(|(_, alpha)| **alpha > 0)
                .map(|(i, _)| sprite.offset + IVec2::new((i % width) as i32, (i / width) as i32))
                .collect();
            let expected: Vec<_> =
                (rows.flat_map(|y| columns.clone().map(move |x| IVec2::new(x, y)))).collect();
            assert_eq!(ink, expected, "{styles:?}");
        }
    }
}
