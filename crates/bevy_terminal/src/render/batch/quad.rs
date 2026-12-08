//! GPU quad instances and the only ways to build them.

use super::metrics::snap;
use bevy::prelude::*;

/// Precomputed reciprocal target scale (`2 / width`, `2 / height`) for
/// converting snapped pixel rectangles to clip space without per-quad
/// divisions.
#[derive(Clone, Copy, Debug)]
pub(super) struct ClipScale {
    inv: Vec2,
}

impl ClipScale {
    #[inline]
    pub(super) fn new(target: Vec2) -> Self {
        Self {
            inv: Vec2::new(2.0 / target.x, 2.0 / target.y),
        }
    }

    #[inline]
    fn clip(self, geometry: Rect) -> [f32; 4] {
        let left = snap(geometry.min.x);
        let top = snap(geometry.min.y);
        let right = snap(geometry.max.x).max(left);
        let bottom = snap(geometry.max.y).max(top);
        [
            left.mul_add(self.inv.x, -1.0),
            1.0 - top * self.inv.y,
            right.mul_add(self.inv.x, -1.0),
            1.0 - bottom * self.inv.y,
        ]
    }
}

/// One quad as the shader reads it (`batch.wgsl`'s `VertexInput`): 52
/// tightly packed bytes, uploaded as they are.
///
/// The shader tells quads apart by values no real quad has (a negative `v1`
/// marks a solid quad, a negative alpha a colour glyph, a negative
/// background no correction); [`QuadInstance::solid`] and
/// [`QuadInstance::glyph`] are the only ways to build one, so those
/// encodings stay here.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub(super) struct QuadInstance {
    /// Clip-space `[left, top, right, bottom]`.
    rect: [f32; 4],
    /// Atlas `[u0, v0, u1, v1]`.
    uv: [f32; 4],
    /// Linear colour.
    color: [f32; 4],
    /// Linear luminance of the cell background under a coverage glyph, for
    /// Ghostty's linear-corrected blending.
    background: f32,
}

/// What a glyph quad's texels hold, which decides how it blends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Ink {
    /// Coverage (alpha) in the quad's colour, blended with Ghostty's linear
    /// correction against a background of this linear luminance.
    Coverage { background: f32 },
    /// Colour texels (emoji), drawn as they are.
    Color,
}

impl QuadInstance {
    /// This instance as uploaded: its floats in the shader's order.
    pub(super) const fn floats(&self) -> [f32; 13] {
        let ([r0, r1, r2, r3], [u0, u1, u2, u3], [c0, c1, c2, c3], bg) =
            (self.rect, self.uv, self.color, self.background);
        [r0, r1, r2, r3, u0, u1, u2, u3, c0, c1, c2, c3, bg]
    }

    /// A solid rectangle of `color`, snapped to whole pixels using `scale`.
    #[inline]
    pub(super) fn solid_scaled(
        geometry: Rect,
        color: impl Into<LinearRgba>,
        scale: ClipScale,
    ) -> Self {
        Self {
            rect: scale.clip(geometry),
            uv: [0.0, 0.0, 0.0, -1.0],
            color: color.into().to_f32_array(),
            background: -1.0,
        }
    }

    /// Atlas texels `uv` drawn over `geometry`, snapped to whole pixels using
    /// `scale`.
    #[inline]
    pub(super) fn glyph_scaled(
        geometry: Rect,
        uv: Vec4,
        color: impl Into<LinearRgba>,
        ink: Ink,
        scale: ClipScale,
    ) -> Self {
        let mut color = color.into().to_f32_array();
        let background = match ink {
            Ink::Coverage { background } => background,
            Ink::Color => {
                color[3] = -1.0;
                -1.0
            }
        };
        Self {
            rect: scale.clip(geometry),
            uv: uv.to_array(),
            color,
            background,
        }
    }
}

#[cfg(test)]
impl QuadInstance {
    /// A quad with raw field values, for tests of layout and batching.
    pub(super) fn raw(rect: [f32; 4], uv: [f32; 4], color: [f32; 4], background: f32) -> Self {
        Self {
            rect,
            uv,
            color,
            background,
        }
    }

    pub(super) fn rect(&self) -> [f32; 4] {
        self.rect
    }

    pub(super) fn uv(&self) -> [f32; 4] {
        self.uv
    }

    pub(super) fn color(&self) -> [f32; 4] {
        self.color
    }

    pub(super) fn background(&self) -> f32 {
        self.background
    }

    pub(super) fn is_solid(&self) -> bool {
        self.uv[3] < 0.0
    }

    pub(super) fn is_color(&self) -> bool {
        self.color[3] < 0.0
    }
}
