//! Rules every sprite follows: drawing never fails at any cell size, box
//! drawing lines meet their neighbours' lines at the cell edges, blocks fill
//! their fraction of the cell, and shades are dithered dots that tile.

use super::*;
use bevy::math::{IVec2, UVec2};

fn metrics(cell_width: u32, cell_height: u32, box_thickness: u32) -> Metrics {
    Metrics {
        cell_width,
        cell_height,
        box_thickness,
    }
}

fn sprites() -> impl Iterator<Item = u32> {
    (0x2500..=0x1fbef).filter(|codepoint| is_sprite(*codepoint))
}

/// The coverage of `codepoint` inside the cell, row by row; ink drawn
/// outside the cell is dropped.
fn cell_alpha(codepoint: u32, metrics: Metrics) -> Vec<u8> {
    let (width, height) = (metrics.cell_width, metrics.cell_height);
    let mut cell = vec![0; (width * height) as usize];
    let Some(sprite) = draw(codepoint, metrics) else {
        return cell;
    };
    for (index, alpha) in sprite.alpha.iter().enumerate() {
        let index = index as u32;
        let at =
            sprite.offset + UVec2::new(index % sprite.size.x, index / sprite.size.x).as_ivec2();
        if at.x >= 0 && at.y >= 0 && (at.x as u32) < width && (at.y as u32) < height {
            cell[(at.y as u32 * width + at.x as u32) as usize] = *alpha;
        }
    }
    cell
}

#[test]
fn every_sprite_draws_at_any_cell_size() {
    let tiny = (1..=5).flat_map(|width| (1..=5).map(move |height| (width, height, 1)));
    for (width, height, thickness) in tiny.chain([(7, 30, 2), (40, 20, 5), (96, 200, 9)]) {
        let metrics = metrics(width, height, thickness);
        for codepoint in sprites() {
            let Some(sprite) = draw(codepoint, metrics) else {
                continue;
            };
            let label = format!("U+{codepoint:04X} at {width}x{height}");
            assert_eq!(
                sprite.alpha.len(),
                (sprite.size.x * sprite.size.y) as usize,
                "{label}"
            );
            // Drawings may overshoot the cell by at most its quarter margin.
            let margin = IVec2::new(width as i32 / 4, height as i32 / 4);
            let end = sprite.offset + sprite.size.as_ivec2();
            assert!(sprite.offset.cmpge(-margin).all(), "{label}");
            assert!(
                end.cmple(IVec2::new(width as i32, height as i32) + margin)
                    .all(),
                "{label}"
            );
        }
    }
}

/// Every edge a box-drawing line reaches is crossed exactly like a straight
/// light, heavy or double line crosses it, so neighbouring cells join
/// without seams or steps.
#[test]
fn box_drawing_lines_meet_at_cell_edges() {
    let fading = 0xf5d2..=0xf5d5;
    let diagonals = 0x2571..=0x2573;
    for (width, height, thickness) in [
        (18, 36, 4),
        (12, 24, 3),
        (11, 21, 2),
        (9, 17, 1),
        (8, 15, 1),
    ] {
        let metrics = metrics(width, height, thickness);
        let inked = |codepoint: u32| -> Vec<bool> {
            let alpha = cell_alpha(codepoint, metrics);
            alpha.iter().map(|alpha| *alpha >= 128).collect()
        };
        let column = |ink: &[bool], x: u32| -> Vec<bool> {
            (0..height).map(|y| ink[(y * width + x) as usize]).collect()
        };
        let row = |ink: &[bool], y: u32| -> Vec<bool> {
            (0..width).map(|x| ink[(y * width + x) as usize]).collect()
        };
        // ─ ━ ═ and │ ┃ ║: straight lines continue across their own edges.
        let across: Vec<Vec<bool>> = [0x2500, 0x2501, 0x2550]
            .map(|codepoint| {
                let ink = inked(codepoint);
                assert_eq!(column(&ink, 0), column(&ink, width - 1));
                column(&ink, 0)
            })
            .into();
        let down: Vec<Vec<bool>> = [0x2502, 0x2503, 0x2551]
            .map(|codepoint| {
                let ink = inked(codepoint);
                assert_eq!(row(&ink, 0), row(&ink, height - 1));
                row(&ink, 0)
            })
            .into();
        // Light lines are the box thickness, heavy ones twice that.
        let count = |line: &[bool]| line.iter().filter(|inked| **inked).count() as u32;
        assert_eq!(
            (count(&across[0]), count(&across[1])),
            (thickness, 2 * thickness)
        );
        assert_eq!(
            (count(&down[0]), count(&down[1])),
            (thickness, 2 * thickness)
        );

        let lines = (0x2500..=0x257f).chain([0x1fbaf]).chain(0xf5d0..=0xf5ed);
        for codepoint in lines.filter(|c| !fading.contains(c) && !diagonals.contains(c)) {
            let ink = inked(codepoint);
            let edges = [
                (column(&ink, 0), &across),
                (column(&ink, width - 1), &across),
                (row(&ink, 0), &down),
                (row(&ink, height - 1), &down),
            ];
            for (edge, (crossing, straight)) in ["left", "right", "top", "bottom"].iter().zip(edges)
            {
                assert!(
                    crossing.iter().all(|inked| !inked) || straight.contains(&crossing),
                    "U+{codepoint:04X} at {width}x{height}+{thickness}: {edge} edge {crossing:?}"
                );
            }
        }
    }
}

/// Eighth blocks fill whole rows from the bottom or columns from the left.
#[test]
fn eighth_blocks_fill_their_fraction() {
    for (width, height) in [(9, 17), (10, 20), (11, 21), (3, 5)] {
        let metrics = metrics(width, height, 1);
        let eighths = |n: u32, size: u32| (f64::from(n * size) / 8.0).round() as u32;
        for n in 1..=8 {
            let lower = cell_alpha(0x2580 + n, metrics);
            let left = cell_alpha(0x2590 - n, metrics);
            for y in 0..height {
                for x in 0..width {
                    let index = (y * width + x) as usize;
                    let in_lower = y >= height - eighths(n, height);
                    assert_eq!(lower[index] == 255, in_lower, "U+{:04X}", 0x2580 + n);
                    assert_eq!(
                        left[index] == 255,
                        x < eighths(n, width),
                        "U+{:04X}",
                        0x2590 - n
                    );
                }
            }
        }
    }
}

/// Separated quadrants and sextants keep a gap at every edge of the cell,
/// however small, so neighbouring mosaics stay apart.
#[test]
fn separated_mosaics_keep_their_gaps() {
    for width in 1..=12 {
        for height in 1..=24 {
            let metrics = metrics(width, height, 1);
            for codepoint in (0x1cc21..=0x1cc2f).chain(0x1ce51..=0x1ce8f) {
                let alpha = cell_alpha(codepoint, metrics);
                let edge = |index: usize| {
                    let (x, y) = (index as u32 % width, index as u32 / width);
                    x == 0 || y == 0 || x == width - 1 || y == height - 1
                };
                assert!(
                    alpha
                        .iter()
                        .enumerate()
                        .all(|(index, alpha)| *alpha == 0 || !edge(index)),
                    "U+{codepoint:04X} at {width}x{height}"
                );
            }
        }
    }
}

/// The scene draws `solid_block` rectangles as solid quads instead of the
/// sprite: they must cover exactly the pixels the sprite fills, and exist
/// only for blocks the sprite draws as one opaque rectangle.
#[test]
fn solid_blocks_are_exactly_the_single_rectangle_sprites() {
    for (width, height) in [(9, 17), (10, 20), (11, 21)] {
        let metrics = Metrics {
            cell_width: width,
            cell_height: height,
            box_thickness: 1,
        };
        for codepoint in 0x2580..=0x259f {
            let sprite = draw(codepoint, metrics).expect("block element");
            let inked = |x: i32, y: i32| {
                let (x, y) = (x - sprite.offset.x, y - sprite.offset.y);
                x >= 0
                    && y >= 0
                    && (x as u32) < sprite.size.x
                    && (y as u32) < sprite.size.y
                    && sprite.alpha[(y as u32 * sprite.size.x + x as u32) as usize] > 0
            };
            let opaque = sprite
                .alpha
                .iter()
                .all(|alpha| *alpha == 0 || *alpha == 255);
            match solid_block(codepoint, metrics) {
                Some([x0, y0, x1, y1]) => {
                    for y in -(height as i32)..2 * height as i32 {
                        for x in -(width as i32)..2 * width as i32 {
                            let inside = x >= x0 && x < x1 && y >= y0 && y < y1;
                            assert_eq!(inked(x, y), inside, "U+{codepoint:04X} at ({x},{y})");
                        }
                    }
                    assert!(opaque, "U+{codepoint:04X}");
                }
                // Shades are dithered; combined quadrants are unions.
                None => assert!(
                    matches!(codepoint, 0x2591..=0x2593 | 0x2599..=0x259c | 0x259e | 0x259f),
                    "U+{codepoint:04X}"
                ),
            }
        }
    }
}

/// The inked pixels of `codepoint` drawn in one `width` × `height` cell.
fn ink(codepoint: u32, width: u32, height: u32) -> Vec<bool> {
    let metrics = Metrics {
        cell_width: width,
        cell_height: height,
        box_thickness: 1,
    };
    let sprite = draw(codepoint, metrics).expect("shade");
    assert!(
        sprite
            .alpha
            .iter()
            .all(|alpha| *alpha == 0 || *alpha == 255),
        "U+{codepoint:04X} dots are opaque"
    );
    let mut ink = vec![false; (width * height) as usize];
    for y in 0..sprite.size.y {
        for x in 0..sprite.size.x {
            let cell = sprite.offset + IVec2::new(x as i32, y as i32);
            assert!(
                cell.x >= 0 && cell.y >= 0,
                "U+{codepoint:04X} stays in the cell"
            );
            assert!((cell.x as u32) < width && (cell.y as u32) < height);
            ink[(cell.y as u32 * width + cell.x as u32) as usize] =
                sprite.alpha[(y * sprite.size.x + x) as usize] == 255;
        }
    }
    ink
}

const SHADE_CELLS: [(u32, u32); 6] = [(8, 16), (9, 17), (11, 21), (14, 31), (18, 36), (28, 62)];

/// Cells with fewer pixels than the shades have dots, along either axis.
const SMALL_CELLS: [(u32, u32); 6] = [(2, 4), (3, 7), (4, 8), (5, 10), (7, 15), (8, 17)];

#[test]
fn shades_are_opaque_dots_at_their_density() {
    for (width, height) in SHADE_CELLS.into_iter().chain([(2, 4), (4, 8)]) {
        for (codepoint, density) in [(0x2591, 0.25), (0x2592, 0.5), (0x2593, 0.75)] {
            let ink = ink(codepoint, width, height);
            let inked = ink.iter().filter(|inked| **inked).count() as f64 / ink.len() as f64;
            assert!(
                (inked - density).abs() <= 0.06,
                "U+{codepoint:04X} at {width}x{height}: {inked:.3} inked, expected {density}"
            );
        }
        // Light and dark shades are each other's negative.
        let light = ink(0x2591, width, height);
        let dark = ink(0x2593, width, height);
        assert!(
            light.iter().zip(&dark).all(|(l, d)| l != d),
            "{width}x{height}"
        );
    }
}

/// Half-scale 4x8 cells still draw `▒` with coverage strictly between `░` and `▓`.
#[test]
fn shades_are_visible_and_ordered_in_narrow_cells() {
    let metrics = metrics(4, 8, 1);
    let coverage = |codepoint| -> u32 {
        cell_alpha(codepoint, metrics)
            .into_iter()
            .map(u32::from)
            .sum()
    };
    let [light, medium, dark] = [0x2591, 0x2592, 0x2593].map(coverage);
    let full = metrics.cell_width * metrics.cell_height * 255;
    assert!(
        medium > 0,
        "U+2592 drew no ink in {}x{} cell (light={light}, medium={medium}, dark={dark})",
        metrics.cell_width,
        metrics.cell_height
    );
    assert!(
        0 < light && light < medium && medium < dark && dark < full,
        "shades in {}x{} cell must increase from light to dark (light={light}, medium={medium}, dark={dark}, full={full})",
        metrics.cell_width,
        metrics.cell_height
    );
}

/// Every pattern period fits the cell a whole number of times, so the
/// checkerboard keeps alternating across the edges between cells.
#[test]
fn shades_tile_across_cells() {
    for (width, height) in SHADE_CELLS.into_iter().chain(SMALL_CELLS) {
        let ink = ink(0x2592, width, height);
        let at = |x: u32, y: u32| ink[(y * width + x) as usize];
        for y in 0..height {
            assert_ne!(at(width - 1, y), at(0, y), "{width}x{height} row {y}");
        }
        for x in 0..width {
            assert_ne!(at(x, height - 1), at(x, 0), "{width}x{height} column {x}");
        }
    }
}

/// The legacy-computing medium shades are parts of `▒`, dot for dot.
#[test]
fn legacy_medium_shades_match_the_medium_shade() {
    for (width, height) in SHADE_CELLS {
        let medium = ink(0x2592, width, height);
        // Halves round as `block` rounds them.
        let half = |size: u32| (f64::from(size) / 2.0).round() as u32;
        let (half_width, half_height) = (half(width), half(height));
        for (codepoint, inside) in [
            (
                0x1fb8c,
                Box::new(move |x: u32, _| x < half_width) as Box<dyn Fn(u32, u32) -> bool>,
            ),
            (0x1fb8d, Box::new(move |x: u32, _| x >= width - half_width)),
            (0x1fb8e, Box::new(move |_, y: u32| y < half_height)),
            (
                0x1fb8f,
                Box::new(move |_, y: u32| y >= height - half_height),
            ),
            (0x1fb90, Box::new(|_, _| true)),
        ] {
            let ink = ink(codepoint, width, height);
            for y in 0..height {
                for x in 0..width {
                    let index = (y * width + x) as usize;
                    let expected = inside(x, y) && medium[index];
                    assert_eq!(
                        ink[index], expected,
                        "U+{codepoint:04X} at ({x},{y}) in {width}x{height}"
                    );
                }
            }
        }
    }
}

/// Which of the cell's four corner pixels hold ink, clockwise from the top
/// left.
fn inked_corners(codepoint: u32, metrics: Metrics) -> [bool; 4] {
    let (width, height) = (metrics.cell_width as usize, metrics.cell_height as usize);
    let cell = cell_alpha(codepoint, metrics);
    let corners = [0, width - 1, width * height - 1, width * (height - 1)];
    corners.map(|index| cell[index] > 0)
}

#[test]
fn corner_blocks_and_diagonals_point_their_own_way() {
    for metrics in [metrics(8, 16, 1), metrics(13, 25, 2), metrics(20, 9, 1)] {
        // An edge with an end leaves only the opposite corner blank.
        assert_eq!(inked_corners(0x1fb7c, metrics), [true, false, true, true]);
        assert_eq!(inked_corners(0x1fb7d, metrics), [true, true, false, true]);
        assert_eq!(inked_corners(0x1fb7e, metrics), [true, true, true, false]);
        assert_eq!(inked_corners(0x1fb7f, metrics), [false, true, true, true]);
        // `╱` and `╲` run between opposite corners, and `╳` is both.
        assert_eq!(inked_corners(0x2571, metrics), [false, true, false, true]);
        assert_eq!(inked_corners(0x2572, metrics), [true, false, true, false]);
        assert_eq!(inked_corners(0x2573, metrics), [true; 4]);
    }
}

#[test]
fn fades_are_opaque_where_they_connect_and_reverse_each_other() {
    for (width, height, thickness) in [(8, 16, 1), (13, 25, 2), (9, 1, 1), (1, 7, 1), (1, 1, 1)] {
        let metrics = metrics(width, height, thickness);
        // The alphas along each line across the cell, from the top or left.
        let profiles = |codepoint, vertical| -> Vec<Vec<u8>> {
            let cell = cell_alpha(codepoint, metrics);
            let (length, across) = if vertical {
                (height, width)
            } else {
                (width, height)
            };
            let line = |offset| -> Vec<u8> {
                let at = |along| {
                    if vertical {
                        (offset, along)
                    } else {
                        (along, offset)
                    }
                };
                (0..length)
                    .map(at)
                    .map(|(x, y)| cell[(y * width + x) as usize])
                    .collect()
            };
            (0..across).map(line).collect()
        };
        // Towards the top and the bottom, then the left and the right.
        for (start, end, vertical) in [(0xf5d5, 0xf5d4, true), (0xf5d3, 0xf5d2, false)] {
            let lines = profiles(start, vertical);
            let side = (lines.len() as u32).saturating_sub(thickness) / 2;
            let band = side as usize..(side + thickness) as usize;
            let fading = lines[band.start].clone();
            let label = format!("U+{start:04X} at {width}x{height}: {fading:?}");
            // An even ramp from transparent to opaque where it connects.
            let steps = fading.len().saturating_sub(1);
            for (along, &alpha) in fading.iter().enumerate() {
                let even = if steps == 0 {
                    255.0
                } else {
                    255.0 * along as f64 / steps as f64
                };
                assert!(
                    (f64::from(alpha) - even).abs() <= 1.0,
                    "{along}: {alpha} vs {even}: {label}"
                );
            }
            assert_eq!(
                fading.last(),
                Some(&255),
                "opaque where it connects: {label}"
            );
            if steps > 0 {
                assert_eq!(fading[0], 0, "{label}");
            }
            // The whole stroke width carries it, and nothing beside it.
            for (offset, line) in lines.iter().enumerate() {
                if band.contains(&offset) {
                    assert_eq!(line, &fading, "line {offset}: {label}");
                } else {
                    assert!(line.iter().all(|&alpha| alpha == 0), "{offset}: {label}");
                }
            }
            let mut reversed = profiles(end, vertical);
            reversed.iter_mut().for_each(|line| line.reverse());
            assert_eq!(lines, reversed, "{label}");
        }
    }
}

/// Each quarter-ellipse cubic runs from the top center down to its side, or
/// from its side down to the bottom center, so the four quarters share ends.
#[test]
fn ellipse_pieces_trace_their_quarter_in_order() {
    use bevy::math::DVec2;
    use legacy::ellipse_piece;
    // Odd, non-square cells; the piece spans 2 x 2 cells, drawn from the
    // cell one right and two down.
    let (metrics, piece) = (metrics(9, 17, 3), (1.0, 2.0, 2.0, 2.0));
    let (w, h, ht) = (18.0, 34.0, 1.5);
    let c = (std::f64::consts::SQRT_2 - 1.0) * 4.0 / 3.0;
    let (cw, ch) = (c * w, c * h);
    let p = |x: f64, y: f64| DVec2::new(x - 9.0, y - 34.0);
    let top = |side, shoulder| [p(w, ht), p(shoulder, ht), p(side, h - ch), p(side, h)];
    let bottom = |side, shoulder| {
        let end = 2.0 * h - ht;
        [p(side, h), p(side, h + ch), p(shoulder, end), p(w, end)]
    };
    let (left, right) = (ht, 2.0 * w - ht);
    let [top_left, top_right, bottom_left, bottom_right] = [
        (Corner::TopLeft, top(left, w - cw)),
        (Corner::TopRight, top(right, w + cw)),
        (Corner::BottomLeft, bottom(left, w - cw)),
        (Corner::BottomRight, bottom(right, w + cw)),
    ]
    .map(|(corner, expected)| {
        let points = ellipse_piece(metrics, piece, corner);
        assert_eq!(points, expected, "{corner:?}");
        points
    });
    // The quarters meet end to end, with matching tangents.
    assert_eq!(top_left[0], top_right[0]);
    assert_eq!(top_left[3], bottom_left[0]);
    assert_eq!(top_right[3], bottom_right[0]);
    assert_eq!(bottom_left[3], bottom_right[3]);
    assert_eq!([top_left[2].x, bottom_left[1].x], [top_left[3].x; 2]);
    assert_eq!([top_right[2].x, bottom_right[1].x], [top_right[3].x; 2]);
}

#[test]
fn checkerboards_keep_alternating_across_stacked_cells() {
    for (width, height) in SMALL_CELLS.into_iter().chain([(10, 22), (11, 20)]) {
        for codepoint in [0x1fb95, 0x1fb96] {
            let ink = ink(codepoint, width, height);
            for x in 0..width {
                assert_ne!(
                    ink[((height - 1) * width + x) as usize],
                    ink[x as usize],
                    "{width}x{height} column {x}"
                );
            }
        }
    }
}

/// The two checkerboards are each other's negative, even in a cell too
/// shallow for a whole checker row.
#[test]
fn checkerboards_are_complementary_in_shallow_cells() {
    for (width, height) in [(40, 4), (9, 17), (8, 2)] {
        let metrics = metrics(width, height, 1);
        let [even, odd] = [0x1fb95, 0x1fb96].map(|codepoint| cell_alpha(codepoint, metrics));
        let label = format!("{width}x{height}");
        assert!(even.iter().any(|alpha| *alpha > 0), "{label}");
        assert!(odd.iter().any(|alpha| *alpha > 0), "{label}");
        assert!(
            even.iter().zip(&odd).all(|(e, o)| (*e > 0) != (*o > 0)),
            "{label}"
        );
    }
}

/// So they are in a cell too narrow for a whole checker column.
#[test]
fn checkerboards_are_complementary_in_narrow_cells() {
    let metrics = metrics(2, 4, 1);
    let [even, odd] = [0x1fb95, 0x1fb96].map(|codepoint| cell_alpha(codepoint, metrics));
    let inked = |cell: &[u8]| cell.iter().filter(|alpha| **alpha > 0).count();
    assert!(
        inked(&even) > 0 && inked(&odd) > 0,
        "inked pixels of 8: {} and {}",
        inked(&even),
        inked(&odd)
    );
    assert!(even.iter().zip(&odd).all(|(e, o)| (*e > 0) != (*o > 0)));
}

/// The unallocated U+1FB93 between two sprites is left to the font.
#[test]
fn the_unallocated_legacy_codepoint_is_not_a_sprite() {
    assert!(is_sprite(0x1fb92) && is_sprite(0x1fb94));
    assert!(!is_sprite(0x1fb93));
    assert_eq!(sprite_codepoint("\u{1fb92}"), Some(0x1fb92));
    assert_eq!(sprite_codepoint("\u{1fb94}"), Some(0x1fb94));
    assert_eq!(sprite_codepoint("\u{1fb93}"), None);
    assert_eq!(sprite_codepoint("\u{1fb92}\u{1fb94}"), None);
    assert!(draw(0x1fb93, metrics(9, 17, 1)).is_none());
}

#[test]
fn sprites_without_a_line_thickness_draw_nothing() {
    // Hatching divides its cell by the thickness.
    for codepoint in [0x1fb98, 0x1fb99, 0x2500] {
        assert!(draw(codepoint, metrics(8, 16, 0)).is_none());
    }
}

#[test]
fn branch_glyphs_draw_their_own_lines_and_arcs() {
    // A 12x24 cell's light center lines are column 5 and row 11. Off them,
    // only the quadrants of a glyph's arcs hold ink; the edges it reaches
    // are those of its lines and arcs.
    let metrics = metrics(12, 24, 1);
    let (tl, tr, bl, br) = (1, 2, 4, 8);
    let (across, down) = (16, 32);
    for (codepoint, marks) in [
        (0xf5d0, across),
        (0xf5d1, down),
        (0xf5d6, br),
        (0xf5d7, bl),
        (0xf5d8, tr),
        (0xf5d9, tl),
        (0xf5da, down | tr),
        (0xf5db, down | br),
        (0xf5dc, tr | br),
        (0xf5dd, down | tl),
        (0xf5de, down | bl),
        (0xf5df, tl | bl),
        (0xf5e0, across | bl),
        (0xf5e1, across | br),
        (0xf5e2, bl | br),
        (0xf5e3, across | tl),
        (0xf5e4, across | tr),
        (0xf5e5, tl | tr),
        (0xf5e6, down | tl | tr),
        (0xf5e7, down | bl | br),
        (0xf5e8, across | tl | bl),
        (0xf5e9, across | tr | br),
        (0xf5ea, down | tl | br),
        (0xf5eb, down | tr | bl),
        (0xf5ec, across | tl | br),
        (0xf5ed, across | tr | bl),
    ] {
        let cell = cell_alpha(codepoint, metrics);
        let inked = |x: usize, y: usize| cell[y * 12 + x] > 0;
        let mut corners = 0;
        for (x, y) in (0..24).flat_map(|y| (0..12).map(move |x| (x, y))) {
            if inked(x, y) && x != 5 && y != 11 {
                corners |= match (x < 5, y < 11) {
                    (true, true) => tl,
                    (false, true) => tr,
                    (true, false) => bl,
                    (false, false) => br,
                };
            }
        }
        let edges = [inked(5, 0), inked(11, 11), inked(5, 23), inked(0, 11)];
        let has = |mark| marks & mark != 0;
        let expected = [
            has(down) || has(tl) || has(tr),
            has(across) || has(tr) || has(br),
            has(down) || has(bl) || has(br),
            has(across) || has(tl) || has(bl),
        ];
        let label = format!("U+{codepoint:04X}");
        assert_eq!(corners, marks & 15, "{label}");
        assert_eq!(edges, expected, "{label}");
    }
    // Pixels cannot tell the order marks are painted in: the recipes paint
    // the line after the arc in some glyphs and before it in others.
    for (codepoint, order) in [
        (0xf5e0, ["BottomLeft", "Horizontal"]),
        (0xf5e1, ["BottomRight", "Horizontal"]),
        (0xf5e3, ["TopLeft", "Horizontal"]),
        (0xf5e4, ["TopRight", "Horizontal"]),
        (0xf5da, ["Vertical", "TopRight"]),
        (0xf5de, ["Vertical", "BottomLeft"]),
    ] {
        draw(codepoint, metrics);
        let painted = shapes::BRANCH_MARKS.take();
        assert_eq!(painted, order, "U+{codepoint:04X}");
    }
    draw(0xf5e8, metrics);
    let painted = shapes::BRANCH_MARKS.take();
    assert_eq!(painted, ["Horizontal", "BottomLeft", "TopLeft"]);
}

#[test]
fn arc_centerlines_join_without_reversing() {
    use Corner::{BottomLeft, BottomRight, TopLeft, TopRight};
    for (w, h, t) in [(8, 16, 1), (16, 8, 1), (11, 21, 2), (1, 5, 3)] {
        let m = metrics(w, h, t);
        let (center, radius) = m.line_circle();
        assert!(radius >= 0.0);
        let size = DVec2::new(f64::from(w), f64::from(h));
        let band_center = |side: u32| {
            let start = side.saturating_sub(t) / 2;
            f64::from(start + (start + t).min(side)) / 2.0
        };
        assert_eq!(center, DVec2::new(band_center(w), band_center(h)));
        for (corner, right, bottom) in [
            (TopLeft, false, false),
            (TopRight, true, false),
            (BottomLeft, false, true),
            (BottomRight, true, true),
        ] {
            let points = box_drawing::arc_points(m, corner);
            let [start, a, c1, c2, b, end] = points;
            assert!(
                points
                    .iter()
                    .all(|p| p.cmpge(DVec2::ZERO).all() && p.cmple(size).all()),
                "{m:?} {corner:?}"
            );
            assert_eq!(
                start,
                DVec2::new(center.x, if bottom { size.y } else { 0.0 })
            );
            assert_eq!(end, DVec2::new(if right { size.x } else { 0.0 }, center.y));
            assert_eq!(a.x, start.x);
            assert_eq!(c1.x, a.x);
            assert_eq!(b.y, end.y);
            assert_eq!(c2.y, b.y);
            assert_eq!(a.distance(center), radius);
            assert_eq!(b.distance(center), radius);
            assert!((a - start).dot(c1 - a) >= 0.0);
            assert!((end - b).dot(b - c2) >= 0.0);
        }
    }
}

#[test]
fn branch_node_pairs_reach_their_edges_with_rounded_arms() {
    for m in [metrics(13, 27, 3), metrics(28, 14, 2)] {
        let (center, r) = m.line_circle();
        let t = m.box_thickness as i32;
        let (w, h) = (m.cell_width as i32, m.cell_height as i32);
        let (x, y) = ((w - t) / 2, (h - t) / 2);
        let near = |c: f64| (c - r + f64::from(t) / 2.0).ceil() as i32;
        let far = |c: f64| (c + r - f64::from(t) / 2.0).floor() as i32;
        let arms = [
            [x, 0, x + t, near(center.y)],
            [far(center.x), y, w, y + t],
            [x, far(center.y), x + t, h],
            [0, y, near(center.x), y + t],
        ];
        assert_eq!(
            shapes::node_arms(m, center, r),
            arms,
            "rounded arm bounds at {m:?}"
        );
        for (pair, edges) in [
            "", "r", "l", "rl", "d", "u", "ud", "rd", "dl", "ur", "ul", "urd", "udl", "rdl", "url",
            "urdl",
        ]
        .into_iter()
        .enumerate()
        {
            for outlined in [false, true] {
                let mut expected = Canvas::new(m.cell_width, m.cell_height);
                for (edge, [x0, y0, x1, y1]) in ['u', 'r', 'd', 'l'].into_iter().zip(arms) {
                    if edges.contains(edge) {
                        expected.box_(x0, y0, x1, y1, Shade::On);
                    }
                }
                expected.circle(center, r, outlined.then_some(f64::from(t)));
                let codepoint = 0xf5ee + 2 * pair as u32 + u32::from(outlined);
                assert!(
                    draw(codepoint, m) == expected.finish(),
                    "node {edges:?}, outlined={outlined}, {m:?}"
                );
            }
        }
    }
}

#[test]
fn polyline_fill_closes_but_stroke_honors_open_ends() {
    use canvas::Path;
    let render = |points: &[DVec2], closed, fill| {
        let path = Path::polyline(points.iter().copied(), closed);
        let mut canvas = Canvas::new(12, 12);
        if fill {
            canvas.fill_path(&path, Shade::On);
        } else {
            canvas.stroke_path(&path, 2.0, Shade::On);
        }
        canvas.finish()
    };
    let points = [
        DVec2::new(2.0, 2.0),
        DVec2::new(9.0, 6.0),
        DVec2::new(2.0, 10.0),
    ];
    for closed in [false, true] {
        for fill in [false, true] {
            assert!(render(&[], closed, fill).is_none());
            assert!(render(&points[..1], closed, fill).is_none());
        }
    }
    assert!(render(&points, false, true) == render(&points, true, true));
    let open = render(&points, false, false).unwrap();
    let closed = render(&points, true, false).unwrap();
    let at = |s: canvas::Sprite, p: IVec2| {
        let at = p - s.offset;
        s.alpha[(at.y as u32 * s.size.x + at.x as u32) as usize]
    };
    assert_eq!(
        at(open, IVec2::new(2, 6)),
        0,
        "open stroke has no closing side"
    );
    assert!(
        at(closed, IVec2::new(2, 6)) > 0,
        "closed stroke has a closing side"
    );
}

#[test]
fn powerline_mirrors_include_the_canvas_padding() {
    for m in [metrics(11, 21, 2), metrics(16, 9, 3), metrics(1, 5, 1)] {
        for (original, mirror) in [
            (0xe0b1, 0xe0b3),
            (0xe0b4, 0xe0b6),
            (0xe0b5, 0xe0b7),
            (0xe0d2, 0xe0d4),
        ] {
            let expected = draw(original, m).map(|mut sprite| {
                sprite.offset.x = m.cell_width as i32 - sprite.offset.x - sprite.size.x as i32;
                for row in sprite.alpha.chunks_exact_mut(sprite.size.x as usize) {
                    row.reverse();
                }
                sprite
            });
            assert!(draw(mirror, m) == expected, "U+{mirror:X} at {m:?}");
        }
    }
    let m = metrics(16, 16, 2);
    for codepoint in [0xe0d2, 0xe0d4] {
        let alpha = cell_alpha(codepoint, m);
        assert!(alpha[7 * 16..9 * 16].iter().all(|a| *a == 0));
        assert!(alpha[..7 * 16].iter().any(|a| *a > 0));
        assert!(alpha[9 * 16..].iter().any(|a| *a > 0));
    }
}

#[test]
fn powerline_caps_end_on_their_horizontal_tangents() {
    use canvas::Path;
    for m in [metrics(10, 18, 2), metrics(5, 13, 1), metrics(13, 7, 2)] {
        let (w, h) = m.size();
        let r = w.min(h / 2.0);
        let k = r * (std::f64::consts::SQRT_2 - 1.0) * 4.0 / 3.0;
        for codepoint in [0xe0b4, 0xe0b5] {
            let mut reference = Canvas::new(m.cell_width, m.cell_height);
            let mut path = Path::default();
            // The first and last cubic controls share the endpoints' y,
            // giving horizontal tangents; the shoulder controls are vertical.
            path.move_to(0.0, 0.0);
            if codepoint == 0xe0b4 {
                path.curve_to(k, 0.0, r, r - k, r, r)
                    .line_to(r, h - r)
                    .curve_to(r, h - r + k, k, h, 0.0, h);
                reference.fill_path(path.close(), Shade::On);
            } else {
                path.line_to(1.0, 0.0)
                    .curve_to(k, 0.0, r, r - k, r, r)
                    .line_to(r, h - r)
                    .curve_to(r, h - r + k, k, h, 1.0, h)
                    .line_to(0.0, h);
                reference.inner_stroke_path(&path, f64::from(m.box_thickness), Shade::On);
            }
            assert!(
                draw(codepoint, m) == reference.finish(),
                "U+{codepoint:X} at {m:?}"
            );
        }
    }
}

#[test]
fn braille_dots_form_a_bounded_grid_in_unicode_order() {
    for (w, h) in [(1, 3), (2, 4), (8, 10), (11, 21), (13, 40), (20, 17)] {
        let m = metrics(w, h, 1);
        let dots = std::array::from_fn::<_, 8, _>(|i| draw(0x2800 | 1 << i, m));
        if w < 2 || h < 4 {
            assert!(dots.iter().all(Option::is_none));
            continue;
        }
        let dots = dots.map(Option::unwrap);
        let size = dots[0].size;
        let origin = dots[0].offset;
        let dx = dots[3].offset.x - origin.x;
        let dy = dots[1].offset.y - origin.y;
        assert_eq!(size.x, size.y);
        assert!(dx >= size.x as i32 && dy >= size.y as i32);
        for (dot, (col, row)) in dots.iter().zip([
            (0, 0),
            (0, 1),
            (0, 2),
            (1, 0),
            (1, 1),
            (1, 2),
            (0, 3),
            (1, 3),
        ]) {
            assert_eq!(dot.size, size);
            assert_eq!(dot.offset, origin + IVec2::new(dx * col, dy * row));
            assert!(dot.offset.cmpge(IVec2::ZERO).all());
            assert!(
                (dot.offset + size.as_ivec2())
                    .cmple(IVec2::new(w as i32, h as i32))
                    .all(),
                "dot exceeds cell at {m:?}"
            );
        }
    }
}

#[test]
fn legacy_circles_use_their_own_centers_and_fill_styles() {
    let m = metrics(18, 25, 2);
    let (w, h) = m.size();
    let point = DVec2::new;
    let sides = [
        point(w / 2.0, 0.0),
        point(w, h / 2.0),
        point(w / 2.0, h),
        point(0.0, h / 2.0),
    ];
    let corners = [point(w, 0.0), point(0.0, h), point(w, h), point(0.0, 0.0)];
    let check = |codepoint, centers: &[DVec2], stroke| {
        let mut expected = Canvas::new(m.cell_width, m.cell_height);
        expected.clip_to_cell();
        for &center in centers {
            expected.circle(center, w.min(h) / 2.0, stroke);
        }
        assert!(
            draw(codepoint, m) == expected.finish(),
            "U+{codepoint:X} at {m:?}"
        );
    };
    let outline = Some(f64::from(m.box_thickness));
    for (i, center) in sides.into_iter().enumerate() {
        check(0x1fbe0 + i as u32, &[center], outline);
        check(0x1fbe8 + i as u32, &[center], None);
    }
    for (i, center) in corners.into_iter().enumerate() {
        check(0x1fbec + i as u32, &[center], None);
    }
    check(0x1ce00, &[sides[3], sides[1]], outline);
    check(0x1ce01, &[sides[0], sides[2]], outline);
}

#[test]
fn legacy_blocks_and_box_corner_bars_align_to_their_edges() {
    let (w, h, t) = (18, 25, 2);
    let m = metrics(w, h, t);
    // Blocks round their size first, then align the trimmed opaque rectangle.
    let (bw, bh) = (w / 2, h.div_ceil(2));
    for (i, (left, top)) in [
        ((w - bw) / 2, 0),
        ((w - bw) / 2, h - bh),
        (0, (h - bh) / 2),
        (w - bw, (h - bh) / 2),
    ]
    .into_iter()
    .enumerate()
    {
        let sprite = draw(0x1fbe4 + i as u32, m).expect("block sprite");
        assert_eq!(
            (sprite.offset, sprite.size),
            (IVec2::new(left as i32, top as i32), UVec2::new(bw, bh)),
            "U+{:X}",
            0x1fbe4 + i as u32
        );
        assert!(sprite.alpha.iter().all(|&a| a == 255));
    }
    let check_bars = |codepoint, bars: &[(i32, i32, i32, i32)]| {
        let mut expected = Canvas::new(w, h);
        for &(x0, y0, x1, y1) in bars {
            expected.box_(x0, y0, x1, y1, Shade::On);
        }
        assert!(draw(codepoint, m) == expected.finish(), "U+{codepoint:X}");
    };
    let (wi, hi, ti) = (w as i32, h as i32, t as i32);
    let mid = (hi - ti) / 2;
    let half = hi / 2;
    check_bars(0x1cc1b, &[(0, mid, wi, mid + ti), (wi - ti, 0, wi, half)]);
    check_bars(0x1cc1c, &[(0, mid, wi, mid + ti), (wi - ti, half, wi, hi)]);
    check_bars(0x1cc1d, &[(0, 0, wi, ti), (0, 0, ti, half)]);
    check_bars(0x1cc1e, &[(0, hi - ti, wi, hi), (0, half, ti, hi)]);
}

#[test]
fn separated_grid_preserves_row_order_and_shares_outer_gaps() {
    for rows in [2_i32, 3] {
        let base = if rows == 2 { 0x1cc20 } else { 0x1ce50 };
        for w in [1_i32, 9, 28] {
            for h in 1_i32..=26 {
                let m = metrics(w as u32, h as u32, 1);
                let gap = (w / 12).max(1);
                let rects: Vec<_> =
                    legacy::separated_grid(base + (1 << (2 * rows)) - 1, m).collect();
                let usable = h - 2 * gap * rows - if rows == 2 { h % 2 } else { 2 * (h % 3 / 2) };
                let outer_height = (f64::from(usable) / f64::from(rows)).floor() as i32;
                for (bit, &[x0, y0, x1, y1]) in rects.iter().enumerate() {
                    let codepoint = base + (1 << bit);
                    assert_eq!(
                        legacy::separated_grid(codepoint, m).collect::<Vec<_>>(),
                        vec![[x0, y0, x1, y1]]
                    );
                    if bit % 2 == 0 {
                        assert_eq!(x0, gap);
                    } else {
                        assert_eq!(x1, w - gap);
                    }
                    let row = bit as i32 / 2;
                    if row == 0 {
                        assert_eq!(y0, gap);
                    }
                    if row == rows - 1 {
                        assert_eq!(y1, h - gap);
                    }
                    assert_eq!(
                        y1 - y0,
                        if rows == 3 && row == 1 {
                            usable - 2 * outer_height
                        } else {
                            outer_height
                        },
                        "row {row}, {m:?}"
                    );
                    let sprite = draw(codepoint, m);
                    if x1 <= x0 || y1 <= y0 {
                        assert!(sprite.is_none(), "reversed bounds must not draw");
                    } else {
                        let sprite = sprite.unwrap();
                        assert_eq!(sprite.offset, IVec2::new(x0, y0));
                        assert_eq!(sprite.size, UVec2::new((x1 - x0) as u32, (y1 - y0) as u32));
                    }
                }
                assert_eq!(rects.len(), 2 * rows as usize);
            }
        }
    }
}

#[test]
fn diagonal_hatching_repeats_at_both_cell_edges() {
    for m in [metrics(22, 44, 2), metrics(9, 13, 2), metrics(1, 5, 3)] {
        let (w, h) = m.size();
        for rising in [false, true] {
            let lines: Vec<_> = legacy::hatch_lines(m, rising).collect();
            let count = (lines.len() - 1) / 2;
            let period = lines[1].0.x - lines[0].0.x;
            let equal = |a: f64, b: f64| (a - b).abs() <= 1e-10;
            assert!(equal(period * count as f64, w), "{m:?}, rising={rising}");
            for ((top, bottom), (next_top, next_bottom)) in lines.iter().zip(lines.iter().skip(1)) {
                assert!(equal(next_top.x - top.x, period));
                assert!(equal(next_bottom.x - bottom.x, period));
                assert!(equal(bottom.x - top.x, if rising { -w } else { w }));
                assert_eq!((top.y, bottom.y), (0.0, h));
            }
        }
    }
}
