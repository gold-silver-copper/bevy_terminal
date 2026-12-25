//! Glyph rasterization, shape lookup, and atlas storage.
use super::constraint::{Align, Constraint, GlyphSize, Size};
use super::metrics::{GlyphBox, InkSpan};
use super::sprite::{self, Sprite};
use super::{
    Face, GLYPH_ATLAS_SIZE, GLYPH_FORMAT, RasterMetrics, ShapingFailure, TerminalRenderConfig,
    TerminalStats, TextContext, text_font,
};
use bevy::{
    asset::RenderAssetUsages,
    image::{ImageSampler, ToExtents},
    math::DVec2,
    platform::collections::HashMap,
    prelude::*,
    render::render_resource::TextureDimension,
    text::{
        ComputedTextBlock, LetterSpacing, LineBreak, LineHeight, RemSize, TextBounds, TextElement,
        TextLayoutInfo,
    },
};
use std::borrow::Cow;

// Keep common terminal alphabets hot without retaining every grapheme ever
// displayed. A full cache starts a fresh working set; individually oversized
// runs remain uncached. No per-hit recency bookkeeping is needed.
const MAX_SHAPE_ENTRIES: usize = 4096;
const MAX_SHAPE_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct ShapedRun {
    pub(super) glyphs: Vec<bevy::text::PositionedGlyph>,
    /// Snapped line baseline before terminal placement.
    pub(super) baseline: f32,
    /// Pixel enclosure of the resolved face's typographic ascent/descent.
    pub(super) line_box: GlyphBox,
    /// The line's typographic ascent and descent and its advance.
    pub(super) ascent: f32,
    pub(super) descent: f32,
    pub(super) advance: f32,
    /// The vertical metrics of the face that shaped the run.
    pub(super) face: Option<super::metrics::FaceLineMetrics>,
    /// The degrees to lean the glyphs by when italics were asked of a font
    /// that has none. Bevy rasterizes them upright.
    pub(super) skew: Option<f32>,
}

/// How runs are laid out: the configuration, the physical raster metrics,
/// and the bounds Bevy's text pipeline lays them out in.
#[derive(Clone, Copy)]
pub(super) struct RunLayout<'a> {
    pub(super) config: &'a TerminalRenderConfig,
    pub(super) raster: RasterMetrics,
    pub(super) viewport: Vec2,
}

/// A run to shape: a grapheme cluster in one face, drawn over `columns`
/// cells (which decides how a symbol is constrained).
#[derive(Clone, Copy)]
pub(super) struct Run<'t> {
    pub(super) text: &'t str,
    pub(super) face: Face,
    pub(super) columns: u16,
}

/// What shaping a run needs besides the run: its layout, Bevy's text
/// resources, and the terminal's shape cache, atlas and statistics.
pub(super) struct ShapeContext<'a, 'w> {
    pub(super) layout: RunLayout<'a>,
    pub(super) cx: &'a mut TextContext<'w>,
    pub(super) shapes: &'a mut ShapeCaches,
    pub(super) atlas: &'a mut UnifiedGlyphAtlas,
    pub(super) stats: &'a mut TerminalStats,
}

/// Bevy's text element for a run of `text` in `font` on a `height` line.
pub(super) fn text_element<'a>(text: &'a str, font: &'a TextFont, height: f32) -> TextElement<'a> {
    TextElement::Text {
        text,
        font,
        color: Color::WHITE,
        line_height: LineHeight::Px(height),
        letter_spacing: LetterSpacing::default(),
    }
}

/// Shapes and rasterizes `text` in `face` at the physical metrics; the
/// layout's glyphs are positioned inside a line box `raster.cell_size.y` tall.
/// Once this update has failed nothing more is shaped.
pub(super) fn shape_run(
    text: &str,
    face: Face,
    layout: RunLayout<'_>,
    cx: &mut TextContext<'_>,
) -> Option<ShapedRun> {
    #[cfg(test)]
    let (layout, step) = tests::scripted_shape(cx, layout);
    #[cfg(test)]
    if step == tests::Scripted::NoLine {
        return None;
    }
    if cx.failure.is_some() {
        return None;
    }
    let RunLayout {
        config,
        raster,
        viewport,
    } = layout;
    let font = text_font(&config.font, raster.font_size, face);
    let mut computed = ComputedTextBlock::default();
    let mut layout = TextLayoutInfo::default();
    let element = text_element(text, &font, raster.cell_size.y);
    let shape_result = cx.text_pipeline.update_buffer(
        cx.fonts,
        std::iter::once((Entity::PLACEHOLDER, 0, element)),
        LineBreak::NoWrap,
        Justify::Left,
        TextBounds::UNBOUNDED,
        1.0,
        &mut computed,
        cx.font_cx,
        cx.layout_cx,
        viewport,
        RemSize::default(),
    );
    let shape_result = shape_result
        .map_err(|error| ShapingFailure::Layout {
            font: font.font.clone(),
            error,
        })
        .and_then(|()| {
            cx.text_pipeline
                .update_text_layout_info(
                    &mut layout,
                    cx.font_atlas_set,
                    cx.images,
                    &mut computed,
                    cx.scale_cx,
                    TextBounds::UNBOUNDED,
                    Justify::Left,
                    config.raster.hinting,
                )
                .map_err(|error| ShapingFailure::Rasterization {
                    font: font.font.clone(),
                    error,
                })
        });
    if let Err(failure) = shape_result {
        cx.failure.get_or_insert(failure);
        return None;
    }
    if layout.glyphs.iter().any(|glyph| {
        let bitmap = glyph_rect(glyph);
        !(bitmap.min.is_finite()
            && bitmap.max.is_finite()
            && glyph.atlas_info.rect.min.is_finite()
            && glyph.atlas_info.rect.max.is_finite())
    }) {
        cx.failure
            .get_or_insert_with(|| ShapingFailure::AtlasUnavailable {
                fonts: Box::new(config.font.clone()),
            });
        return None;
    }
    #[cfg(test)]
    if step == tests::Scripted::NoInk {
        layout.glyphs.clear();
    }
    let line = computed.buffer().lines().next()?;
    let metrics = line.metrics();
    let first = line.runs().next();
    let skew = first.as_ref().and_then(|run| run.synthesis().skew());
    let face = first.and_then(|run| {
        let face = run.metrics();
        super::metrics::FaceLineMetrics::new(
            face.ascent,
            face.descent,
            face.leading,
            face.cap_height,
            face.x_height,
            face.underline_size,
        )
    });
    Some(ShapedRun {
        glyphs: layout.glyphs,
        baseline: super::metrics::snap(metrics.baseline),
        line_box: GlyphBox {
            top: (metrics.baseline - metrics.ascent).floor(),
            bottom: (metrics.baseline + metrics.descent).ceil(),
        },
        ascent: metrics.ascent,
        descent: metrics.descent,
        advance: metrics.advance,
        face,
        skew,
    })
}

/// Whether a grapheme starts with a codepoint Ghostty constrains as a symbol:
/// the blocks whose glyphs fonts commonly draw wider than a text advance
/// (arrows, enclosed alphanumerics, miscellaneous symbols, dingbats,
/// pictographs, emoticons, transport and map symbols, private use).
pub(super) fn is_symbol(text: &str) -> bool {
    text.chars().next().is_some_and(|c| {
        matches!(
            u32::from(c),
            0x2190..=0x21ff
                | 0x2460..=0x24ff
                | 0x2600..=0x26ff
                | 0x2700..=0x27bf
                | 0xe000..=0xf8ff
                | 0x1f100..=0x1f1ff
                | 0x1f300..=0x1f5ff
                | 0x1f600..=0x1f64f
                | 0x1f680..=0x1f6ff
                | 0xf0000..=0xffffd
                | 0x100000..=0x10fffd
        )
    })
}

/// Powerline private-use glyphs (U+E0B0–U+E0D7): the only symbols treated as
/// graphics elements here, so the symbol after one may still spread into a
/// blank neighbour (Ghostty's `isSymbol(prev) and !isGraphicsElement(prev)`).
/// Other private-use symbols are not, even those drawn as sprites (the
/// branch drawings from U+F5D0); box drawing, block elements and legacy
/// computing are never symbols.
pub(super) fn is_powerline(text: &str) -> bool {
    text.chars()
        .next()
        .is_some_and(|c| matches!(u32::from(c), 0xe0b0..=0xe0d7))
}

/// Upper bound on further rescales of one constrained run: hinting makes ink
/// extents discontinuous in font size, so a rescaled run is measured again.
const SYMBOL_RESCALES: usize = 2;

/// Complete nontransparent ink of a shaped run, in the run's own pixel
/// coordinates (glyph origins snapped as [`cached_shape`] places them).
/// `None` when the run has no ink or its atlas cannot be read, in which case
/// the symbol is drawn unconstrained.
fn run_ink(run: &ShapedRun, images: &Assets<Image>) -> Option<Rect> {
    let mut bounds: Option<Rect> = None;
    for glyph in &run.glyphs {
        let texels = images.get(glyph.atlas_info.texture).and_then(|image| {
            let rect = texel_rect(glyph.atlas_info.rect, image.size())?;
            Some((rect.width() as usize, texels(image, rect)?))
        });
        let Some((width, pixels)) = texels else {
            debug!("bevy_terminal: glyph atlas unreadable; symbol drawn unconstrained");
            return None;
        };
        let origin = glyph_rect(glyph).min;
        for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] == 0 {
                continue;
            }
            let pixel = origin + Vec2::new((index % width) as f32, (index / width) as f32);
            let pixel = Rect::from_corners(pixel, pixel + Vec2::ONE);
            bounds = Some(bounds.map_or(pixel, |bounds| bounds.union(pixel)));
        }
    }
    bounds
}

#[derive(Clone)]
pub(super) struct CachedGlyph {
    pub(super) texture: AssetId<Image>,
    pub(super) offset: Vec2,
    pub(super) size: Vec2,
    pub(super) uv: Vec4,
    pub(super) alpha_mask: bool,
    /// The bitmap's inked columns.
    pub(super) ink: InkSpan,
}

/// A glyph's texels in one of Bevy's font atlases.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct SourceGlyph {
    pub(super) texture: AssetId<Image>,
    pub(super) rect: URect,
}

/// The texels `rect` samples in a `size` texture: `None` unless its edges
/// are whole texels, in order, inside the texture.
pub(super) fn texel_rect(rect: Rect, size: UVec2) -> Option<URect> {
    let (min, max) = (rect.min.as_dvec2(), rect.max.as_dvec2());
    let whole = |edge: DVec2| edge == edge.round();
    let inside =
        DVec2::ZERO.cmple(min).all() && min.cmple(max).all() && max.cmple(size.as_dvec2()).all();
    (inside && whole(min) && whole(max))
        .then(|| URect::from_corners(min.as_uvec2(), max.as_uvec2()))
}

/// The RGBA8 pixels of `rect` in `image`: `None` unless the CPU holds them,
/// in the glyph format and with every row of `rect` whole.
pub(super) fn texels(image: &Image, rect: URect) -> Option<Vec<u8>> {
    let data = image
        .data
        .as_ref()
        .filter(|_| image.texture_descriptor.format == GLYPH_FORMAT)?;
    if !(rect.min.cmple(rect.max).all() && rect.max.cmple(image.size()).all()) {
        return None;
    }
    // Each row stays inside its own image row, and the final row must fit
    // before allocating.
    let stride = usize::try_from(image.width()).ok()?.checked_mul(4)?;
    let left = usize::try_from(rect.min.x).ok()?.checked_mul(4)?;
    let right = usize::try_from(rect.max.x).ok()?.checked_mul(4)?;
    let height = usize::try_from(rect.height()).ok()?;
    if height == 0 {
        return Some(Vec::new());
    }
    let last_end = usize::try_from(rect.max.y - 1)
        .ok()?
        .checked_mul(stride)?
        .checked_add(right)?;
    if last_end > data.len() {
        return None;
    }
    let mut pixels = Vec::with_capacity((right - left).checked_mul(height)?);
    for y in usize::try_from(rect.min.y).ok()?..usize::try_from(rect.max.y).ok()? {
        let row = y.checked_mul(stride)?;
        pixels.extend_from_slice(data.get(row.checked_add(left)?..row.checked_add(right)?)?);
    }
    Some(pixels)
}

/// The inked columns of `size` RGBA8 `pixels`.
fn alpha_ink(pixels: &[u8], size: UVec2) -> InkSpan {
    InkSpan::of_alpha(size, |x, y| {
        pixels.get((y * size.x as usize + x) * 4 + 3).copied()
    })
}

/// The UV rectangle and inked columns of a glyph drawn straight from Bevy's
/// atlas `image`, for when the terminal's atlas cannot hold it. Without
/// readable CPU pixels every column counts as ink.
fn unatlased(image: &Image, rect: URect) -> (Vec4, InkSpan) {
    let atlas = image.size().as_vec2();
    let (min, max) = (rect.min.as_vec2() / atlas, rect.max.as_vec2() / atlas);
    let ink = texels(image, rect).map_or_else(
        || InkSpan::of_columns((0..rect.width()).map(|_| true)),
        |pixels| alpha_ink(&pixels, rect.size()),
    );
    (Vec4::new(min.x, min.y, max.x, max.y), ink)
}

/// Resamples straight-alpha RGBA8 pixels from `from` to `to` with a box
/// filter (each output pixel averages the source area it covers), in
/// premultiplied form so transparent texels do not darken edges.
pub(super) fn resample(pixels: &[u8], from: UVec2, to: UVec2) -> Vec<u8> {
    // One axis at a time: the weights of each output index over source indices.
    let weights = |from: u32, to: u32| -> Vec<Vec<(usize, f32)>> {
        let step = from as f32 / to as f32;
        (0..to)
            .map(|i| {
                let (start, end) = (i as f32 * step, (i + 1) as f32 * step);
                (start.floor() as u32..(end.ceil() as u32).min(from))
                    .map(|j| {
                        let overlap = (end.min(j as f32 + 1.0) - start.max(j as f32)) / step;
                        (j as usize, overlap)
                    })
                    .collect()
            })
            .collect()
    };
    let (columns, rows) = (weights(from.x, to.x), weights(from.y, to.y));
    let premultiplied: Vec<[f32; 4]> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let a = f32::from(p[3]) / 255.0;
            [
                f32::from(p[0]) * a,
                f32::from(p[1]) * a,
                f32::from(p[2]) * a,
                a,
            ]
        })
        .collect();
    // Adds `pixel` weighted by `weight` to `sum`.
    let add = |sum: &mut [f32; 4], pixel: Option<&[f32; 4]>, weight: f32| {
        for (sum, channel) in sum.iter_mut().zip(pixel.into_iter().flatten()) {
            *sum += channel * weight;
        }
    };
    let mut horizontal = vec![[0.0f32; 4]; (to.x * from.y) as usize];
    let source_rows = premultiplied.chunks(from.x.max(1) as usize);
    for (source, row) in source_rows.zip(horizontal.chunks_mut(to.x.max(1) as usize)) {
        for (out, taps) in row.iter_mut().zip(&columns) {
            for &(j, w) in taps {
                add(out, source.get(j), w);
            }
        }
    }
    let mut result = Vec::with_capacity((to.x * to.y * 4) as usize);
    for taps in &rows {
        for x in 0..to.x as usize {
            let mut sum = [0.0f32; 4];
            for &(j, w) in taps {
                add(&mut sum, horizontal.get(j * to.x as usize + x), w);
            }
            let a = sum[3].clamp(0.0, 1.0);
            let unpremultiply = |v: f32| {
                if a > 0.0 {
                    (v / a).round().clamp(0.0, 255.0) as u8
                } else {
                    0
                }
            };
            result.extend_from_slice(&[
                unpremultiply(sum[0]),
                unpremultiply(sum[1]),
                unpremultiply(sum[2]),
                (a * 255.0).round() as u8,
            ]);
        }
    }
    result
}

/// Leans the coverage of `size` straight-alpha RGBA8 `pixels` right by `slope`
/// about a baseline `rise` rows below their top. Returns the pixels, how many
/// columns left of the original they start, and their width.
fn slant(pixels: &[u8], size: UVec2, rise: i32, slope: f32) -> (Vec<u8>, i32, u32) {
    let shift = |row: u32| (rise as f32 - row as f32 - 0.5) * slope;
    let (top, bottom) = (shift(0), shift(size.y.saturating_sub(1)));
    let left = top.min(bottom).floor() as i32;
    let right = top.max(bottom).ceil() as i32;
    let width = size.x.saturating_add_signed(right - left);
    let row_bytes = size.x.max(1) as usize * 4;
    let mut slanted = Vec::with_capacity(width as usize * size.y as usize * 4);
    for (y, row) in (0..size.y).zip(pixels.chunks(row_bytes)) {
        let alpha = |x: i32| {
            let texel = usize::try_from(x).ok().and_then(|x| row.get(x * 4 + 3));
            texel.copied().map_or(0.0, f32::from)
        };
        for x in 0..width as i32 {
            // Between the two source columns this one falls on.
            let at = (x + left) as f32 - shift(y);
            let (column, part) = (at.floor() as i32, at - at.floor());
            let coverage = alpha(column) * (1.0 - part) + alpha(column + 1) * part;
            slanted.extend_from_slice(&[255, 255, 255, coverage.round() as u8]);
        }
    }
    (slanted, left, width)
}

/// What a unified atlas entry holds: a copy of a Bevy atlas glyph,
/// resampled to a size if one is given (even its own), one slanted about a
/// baseline so many rows below its top, or a procedurally drawn sprite for a
/// cell size.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum AtlasKey {
    Glyph(SourceGlyph, Option<UVec2>),
    Slanted(SourceGlyph, i32),
    Sprite { codepoint: u32, size: UVec2 },
}

/// Pixels added to a terminal's atlas since its last scene, uploaded to
/// the atlas texture before that scene draws.
#[derive(Clone, Debug)]
pub(super) struct AtlasUpload {
    pub(super) origin: UVec2,
    pub(super) size: UVec2,
    pub(super) pixels: Vec<u8>,
}

/// Source of unique atlas identities.
static ATLAS_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A terminal's glyph atlas: a shelf-packed square RGBA8 texture, grown up
/// to `GLYPH_ATLAS_SIZE`² as the terminal's glyphs need, that exists only in
/// the render world. The main world keeps the packing
/// and queues the pixels of new entries; the render world writes just those
/// rectangles, so adding a glyph never re-uploads the atlas and no CPU copy
/// of it is retained.
pub(super) struct UnifiedGlyphAtlas {
    /// Identifies the atlas texture in draw batches.
    pub(super) id: AssetId<Image>,
    /// The texture's width and height.
    pub(super) size: u32,
    /// Each entry's UV rectangle and inked columns.
    pub(super) glyphs: HashMap<AtlasKey, (Vec4, InkSpan)>,
    pub(super) cursor: UVec2,
    pub(super) row_height: u32,
    /// Entries not yet handed to a scene.
    pub(super) uploads: Vec<AtlasUpload>,
    /// Whether an entry the largest atlas could hold did not fit; the sync
    /// that sees it starts the atlas afresh.
    pub(super) overflowed: bool,
    /// Whether the atlas has started afresh at its largest for this update,
    /// so what still has no room must be drawn from elsewhere.
    pub(super) last: bool,
    /// The images that cached runs without room here draw from (Bevy's
    /// atlases, and one per sprite), kept alive as long as those runs.
    pub(super) borrowed: Vec<Handle<Image>>,
    /// Whether no entry has been handed to a scene since the atlas was last
    /// cleared: the next scene's uploads then hold every entry.
    pub(super) fresh: bool,
    /// The atlas contents, `size` texels a row, for tests that inspect drawn
    /// pixels.
    #[cfg(test)]
    pub(super) shadow: Vec<u8>,
}

impl Default for UnifiedGlyphAtlas {
    fn default() -> Self {
        let serial = ATLAS_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            id: AssetId::Uuid {
                uuid: bevy::asset::uuid::Uuid::from_u64_pair(0x6274_6572_6d61_746c, serial),
            },
            size: GLYPH_ATLAS_SIZE / 4,
            glyphs: HashMap::default(),
            cursor: UVec2::splat(1),
            row_height: 0,
            uploads: Vec::new(),
            overflowed: false,
            last: false,
            borrowed: Vec::new(),
            fresh: true,
            #[cfg(test)]
            shadow: Vec::new(),
        }
    }
}

impl UnifiedGlyphAtlas {
    /// Copies a Bevy atlas glyph from its `image` into the atlas, resampled
    /// to `scaled` pixels if given, returning its UV rectangle and inked
    /// columns.
    pub(super) fn cache_glyph(
        &mut self,
        source: SourceGlyph,
        scaled: Option<UVec2>,
        image: &Image,
    ) -> Option<(Vec4, InkSpan)> {
        let size = source.rect.size();
        self.entry(
            AtlasKey::Glyph(source, scaled),
            scaled.unwrap_or(size),
            || {
                let pixels = texels(image, source.rect)?;
                Some(match scaled {
                    Some(scaled) => resample(&pixels, size, scaled),
                    None => pixels,
                })
            },
        )
    }

    /// Copies an upright Bevy atlas glyph from its `image` into the atlas,
    /// leaning right by `skew` degrees about the baseline `rise` rows below
    /// its top. Returns its entry, how many columns left of the upright glyph
    /// it starts, and its size.
    fn cache_slanted(
        &mut self,
        source: SourceGlyph,
        rise: i32,
        skew: f32,
        image: &Image,
    ) -> Option<((Vec4, InkSpan), f32, Vec2)> {
        let size = source.rect.size();
        let pixels = texels(image, source.rect)?;
        let (pixels, left, width) = slant(&pixels, size, rise, skew.to_radians().tan());
        let size = UVec2::new(width, size.y);
        let entry = self.entry(AtlasKey::Slanted(source, rise), size, || Some(pixels))?;
        Some((entry, left as f32, size.as_vec2()))
    }

    /// Adds a sprite drawn for a `cell` to the atlas.
    pub(super) fn cache_sprite(
        &mut self,
        codepoint: u32,
        cell: UVec2,
        sprite: &Sprite,
    ) -> Option<(Vec4, InkSpan)> {
        let key = AtlasKey::Sprite {
            codepoint,
            size: cell,
        };
        self.entry(key, sprite.size, || Some(sprite.pixels()))
    }

    /// Gives a sprite that [`Self::cache_sprite`] had no room for an image of
    /// its own, unless the atlas is about to start afresh.
    fn lend_sprite(
        &mut self,
        sprite: &Sprite,
        images: &mut Assets<Image>,
    ) -> Option<(AssetId<Image>, (Vec4, InkSpan))> {
        if !self.last || sprite.size.max_element() > GLYPH_ATLAS_SIZE - 2 {
            return None;
        }
        let pixels = sprite.pixels();
        let ink = alpha_ink(&pixels, sprite.size);
        let mut image = Image::new(
            sprite.size.to_extents(),
            TextureDimension::D2,
            pixels,
            GLYPH_FORMAT,
            RenderAssetUsages::RENDER_WORLD,
        );
        image.sampler = ImageSampler::nearest();
        let handle = images.add(image);
        let texture = handle.id();
        self.borrowed.push(handle);
        Some((texture, (Vec4::new(0.0, 0.0, 1.0, 1.0), ink)))
    }

    /// The entry for `key`, adding the `size` RGBA8 `pixels` on a miss. What
    /// is empty or the largest atlas could not hold is never built; without
    /// room the atlas is left unchanged and marked overflowed.
    fn entry(
        &mut self,
        key: AtlasKey,
        size: UVec2,
        pixels: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Option<(Vec4, InkSpan)> {
        if let Some(&entry) = self.glyphs.get(&key) {
            return Some(entry);
        }
        if size.min_element() == 0 || size.max_element() > GLYPH_ATLAS_SIZE - 2 {
            return None;
        }
        let pixels = pixels()?;
        let mut x = self.cursor.x;
        let mut y = self.cursor.y;
        let mut row_height = self.row_height;
        if x + size.x + 1 > self.size {
            x = 1;
            y = y.checked_add(self.row_height + 1)?;
            row_height = 0;
        }
        if x + size.x + 1 > self.size || y + size.y + 1 > self.size {
            self.overflowed = true;
            return None;
        }
        let ink = alpha_ink(&pixels, size);
        #[cfg(test)]
        {
            let stride = self.size as usize * 4;
            self.shadow.resize(stride * self.size as usize, 0);
            let row_bytes = size.x as usize * 4;
            for row in 0..size.y as usize {
                let target = (y as usize + row) * stride + x as usize * 4;
                self.shadow[target..target + row_bytes]
                    .copy_from_slice(&pixels[row * row_bytes..(row + 1) * row_bytes]);
            }
        }
        self.uploads.push(AtlasUpload {
            origin: UVec2::new(x, y),
            size,
            pixels,
        });
        self.cursor = UVec2::new(x + size.x + 1, y);
        self.row_height = row_height.max(size.y);
        let scale = self.size as f32;
        let uv = Vec4::new(
            x as f32 / scale,
            y as f32 / scale,
            (x + size.x) as f32 / scale,
            (y + size.y) as f32 / scale,
        );
        self.glyphs.insert(key, (uv, ink));
        Some((uv, ink))
    }

    /// Forgets every entry; the texture's stale pixels are simply overwritten.
    pub(super) fn clear(&mut self) {
        self.glyphs.clear();
        self.cursor = UVec2::splat(1);
        self.row_height = 0;
        self.uploads.clear();
        self.overflowed = false;
        self.borrowed.clear();
        self.fresh = true;
    }

    /// Starts a full atlas afresh, twice as large while it can grow.
    pub(super) fn restart(&mut self) {
        self.last = self.size >= GLYPH_ATLAS_SIZE;
        if !self.last {
            self.size *= 2;
            #[cfg(test)]
            self.shadow.clear();
        }
        self.clear();
    }

    /// Hands the queued entries to a scene, with whether they are all there is.
    pub(super) fn take_uploads(&mut self) -> (Vec<AtlasUpload>, bool) {
        let fresh = self.fresh;
        if !self.uploads.is_empty() {
            self.fresh = false;
        }
        (std::mem::take(&mut self.uploads), fresh)
    }
}

#[derive(Default)]
/// Shaped glyph runs per symbol, keyed by face and by the number of cells
/// the run is drawn over (which decides how a symbol is constrained).
///
/// Runs are stored in `entries` and looked up by index so a cache hit costs a
/// single hash lookup and returns a borrow that does not conflict with later
/// insertions. One-cell runs, the bulk of terminal content, index a table
/// directly; wider spans use a map.
pub(super) struct ShapeCaches {
    pub(super) entries: Vec<Vec<CachedGlyph>>,
    retained_bytes: usize,
    narrow: [StyleShapes; 4],
    wide: HashMap<(u16, Face), HashMap<String, usize>>,
    /// The previous working set: when the cache fills, it is retired rather
    /// than dropped, and runs still in use are promoted back on their next
    /// lookup, so a working set larger than one generation does not start
    /// from nothing (at most two generations are retained).
    retired: Option<Box<ShapeCaches>>,
}

/// Sentinel for an unoccupied ASCII fast-path slot.
pub(super) const ASCII_UNCACHED: u32 = u32::MAX;

/// Shape lookup for one bold/italic class: single-byte ASCII symbols — the
/// bulk of terminal content — index a table directly with no hashing or
/// string allocation; everything else uses the map.
pub(super) struct StyleShapes {
    pub(super) ascii: [u32; 128],
    pub(super) other: HashMap<String, usize>,
}

impl Default for StyleShapes {
    fn default() -> Self {
        Self {
            ascii: [ASCII_UNCACHED; 128],
            other: HashMap::default(),
        }
    }
}

impl StyleShapes {
    pub(super) fn clear(&mut self) {
        self.ascii = [ASCII_UNCACHED; 128];
        self.other.clear();
    }
}

/// The direct-index key for a single-byte ASCII symbol, if `text` is one.
pub(super) fn ascii_key(text: &str) -> Option<u8> {
    match *text.as_bytes() {
        [byte] if byte < 128 => Some(byte),
        _ => None,
    }
}

impl ShapeCaches {
    /// The index of the cached run, promoting it from the retired
    /// generation when only that holds it.
    pub(super) fn lookup(&mut self, face: Face, text: &str, columns: u16) -> Option<usize> {
        if let Some(index) = self.lookup_current(face, text, columns) {
            return Some(index);
        }
        let retired = self.retired.as_mut()?;
        let index = retired.lookup_current(face, text, columns)?;
        let glyphs = retired.entries.get(index)?.clone();
        Some(self.insert_entry(face, text, columns, glyphs))
    }

    pub(super) fn lookup_current(&self, face: Face, text: &str, columns: u16) -> Option<usize> {
        if columns != 1 {
            return self.wide.get(&(columns, face))?.get(text).copied();
        }
        let shapes = self.narrow.get(face.index())?;
        match ascii_key(text) {
            Some(byte) => {
                let index = *shapes.ascii.get(usize::from(byte))?;
                (index != ASCII_UNCACHED).then_some(index as usize)
            }
            None => shapes.other.get(text).copied(),
        }
    }

    /// The glyphs of the run at `index`.
    pub(super) fn entry(&self, index: usize) -> &[CachedGlyph] {
        self.entries.get(index).map_or(&[], Vec::as_slice)
    }

    pub(super) fn insert(
        &mut self,
        face: Face,
        text: &str,
        columns: u16,
        glyphs: Vec<CachedGlyph>,
    ) -> Cow<'_, [CachedGlyph]> {
        if Self::bytes(text, &glyphs) > MAX_SHAPE_BYTES {
            return Cow::Owned(glyphs);
        }
        let index = self.insert_entry(face, text, columns, glyphs);
        Cow::Borrowed(self.entry(index))
    }

    fn bytes(text: &str, glyphs: &[CachedGlyph]) -> usize {
        text.len() + size_of_val(glyphs)
    }

    /// Caches a run within the byte limit, returning its index.
    fn insert_entry(
        &mut self,
        face: Face,
        text: &str,
        columns: u16,
        glyphs: Vec<CachedGlyph>,
    ) -> usize {
        let bytes = Self::bytes(text, &glyphs);
        if self.entries.len() >= MAX_SHAPE_ENTRIES
            || bytes > MAX_SHAPE_BYTES.saturating_sub(self.retained_bytes)
        {
            // Scene construction has already consumed earlier borrowed runs.
            // Retire every lookup table with the entries so no index goes
            // stale; the generation before is dropped.
            let mut retired = std::mem::take(self);
            retired.retired = None;
            self.retired = Some(Box::new(retired));
        }
        self.retained_bytes += bytes;
        let index = self.entries.len();
        self.entries.push(glyphs);
        if columns != 1 {
            self.wide
                .entry((columns, face))
                .or_default()
                .insert(text.to_owned(), index);
        } else if let Some(shapes) = self.narrow.get_mut(face.index()) {
            match ascii_key(text).and_then(|byte| shapes.ascii.get_mut(usize::from(byte))) {
                Some(slot) => *slot = index as u32,
                None => {
                    shapes.other.insert(text.to_owned(), index);
                }
            }
        }
        index
    }

    /// Drops both generations (their atlas entries are gone).
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.retained_bytes = 0;
        self.narrow.iter_mut().for_each(StyleShapes::clear);
        self.wide.clear();
        self.retired = None;
    }
}

/// What a constrained run's box is measured from.
#[derive(Clone, Copy)]
enum Measure {
    /// Whole bitmaps, transparent margins included, as Ghostty measures
    /// bitmap emoji.
    Bitmaps,
    /// Nontransparent ink, as outline glyphs are measured.
    Ink,
}

/// The constraint Ghostty applies to a run: emoji-presentation (colour)
/// glyphs cover their cells, codepoints with Nerd Fonts attributes use them,
/// other symbols fit, and ordinary text is unconstrained.
fn constraint_for(text: &str, run: &ShapedRun) -> Option<(Constraint, Measure)> {
    if run
        .glyphs
        .iter()
        .any(|glyph| !glyph.atlas_info.is_alpha_mask)
    {
        return Some((Constraint::EMOJI, Measure::Bitmaps));
    }
    let codepoint = u32::from(text.chars().next()?);
    let constraint = Constraint::nerd_font(codepoint);
    let constraint = constraint.or_else(|| is_symbol(text).then_some(Constraint::SYMBOL));
    constraint.map(|constraint| (constraint, Measure::Ink))
}

/// Where a glyph's bitmap lands in its run's pixels. Atlas texels must land
/// on physical pixel boundaries: Bevy's layout positions can retain
/// fractional shaping offsets though the bitmap is an integer-sized raster.
fn glyph_rect(glyph: &bevy::text::PositionedGlyph) -> Rect {
    let size = glyph.atlas_info.rect.size();
    let origin = (glyph.position - size * 0.5).map(super::metrics::snap);
    Rect::from_corners(origin, origin + size)
}

/// Union of a run's nonempty glyph bitmaps in run pixels.
fn run_bitmaps(run: &ShapedRun) -> Option<Rect> {
    let bitmaps = run.glyphs.iter().map(glyph_rect);
    bitmaps
        .filter(|rect| !rect.is_empty())
        .reduce(|a, b| a.union(b))
}

/// A placed run: the raster to draw, its translation, and for stretched
/// glyphs the anisotropic scale its measured box still needs.
struct Fitted {
    run: ShapedRun,
    translate: Vec2,
    stretch: Option<Stretch>,
    /// The degrees to slant ordinary text by; symbols stay upright.
    skew: Option<f32>,
}

/// Resampling of a stretched run: its measured box (run pixels) is scaled by
/// `factors` about its top-left corner.
#[derive(Clone, Copy)]
struct Stretch {
    factors: Vec2,
    measured: Rect,
}

/// Places `run`, shaped for `columns` cells and translated onto the primary
/// face's baseline by `translate`, applying Ghostty's constraint for it
/// (see [`constraint_for`]) if any.
///
/// The constraint's target box comes from Ghostty's arithmetic on the run's
/// measured box (ink for outlines, whole bitmaps for colour glyphs) and the
/// face metrics. Uniform scaling re-rasterizes at the whole-pixel font size
/// just below the target, measured again at most [`SYMBOL_RESCALES`] times
/// because hinting makes extents discontinuous; the result is aligned to the
/// target box by the constraint's alignment and snapped to whole pixels.
/// Stretched glyphs are rasterized at the larger of their two scales and
/// resampled to the target box when copied to the atlas.
///
/// Ordinary text, and a run that cannot be measured, keep their raster and
/// bearings, centered in cells wider than the face's advance. A retry
/// without a line or measurable ink finishes with the last measured raster;
/// `None` means shaping it again failed.
fn fit_run(
    target_run: Run<'_>,
    layout: RunLayout<'_>,
    cx: &mut TextContext<'_>,
    run: ShapedRun,
    translate: Vec2,
) -> Option<Fitted> {
    let Run {
        text,
        face,
        columns,
    } = target_run;
    let raster = layout.raster;
    let ordinary = |run| Fitted {
        run,
        translate: translate + Vec2::new(raster.face_dx, 0.0),
        stretch: None,
        skew: None,
    };
    let Some((constraint, measure)) = constraint_for(text, &run) else {
        return Some(Fitted {
            skew: run.skew,
            ..ordinary(run)
        });
    };
    let measure = |run: &ShapedRun, images: &Assets<Image>| match measure {
        Measure::Bitmaps => run_bitmaps(run),
        Measure::Ink => run_ink(run, images),
    };
    let Some(measured) = measure(&run, cx.images) else {
        debug!("bevy_terminal: {text:?} could not be measured; drawn unconstrained");
        return Some(ordinary(run));
    };
    // Cell pixels (y down) of the scene, which adds the uniform text offset.
    let offset = Vec2::new(0.0, raster.glyph_offset);
    let cell_height = f64::from(raster.cell_size.y);
    let glyph = GlyphSize {
        width: f64::from(measured.width()),
        height: f64::from(measured.height()),
        x: f64::from(measured.min.x + translate.x),
        y: cell_height - f64::from(measured.max.y + translate.y + offset.y),
    };
    let mut target = constraint.constrain(glyph, raster.face, columns.min(2) as u8);
    if constraint.size != Size::Stretch {
        target.x += f64::from(raster.face_dx);
    }
    let factors = Vec2::new(
        (target.width / glyph.width) as f32,
        (target.height / glyph.height) as f32,
    );
    let uniform = if constraint.size == Size::Stretch {
        factors.max_element()
    } else {
        factors.y
    };
    let target_size = Vec2::new(target.width as f32, target.height as f32);
    let mut run = run;
    let mut measured = measured;
    if (uniform - 1.0).abs() > 1e-3 {
        let mut request = raster;
        let mut scale = uniform;
        for _ in 0..=SYMBOL_RESCALES {
            let next = (request.font_size * scale)
                .floor()
                .clamp(1.0, raster.font_size * 8.0);
            if next == request.font_size {
                break;
            }
            request.font_size = next;
            let request = RunLayout {
                raster: request,
                ..layout
            };
            let rescaled = shape_run(text, face, request, cx)
                .and_then(|rescaled| Some((measure(&rescaled, cx.images)?, rescaled)));
            // A recorded failure ends the update; a retry without a line or
            // measurable ink keeps the last measured raster.
            if cx.failure.is_some() {
                return None;
            }
            let Some((rescaled_box, rescaled)) = rescaled else {
                break;
            };
            run = rescaled;
            measured = rescaled_box;
            // Hinting can leave a fitted raster a pixel too large; shrink again.
            let excess = (measured.size() - target_size).max_element();
            if constraint.size == Size::Stretch || constraint.size == Size::Cover || excess <= 0.5 {
                break;
            }
            scale = (target_size / measured.size())
                .min_element()
                .min(1.0 - 1e-3);
        }
    }
    let stretch = (constraint.size == Size::Stretch).then(|| Stretch {
        factors: target_size / measured.size(),
        measured,
    });
    let drawn = measured.size() * stretch.map_or(Vec2::ONE, |stretch| stretch.factors);
    // Align the drawn box to the target box along each axis.
    let left = align(constraint.align_horizontal, target.x, target.width, drawn.x);
    let bottom = align(constraint.align_vertical, target.y, target.height, drawn.y);
    let top = raster.cell_size.y - bottom - drawn.y;
    Some(Fitted {
        run,
        translate: (Vec2::new(left, top) - offset - measured.min).map(super::metrics::snap),
        stretch,
        skew: None,
    })
}

/// Where a `drawn` length starts when aligned to the target `length` from
/// `start` (the constraint has already placed the target).
fn align(align: Align, start: f64, length: f64, drawn: f32) -> f32 {
    match align {
        Align::Start => start as f32,
        Align::End => (start + length) as f32 - drawn,
        Align::None | Align::Center | Align::Center1 => (start + length / 2.0) as f32 - drawn / 2.0,
    }
}

/// The cached run for `text` drawn in `style` over `columns` cells, shaping
/// and rasterizing it on a miss.
///
/// Ordinary text keeps its rasterized size and bearings, shares the
/// configured primary face's baseline, and is centered in cells wider than
/// the face's advance, as Ghostty draws it. Emoji, Nerd Fonts icons and other
/// symbols follow Ghostty's constraints (see [`constraint_for`] and
/// [`fit_run`]) against the primary face's box.
pub(super) fn cached_shape<'s>(
    context: &'s mut ShapeContext<'_, '_>,
    target_run: Run<'_>,
) -> Cow<'s, [CachedGlyph]> {
    let ShapeContext {
        layout,
        cx,
        shapes,
        atlas: glyph_atlas,
        stats,
    } = context;
    let (layout, shapes) = (*layout, &mut **shapes);
    let RunLayout { config, raster, .. } = layout;
    let Run {
        text,
        face,
        columns,
    } = target_run;
    if let Some(index) = shapes.lookup(face, text, columns) {
        return Cow::Borrowed(shapes.entry(index));
    }
    stats.shape_misses = stats.shape_misses.saturating_add(1);
    if let Some(codepoint) = sprite::sprite_codepoint(text) {
        // Grid graphics are drawn, not shaped, at the size of their cells.
        let cell = UVec2::new(
            raster.cell_size.x as u32 * u32::from(columns),
            raster.cell_size.y as u32,
        );
        // A wide sprite cell is drawn as one cell spanning its columns.
        let metrics = sprite::Metrics {
            cell_width: cell.x,
            cell_height: cell.y,
            box_thickness: raster.box_thickness,
        };
        // A sprite spans its cell: one in a cell the largest atlas could not
        // hold is not drawn at all. Without room in the atlas it is blank
        // until the atlas starts afresh, which forgets the cached run, or
        // has an image of its own once that did not help.
        let Some((drawn, texture, (uv, ink))) = (cell.max_element() <= GLYPH_ATLAS_SIZE - 2)
            .then(|| sprite::draw(codepoint, metrics))
            .flatten()
            .and_then(|drawn| {
                let (texture, entry) = match glyph_atlas.cache_sprite(codepoint, cell, &drawn) {
                    Some(entry) => (glyph_atlas.id, entry),
                    None => glyph_atlas.lend_sprite(&drawn, cx.images)?,
                };
                Some((drawn, texture, entry))
            })
        else {
            return shapes.insert(face, text, columns, Vec::new());
        };
        let glyph = CachedGlyph {
            texture,
            offset: drawn.offset.as_vec2(),
            size: drawn.size.as_vec2(),
            uv,
            alpha_mask: true,
            ink,
        };
        return shapes.insert(face, text, columns, vec![glyph]);
    }
    let Some(shaped) = shape_run(text, face, layout, cx) else {
        return Cow::Borrowed(&[]);
    };
    // Each independently shaped cell otherwise centers its own fallback face
    // in the line. Ordinary runs share the configured primary face's baseline.
    // This is an integer translation, so rasterization phase is unchanged.
    let translate = Vec2::new(0.0, raster.baseline - shaped.baseline);
    let Some(fitted) = fit_run(target_run, layout, cx, shaped, translate) else {
        return Cow::Borrowed(&[]);
    };
    let (translate, stretch, skew) = (fitted.translate, fitted.stretch, fitted.skew);
    let baseline = fitted.run.baseline;
    let fail = |cx: &mut TextContext<'_>| -> Cow<'static, [CachedGlyph]> {
        cx.failure
            .get_or_insert_with(|| ShapingFailure::AtlasUnavailable {
                fonts: Box::new(config.font.clone()),
            });
        Cow::Borrowed(&[])
    };
    let stretch_finite = match stretch {
        None => true,
        Some(Stretch { factors, measured }) => {
            factors.is_finite() && measured.min.is_finite() && measured.max.is_finite()
        }
    };
    if !(translate.is_finite() && stretch_finite) {
        return fail(cx);
    }
    let mut cached = Vec::with_capacity(fitted.run.glyphs.len());
    for glyph in fitted.run.glyphs {
        let bitmap = glyph_rect(&glyph);
        let atlas_rect = glyph.atlas_info.rect;
        // The part of Bevy's atlas drawn, the box it is drawn in, and how
        // much wider that box is.
        let (rect, offset, size, widen) = match stretch {
            None => (atlas_rect, bitmap.min + translate, bitmap.size(), 1.0),
            Some(Stretch { factors, measured }) => {
                // Resample the part of the bitmap inside the measured box so
                // its ink maps exactly onto the target box.
                let crop = bitmap.intersect(measured);
                if crop.is_empty() {
                    continue;
                }
                let min = ((crop.min - measured.min) * factors).round();
                let max = ((crop.max - measured.min) * factors).round();
                let shift = atlas_rect.min - bitmap.min;
                let source = Rect::from_corners(crop.min + shift, crop.max + shift);
                let size = (max - min).max(Vec2::ONE);
                (
                    source,
                    measured.min + translate + min,
                    size,
                    size.x / crop.width(),
                )
            }
        };
        // A missing atlas, texels outside it, or non-finite placement cannot
        // be drawn or cached.
        let texture = glyph.atlas_info.texture;
        let found = cx
            .images
            .get(texture)
            .filter(|_| offset.is_finite() && size.is_finite() && widen.is_finite())
            .and_then(|image| Some((image, texel_rect(rect, image.size())?)));
        let Some((image, rect)) = found else {
            return fail(cx);
        };
        // Zero-area bitmaps (e.g. spaces or invisible glyphs from Bevy's
        // shaper) draw nothing; skipping them avoids falling back to Bevy's
        // atlas texture and splitting draw batches.
        if rect.is_empty() || size.x <= 0.0 || size.y <= 0.0 {
            continue;
        }
        let source = SourceGlyph { texture, rect };
        // Without room for the slanted glyph the upright one stands in.
        if let Some(skew) = skew
            && let Some((entry, left, size)) =
                glyph_atlas.cache_slanted(source, (baseline - bitmap.min.y) as i32, skew, image)
        {
            cached.push(CachedGlyph {
                texture: glyph_atlas.id,
                offset: offset + Vec2::new(left, 0.0),
                size,
                uv: entry.0,
                alpha_mask: true,
                ink: entry.1,
            });
            continue;
        }
        let scaled = stretch.map(|_| size.as_uvec2());
        // Without room in the atlas, or CPU pixels to copy, it is drawn from
        // Bevy's, in the same box, until the atlas starts afresh.
        let (texture, (uv, ink)) = match glyph_atlas.cache_glyph(source, scaled, image) {
            Some(entry) => (glyph_atlas.id, entry),
            None => {
                let (uv, ink) = unatlased(image, rect);
                if !glyph_atlas.borrowed.iter().any(|held| held.id() == texture) {
                    glyph_atlas
                        .borrowed
                        .extend(cx.images.get_strong_handle(texture));
                }
                let (left, right) = (ink.left * widen, ink.right * widen);
                (texture, (uv, InkSpan { left, right }))
            }
        };
        cached.push(CachedGlyph {
            texture,
            offset,
            size,
            uv,
            alpha_mask: glyph.atlas_info.is_alpha_mask,
            ink,
        });
    }
    shapes.insert(face, text, columns, cached)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::asset::RenderAssetUsages;
    use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// What one shape does in a test that scripts shaping.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) enum Scripted {
        /// Shapes as requested.
        Real,
        /// Shapes at this font size instead.
        Size(f32),
        /// Records a failure.
        Fail,
        /// Yields no line and records nothing.
        NoLine,
        /// Shapes as requested but keeps no glyph to measure.
        NoInk,
    }

    thread_local! {
        /// The next shapes on this thread; later ones are real.
        static SCRIPT: RefCell<VecDeque<Scripted>> = const { RefCell::new(VecDeque::new()) };
    }

    fn script(steps: impl IntoIterator<Item = Scripted>) {
        SCRIPT.set(steps.into_iter().collect());
    }

    /// Takes this shape's scripted step, applying a size or failure.
    pub(super) fn scripted_shape<'a>(
        cx: &mut TextContext<'_>,
        mut layout: RunLayout<'a>,
    ) -> (RunLayout<'a>, Scripted) {
        let step = SCRIPT
            .with_borrow_mut(VecDeque::pop_front)
            .unwrap_or(Scripted::Real);
        match step {
            Scripted::Size(size) => layout.raster.font_size = size,
            Scripted::Fail => {
                cx.failure = Some(ShapingFailure::AtlasUnavailable {
                    fonts: Box::new(layout.config.font.clone()),
                });
            }
            Scripted::Real | Scripted::NoLine | Scripted::NoInk => {}
        }
        (layout, step)
    }

    /// White RGBA8 pixels with the given alphas.
    fn white(alphas: &[u8]) -> Vec<u8> {
        alphas.iter().flat_map(|&a| [255, 255, 255, a]).collect()
    }

    #[test]
    fn atlas_entries_carry_their_uv_and_ink_together() {
        let mut atlas = UnifiedGlyphAtlas::default();
        let key = |codepoint| AtlasKey::Sprite {
            codepoint,
            size: UVec2::ONE,
        };
        // Disjoint ink spans from the first to the last inked column; a
        // transparent bitmap has none.
        let size = UVec2::new(5, 2);
        let pixels = white(&[0, 9, 0, 0, 0, 0, 0, 0, 7, 0]);
        let (uv, ink) = atlas.entry(key(1), size, || Some(pixels)).unwrap();
        assert_eq!((ink.left, ink.right), (1.0, 4.0));
        let blank = atlas.entry(key(2), size, || Some(white(&[0; 10])));
        assert!(blank.unwrap().1.is_empty());
        // A hit builds nothing and queues nothing.
        let built = Cell::new(false);
        let hit = atlas.entry(key(1), size, || {
            built.set(true);
            None
        });
        assert_eq!(hit, Some((uv, ink)));
        assert!(!built.get());
        assert_eq!(atlas.uploads.len(), 2);
        // Clearing forgets the UV and the ink together.
        atlas.clear();
        assert!(atlas.glyphs.is_empty());
        assert!(atlas.entry(key(1), size, || None).is_none());
    }

    #[test]
    fn atlas_entries_that_cannot_be_held_build_and_change_nothing() {
        let mut atlas = UnifiedGlyphAtlas::default();
        let key = AtlasKey::Sprite {
            codepoint: 1,
            size: UVec2::ONE,
        };
        let built = Cell::new(false);
        let pixels = || {
            built.set(true);
            Some(white(&[255; 4]))
        };
        // Empty and oversized entries are never built.
        for size in [
            UVec2::new(0, 4),
            UVec2::new(4, 0),
            UVec2::splat(GLYPH_ATLAS_SIZE),
        ] {
            assert!(atlas.entry(key, size, pixels).is_none());
        }
        assert!(!built.get(), "no pixels are built for what cannot be held");
        assert!(!atlas.overflowed);
        // Without room the packing is untouched and the atlas overflows.
        atlas.cursor = UVec2::new(atlas.size - 2, atlas.size - 2);
        atlas.row_height = 1;
        assert!(atlas.entry(key, UVec2::splat(2), pixels).is_none());
        assert!(atlas.overflowed);
        assert_eq!(atlas.cursor, UVec2::splat(atlas.size - 2));
        assert_eq!(atlas.row_height, 1);
        assert!(atlas.glyphs.is_empty() && atlas.uploads.is_empty());
    }

    /// A `width`×`height` glyph-format image of white texels with these alphas.
    fn alpha_image(width: u32, height: u32, alphas: &[u8]) -> Image {
        let size = Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let usage = RenderAssetUsages::MAIN_WORLD;
        Image::new(
            size,
            TextureDimension::D2,
            white(alphas),
            GLYPH_FORMAT,
            usage,
        )
    }

    #[test]
    fn atlas_rectangles_are_validated_before_any_texel_is_read() {
        let size = UVec2::splat(2);
        let rect = |x0, y0, x1, y1| Rect {
            min: Vec2::new(x0, y0),
            max: Vec2::new(x1, y1),
        };
        // Whole texels inside, up to the exclusive right and bottom edges.
        let corner = Some(URect::new(1, 1, 2, 2));
        assert_eq!(texel_rect(rect(1.0, 1.0, 2.0, 2.0), size), corner);
        let empty = Some(URect::new(2, 0, 2, 2));
        assert_eq!(texel_rect(rect(2.0, 0.0, 2.0, 2.0), size), empty);
        for invalid in [
            // Past the right edge, where (2, 0) would alias (0, 1).
            rect(2.0, 0.0, 3.0, 1.0),
            rect(0.0, 1.0, 1.0, 3.0),
            rect(-1.0, 0.0, 1.0, 1.0),
            rect(1.0, 1.0, 0.0, 2.0),
            rect(0.5, 0.0, 1.0, 1.0),
            rect(0.0, 0.0, 1.5, 1.0),
            rect(f32::NAN, 0.0, 1.0, 1.0),
            rect(0.0, 0.0, f32::INFINITY, 1.0),
            rect(f32::NEG_INFINITY, 0.0, 1.0, 1.0),
        ] {
            assert_eq!(texel_rect(invalid, size), None, "{invalid:?}");
        }
        // Only (0, 1) is inked; no read past the first row's end reaches it.
        let image = alpha_image(2, 2, &[0, 0, 255, 0]);
        assert_eq!(texels(&image, URect::new(2, 0, 3, 1)), None);
        assert_eq!(texels(&image, URect::new(0, 1, 1, 2)), Some(white(&[255])));
        assert_eq!(texels(&image, URect::new(1, 1, 2, 2)), Some(white(&[0])));
        assert_eq!(texels(&image, URect::new(2, 0, 2, 2)), Some(Vec::new()));
        let inverted = URect {
            min: UVec2::ONE,
            max: UVec2::ZERO,
        };
        assert_eq!(texels(&image, inverted), None);
        // `f32` rounds 16_777_219 up to 16_777_220; exact comparison rejects
        // the edge past the texture.
        assert_eq!(
            texel_rect(rect(0.0, 0.0, 16_777_220.0, 1.0), UVec2::new(16_777_219, 1)),
            None
        );
        // A huge descriptor backed by an empty buffer returns `None` without
        // panicking or allocating for the declared extent.
        let mut oversized = alpha_image(1, 1, &[0]);
        oversized.texture_descriptor.size = Extent3d {
            width: 1 << 30,
            height: 1 << 31,
            depth_or_array_layers: 1,
        };
        oversized.data = Some(Vec::new());
        assert_eq!(texels(&oversized, URect::new(0, 0, 1 << 30, 1 << 31)), None);
    }

    #[test]
    fn unreadable_source_glyphs_count_every_column_as_ink() {
        let rect = URect::new(2, 1, 5, 3);
        let full_width = |image: &Image| {
            let (uv, ink) = unatlased(image, rect);
            assert_eq!(uv, Vec4::new(0.25, 0.25, 0.625, 0.75));
            assert_eq!((ink.left, ink.right), (0.0, 3.0));
        };
        // Absent pixels, another format, and a truncated last row.
        let mut absent = alpha_image(8, 4, &[0; 32]);
        absent.data = None;
        full_width(&absent);
        let other_format = Image::new(
            Extent3d {
                width: 8,
                height: 4,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            vec![255; 32],
            TextureFormat::R8Unorm,
            RenderAssetUsages::MAIN_WORLD,
        );
        full_width(&other_format);
        let mut truncated = alpha_image(8, 4, &[255; 32]);
        truncated.data.as_mut().unwrap().truncate(2 * 8 * 4 + 4 * 4);
        full_width(&truncated);
        assert_eq!(texels(&truncated, rect), None);
        assert!(texels(&truncated, URect::new(2, 1, 5, 2)).is_some());
        // Readable pixels are scanned inside the rectangle only; transparent
        // ones are no ink at all.
        let mut alphas = [0; 32];
        alphas[2 * 8 + 3] = 1;
        alphas[8 + 7] = 1;
        let (_, ink) = unatlased(&alpha_image(8, 4, &alphas), rect);
        assert_eq!((ink.left, ink.right), (1.0, 2.0));
        let (_, ink) = unatlased(&alpha_image(8, 4, &[0; 32]), rect);
        assert!(ink.is_empty());
    }

    #[test]
    fn bevy_glyphs_are_keyed_by_resampling_and_hits_read_no_pixels() {
        let mut image = alpha_image(2, 1, &[255, 0]);
        let readable = image.data.clone();
        // A transparent texel's colour, which resampling drops.
        if let Some(data) = &mut image.data {
            data[4..7].fill(9);
        }
        let source = SourceGlyph {
            texture: AssetId::default(),
            rect: URect::new(0, 0, 2, 1),
        };
        let own_size = Some(UVec2::new(2, 1));
        let mut atlas = UnifiedGlyphAtlas::default();
        let native = atlas.cache_glyph(source, None, &image).unwrap();
        let resampled = atlas.cache_glyph(source, own_size, &image).unwrap();
        assert_ne!(
            native.0, resampled.0,
            "an equal-size resample is its own entry"
        );
        let source_pixels = texels(&image, source.rect).unwrap();
        let expected_resampled = resample(&source_pixels, UVec2::new(2, 1), UVec2::new(2, 1));
        assert_eq!(atlas.uploads[0].pixels, source_pixels);
        assert_eq!(atlas.uploads[1].pixels, expected_resampled);
        assert_ne!(atlas.uploads[0].pixels, atlas.uploads[1].pixels);
        // Hits copy nothing, even from a source no longer readable.
        image.data = None;
        assert_eq!(atlas.cache_glyph(source, None, &image), Some(native));
        assert_eq!(atlas.cache_glyph(source, own_size, &image), Some(resampled));
        assert_eq!(atlas.uploads.len(), 2);
        // Without room, an unreadable miss leaves the atlas as it is; a
        // readable one marks it full.
        atlas.cursor = UVec2::splat(atlas.size - 1);
        assert_eq!(atlas.cache_glyph(source, Some(UVec2::ONE), &image), None);
        assert!(!atlas.overflowed);
        image.data = readable;
        assert_eq!(atlas.cache_glyph(source, Some(UVec2::ONE), &image), None);
        assert!(atlas.overflowed);
    }

    /// Runs `test` with a layout of FidelityWideSymbols in 11×22 cells,
    /// where the double-width arrow must be shaped again to fit one cell.
    fn with_symbol_layout(test: impl FnOnce(RunLayout<'_>, &mut TextContext<'_>)) {
        use super::super::metrics::{initial, refine_metrics};
        use super::super::{TerminalPlugin, TextResources};
        use crate::render::{FontFaces, TerminalSizing};
        use bevy::ecs::system::SystemState;
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            bevy::asset::AssetPlugin::default(),
            bevy::text::TextPlugin,
            TerminalPlugin,
        ))
        .init_asset::<Image>();
        let font = app
            .world_mut()
            .resource_mut::<Assets<Font>>()
            .add(Font::from_bytes(
                include_bytes!("../../../assets/fonts/fidelity/FidelityWideSymbols.ttf").to_vec(),
            ));
        for _ in 0..3 {
            app.update();
        }
        let config = TerminalRenderConfig {
            font: FontFaces::regular(font),
            sizing: TerminalSizing::Fixed {
                cell_size: Vec2::new(11.0, 22.0),
                font_size: 20.0,
            },
            ..default()
        };
        let mut resources = SystemState::<TextResources>::new(app.world_mut());
        let mut text = resources.get_mut(app.world_mut()).unwrap();
        let mut cx = text.context();
        let (requested, line_height) = initial(&config, 38.4);
        let raster = refine_metrics(&config, line_height, requested, &mut cx);
        let layout = RunLayout {
            config: &config,
            raster,
            viewport: Vec2::splat(4096.0),
        };
        test(layout, &mut cx);
    }

    const ARROW: Run<'static> = Run {
        text: "↔",
        face: Face::Regular,
        columns: 1,
    };

    /// Shapes the arrow and places it with every shape scripted by `steps`,
    /// after an unscripted first raster to compare with.
    fn fit_arrow(
        layout: RunLayout<'_>,
        cx: &mut TextContext<'_>,
        steps: &[Scripted],
    ) -> (ShapedRun, Option<Fitted>) {
        let initial = shape_run(ARROW.text, ARROW.face, layout, cx).unwrap();
        script(steps.iter().copied());
        let run = shape_run(ARROW.text, ARROW.face, layout, cx).unwrap();
        let translate = Vec2::new(0.0, layout.raster.baseline - run.baseline);
        let fitted = fit_run(ARROW, layout, cx, run, translate);
        assert!(
            SCRIPT.with_borrow(VecDeque::is_empty),
            "every scripted shape ran"
        );
        (initial, fitted)
    }

    #[test]
    fn a_failed_rescale_is_not_mistaken_for_an_unmeasured_run() {
        with_symbol_layout(|layout, cx| {
            let fit = |cx: &mut TextContext<'_>, steps: &[Scripted]| fit_arrow(layout, cx, steps).1;
            // The double-width arrow is shaped again to fit its one cell.
            assert!(fit(cx, &[]).is_some());
            assert!(fit(cx, &[Scripted::Real, Scripted::Fail]).is_none());
            assert!(matches!(
                cx.failure,
                Some(ShapingFailure::AtlasUnavailable { .. })
            ));

            // Through the shape cache: the first shape succeeds and shaping
            // it again to fit fails, which draws and caches nothing.
            cx.failure = None;
            let (mut shapes, mut atlas) = (ShapeCaches::default(), UnifiedGlyphAtlas::default());
            let mut stats = TerminalStats::default();
            let mut context = ShapeContext {
                layout,
                cx,
                shapes: &mut shapes,
                atlas: &mut atlas,
                stats: &mut stats,
            };
            script([Scripted::Real, Scripted::Fail]);
            assert!(cached_shape(&mut context, ARROW).is_empty());
            assert!(context.cx.failure.is_some());
            assert_eq!(context.shapes.lookup(ARROW.face, ARROW.text, 1), None);
            assert!(context.shapes.entries.is_empty());
            // The next update shapes it afresh.
            context.cx.failure = None;
            assert!(!cached_shape(&mut context, ARROW).is_empty());
            assert!(context.shapes.lookup(ARROW.face, ARROW.text, 1).is_some());
        });
    }

    /// A retry that yields no line, like one without measurable ink, ends
    /// fitting with the last measured raster rather than placing that raster
    /// as ordinary text at the first raster's baseline.
    #[test]
    fn an_unusable_retry_finishes_fitting_the_last_measured_raster() {
        with_symbol_layout(|layout, cx| {
            // The first retry is measured far too large, so it is retried.
            let large = Scripted::Size(layout.raster.font_size * 2.0);
            let (initial, no_line) =
                fit_arrow(layout, cx, &[Scripted::Real, large, Scripted::NoLine]);
            let (_, no_ink) = fit_arrow(layout, cx, &[Scripted::Real, large, Scripted::NoInk]);
            let (no_line, no_ink) = (no_line.unwrap(), no_ink.unwrap());
            assert!(cx.failure.is_none());
            assert_eq!(no_line.translate, no_ink.translate);
            assert_eq!(no_line.run.baseline, no_ink.run.baseline);
            assert_ne!(no_line.run.baseline, initial.baseline, "the retried raster");
            let ordinary = Vec2::new(
                layout.raster.face_dx,
                layout.raster.baseline - initial.baseline,
            );
            assert_ne!(no_line.translate, ordinary);
            // A first raster without ink is ordinary text.
            let (_, unmeasured) = fit_arrow(layout, cx, &[Scripted::NoInk]);
            let unmeasured = unmeasured.unwrap();
            assert_eq!(unmeasured.translate, ordinary);
            assert!(unmeasured.stretch.is_none());
        });
    }

    #[test]
    fn drawn_boxes_align_to_either_end_or_the_middle_of_their_target() {
        assert_eq!(align(Align::Start, 2.0, 10.0, 4.0), 2.0);
        assert_eq!(align(Align::End, 2.0, 10.0, 4.0), 8.0);
        for centered in [Align::None, Align::Center, Align::Center1] {
            assert_eq!(align(centered, 2.0, 10.0, 4.0), 5.0);
        }
    }

    #[test]
    fn empty_bitmaps_are_not_measured() {
        let glyph = |min: Vec2, size: Vec2| bevy::text::PositionedGlyph {
            position: min + size * 0.5,
            atlas_info: bevy::text::GlyphAtlasInfo {
                texture: AssetId::default(),
                rect: Rect::from_corners(Vec2::ZERO, size),
                offset: Vec2::ZERO,
                is_alpha_mask: false,
            },
            section_index: 0,
            line_index: 0,
        };
        let run = |glyphs| ShapedRun {
            glyphs,
            baseline: 0.0,
            line_box: GlyphBox {
                top: 0.0,
                bottom: 1.0,
            },
            ascent: 1.0,
            descent: 0.0,
            advance: 1.0,
            face: None,
            skew: None,
        };
        // Empty bitmaps on either side would otherwise stretch the box.
        let empty = [
            glyph(Vec2::splat(-50.0), Vec2::new(0.0, 10.0)),
            glyph(Vec2::splat(100.0), Vec2::new(6.0, 0.0)),
        ];
        let valid = glyph(Vec2::new(2.0, 3.0), Vec2::new(4.0, 5.0));
        let mixed = run(vec![empty[0].clone(), valid, empty[1].clone()]);
        assert_eq!(run_bitmaps(&mixed), Some(Rect::new(2.0, 3.0, 6.0, 8.0)));
        assert_eq!(run_bitmaps(&run(empty.to_vec())), None);
    }

    #[test]
    fn slanting_leans_each_row_about_the_baseline() {
        // A stem three rows tall with one row below the baseline.
        let stem = white(&[255; 4]);
        let (pixels, left, width) = slant(&stem, UVec2::new(1, 4), 3, 1.0);
        let alphas: Vec<u8> = pixels.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        assert_eq!((left, width), (-1, 5));
        // Half a pixel off the grid, each row covers two columns by halves.
        let expected = [
            [0, 0, 0, 128, 128],
            [0, 0, 128, 128, 0],
            [0, 128, 128, 0, 0],
            [128, 128, 0, 0, 0],
        ];
        assert_eq!(alphas, expected.concat());
        // Without a slope nothing moves.
        assert_eq!(slant(&stem, UVec2::new(1, 4), 3, 0.0), (stem, 0, 1));
    }

    /// A font without italics still sets them apart: the upright glyph leans,
    /// kept beside the upright one, on the same rows.
    #[test]
    fn italics_of_an_upright_font_are_slanted() {
        with_font_layout(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf"),
            Vec2::new(10.0, 20.0),
            16.0,
            |layout, cx| {
                let mut shapes = ShapeCaches::default();
                let mut atlas = UnifiedGlyphAtlas::default();
                let mut stats = TerminalStats::default();
                let mut context = ShapeContext {
                    layout,
                    cx,
                    shapes: &mut shapes,
                    atlas: &mut atlas,
                    stats: &mut stats,
                };
                let mut shape = |text, face| {
                    let columns = 1;
                    let run = cached_shape(
                        &mut context,
                        Run {
                            text,
                            face,
                            columns,
                        },
                    );
                    let [glyph] = &*run else {
                        panic!("{text:?} is one glyph")
                    };
                    glyph.clone()
                };
                let upright = shape("l", Face::Regular);
                let italic = shape("l", Face::Italic);
                assert_ne!(italic.uv, upright.uv);
                assert!(italic.size.x > upright.size.x);
                assert_eq!(italic.size.y, upright.size.y);
                assert_eq!(italic.offset.y, upright.offset.y);
                // A symbol is drawn as it is, whatever the style.
                assert_eq!(shape("→", Face::Italic).uv, shape("→", Face::Regular).uv);
            },
        );
    }

    #[test]
    fn resampling_averages_premultiplied_areas() {
        // A white opaque texel next to a transparent red one halves to white
        // at half coverage: transparent colour does not bleed in.
        let pixels = [255, 255, 255, 255, 255, 0, 0, 0];
        assert_eq!(
            resample(&pixels, UVec2::new(2, 1), UVec2::ONE),
            vec![255, 255, 255, 128]
        );
        // Enlarging repeats texels; each output keeps its source's value.
        let enlarged = resample(&pixels, UVec2::new(2, 1), UVec2::new(4, 2));
        assert_eq!(
            &enlarged[..16],
            &[
                255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0
            ]
        );
        assert_eq!(enlarged[..16], enlarged[16..]);
        // A fractional step splits a texel between two outputs.
        let thirds = resample(
            &[0, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0],
            UVec2::new(3, 1),
            UVec2::new(2, 1),
        );
        let alpha: Vec<u8> = thirds.iter().skip(3).step_by(4).copied().collect();
        assert_eq!(alpha, [170, 0]);
    }

    #[test]
    fn cache_retires_full_working_sets_and_leaves_oversized_runs_uncached() {
        let style = Face::Regular;
        let mut shapes = ShapeCaches::default();
        let fill = |shapes: &mut ShapeCaches, prefix: &str| {
            for index in 0..MAX_SHAPE_ENTRIES {
                assert!(matches!(
                    shapes.insert(style, &format!("{prefix}-{index}"), 1, Vec::new()),
                    Cow::Borrowed(_)
                ));
            }
        };
        fill(&mut shapes, "first");
        assert!(matches!(
            shapes.insert(style, "overflow", 1, Vec::new()),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            shapes.entries.len(),
            1,
            "a full cache starts a new generation"
        );
        assert_eq!(shapes.lookup(style, "overflow", 1), Some(0));
        // The retired generation still answers, and its run is promoted.
        assert_eq!(shapes.lookup(style, "first-0", 1), Some(1));
        assert_eq!(shapes.lookup(style, "first-0", 1), Some(1));
        assert_eq!(shapes.entries.len(), 2);
        // A second retirement drops the oldest generation.
        fill(&mut shapes, "second");
        assert!(
            shapes.lookup(style, "first-0", 1).is_some(),
            "promoted runs survive"
        );
        assert!(shapes.lookup(style, "first-1", 1).is_none());

        let oversized = "x".repeat(MAX_SHAPE_BYTES + 1);
        let before = shapes.entries.len();
        let excess = shapes.insert(style, &oversized, 1, Vec::new());
        assert!(matches!(excess, Cow::Owned(_)), "the run still renders");
        drop(excess);
        assert_eq!(
            shapes.entries.len(),
            before,
            "an oversized run preserves the working set"
        );
        shapes.clear();
        assert!(shapes.lookup(style, "second-0", 1).is_none());
    }

    fn with_font_layout(
        bytes: &[u8],
        cell_size: Vec2,
        font_size: f32,
        test: impl FnOnce(RunLayout<'_>, &mut TextContext<'_>),
    ) {
        use super::super::metrics::{initial, refine_metrics};
        use super::super::{TerminalPlugin, TextResources};
        use crate::render::{FontFaces, TerminalSizing};
        use bevy::ecs::system::SystemState;
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            bevy::asset::AssetPlugin::default(),
            bevy::text::TextPlugin,
            TerminalPlugin,
        ))
        .init_asset::<Image>();
        let font = app
            .world_mut()
            .resource_mut::<Assets<Font>>()
            .add(Font::from_bytes(bytes.to_vec()));
        for _ in 0..3 {
            app.update();
        }
        let config = TerminalRenderConfig {
            font: FontFaces::regular(font),
            sizing: TerminalSizing::Fixed {
                cell_size,
                font_size,
            },
            ..default()
        };
        let mut resources = SystemState::<TextResources>::new(app.world_mut());
        let mut text = resources.get_mut(app.world_mut()).unwrap();
        let mut cx = text.context();
        let (requested, line_height) = initial(&config, 38.4);
        let raster = refine_metrics(&config, line_height, requested, &mut cx);
        let layout = RunLayout {
            config: &config,
            raster,
            viewport: Vec2::splat(4096.0),
        };
        test(layout, &mut cx);
    }

    #[test]
    fn nonfinite_placement_fails_uncached_and_zero_area_skips_cleanly() {
        with_font_layout(
            include_bytes!("../../../assets/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf"),
            Vec2::new(10.0, 20.0),
            16.0,
            |layout, cx| {
                let run = Run {
                    text: "A",
                    face: Face::Regular,
                    columns: 1,
                };
                // Prewarm Bevy's font atlas with `A`, then corrupt its placement offset.
                assert!(shape_run(run.text, run.face, layout, cx).is_some());
                let mut saved = Vec::new();
                for atlases in cx.font_atlas_set.values_mut() {
                    for atlas in atlases.iter_mut() {
                        for loc in atlas.glyph_to_atlas_index.values_mut() {
                            saved.push(loc.offset);
                            loc.offset.x = f32::INFINITY;
                        }
                    }
                }
                assert!(!saved.is_empty());

                let (mut shapes, mut atlas) =
                    (ShapeCaches::default(), UnifiedGlyphAtlas::default());
                let mut stats = TerminalStats::default();
                let mut context = ShapeContext {
                    layout,
                    cx,
                    shapes: &mut shapes,
                    atlas: &mut atlas,
                    stats: &mut stats,
                };
                assert!(cached_shape(&mut context, run).is_empty());
                assert!(
                    matches!(
                        context.cx.failure,
                        Some(ShapingFailure::AtlasUnavailable { .. })
                    ),
                    "non-finite placement must report failure instead of skipping silently"
                );
                assert_eq!(
                    context.shapes.lookup(run.face, run.text, 1),
                    None,
                    "failed non-finite glyph must not poison the shape cache as blank"
                );

                // Restoring the offset and clearing the failure lets `A` shape normally.
                let mut restore = saved.into_iter();
                for atlases in context.cx.font_atlas_set.values_mut() {
                    for atlas in atlases.iter_mut() {
                        for loc in atlas.glyph_to_atlas_index.values_mut() {
                            loc.offset = restore.next().unwrap();
                        }
                    }
                }
                context.cx.failure = None;
                assert!(!cached_shape(&mut context, run).is_empty());
                assert!(context.shapes.lookup(run.face, run.text, 1).is_some());

                // Injecting a valid 0×1 atlas rectangle skips the zero-area bitmap
                // cleanly, caching an empty entry with no failure or atlas upload.
                for atlases in context.cx.font_atlas_set.values_mut() {
                    for atlas in atlases.iter_mut() {
                        for loc in atlas.glyph_to_atlas_index.values() {
                            atlas.texture_atlas.textures[loc.glyph_index] = URect::new(0, 0, 0, 1);
                        }
                    }
                }
                context.shapes.clear();
                context.atlas.clear();
                assert!(cached_shape(&mut context, run).is_empty());
                assert!(context.cx.failure.is_none());
                assert!(context.atlas.uploads.is_empty());
                assert!(context.shapes.lookup(run.face, run.text, 1).is_some());
            },
        );
    }

    #[test]
    fn nonfinite_stretched_placement_fails_without_caching_blank() {
        with_font_layout(
            include_bytes!("../../../assets/fonts/fidelity/FidelityNerdSymbols.ttf"),
            Vec2::new(11.0, 22.0),
            20.0,
            |layout, cx| {
                let run = Run {
                    text: "\u{e0c0}0",
                    face: Face::Regular,
                    columns: 1,
                };
                // Prewarm both glyphs and confirm the run takes the Stretch branch.
                let shaped = shape_run(run.text, run.face, layout, cx).unwrap();
                assert_eq!(shaped.glyphs.len(), 2);
                let translate = Vec2::new(0.0, layout.raster.baseline - shaped.baseline);
                let fitted = fit_run(run, layout, cx, shaped, translate).unwrap();
                assert!(fitted.stretch.is_some(), "flame must exercise Stretch path");

                // Leave the flame intact and corrupt only the second glyph (`0`) to a
                // 0×1 atlas rect with +Inf placement offset so Stretch crop collapses
                // unless non-finite geometry is rejected before `crop.is_empty()`.
                let target_rect = fitted.run.glyphs[1].atlas_info.rect.as_urect();
                let mut saved = None;
                for atlases in cx.font_atlas_set.values_mut() {
                    for atlas in atlases.iter_mut() {
                        for loc in atlas.glyph_to_atlas_index.values_mut() {
                            if atlas.texture_atlas.textures[loc.glyph_index] == target_rect {
                                saved = Some((
                                    loc.offset,
                                    atlas.texture_atlas.textures[loc.glyph_index],
                                ));
                                loc.offset.x = f32::INFINITY;
                                atlas.texture_atlas.textures[loc.glyph_index] =
                                    URect::new(0, 0, 0, 1);
                            }
                        }
                    }
                }
                let (saved_offset, saved_rect) = saved.expect("second glyph in font atlas");

                let (mut shapes, mut atlas) =
                    (ShapeCaches::default(), UnifiedGlyphAtlas::default());
                let mut stats = TerminalStats::default();
                let mut context = ShapeContext {
                    layout,
                    cx,
                    shapes: &mut shapes,
                    atlas: &mut atlas,
                    stats: &mut stats,
                };
                assert!(cached_shape(&mut context, run).is_empty());
                assert!(
                    matches!(
                        context.cx.failure,
                        Some(ShapingFailure::AtlasUnavailable { .. })
                    ),
                    "non-finite stretched placement must fail closed"
                );
                assert_eq!(
                    context.shapes.lookup(run.face, run.text, 1),
                    None,
                    "failed stretched run must not cache partial or blank glyphs"
                );

                // Restoring the second glyph and clearing failure recovers both glyphs.
                for atlases in context.cx.font_atlas_set.values_mut() {
                    for atlas in atlases.iter_mut() {
                        for loc in atlas.glyph_to_atlas_index.values_mut() {
                            if loc.offset.x.is_infinite() {
                                loc.offset = saved_offset;
                                atlas.texture_atlas.textures[loc.glyph_index] = saved_rect;
                            }
                        }
                    }
                }
                context.cx.failure = None;
                assert_eq!(cached_shape(&mut context, run).len(), 2);
                assert!(context.shapes.lookup(run.face, run.text, 1).is_some());
            },
        );

        // Corrupting only the initial raster before rescaling (`fit_run`) must
        // also fail closed instead of letting a clean retry mask the fault.
        with_font_layout(
            include_bytes!("../../../assets/fonts/fidelity/FidelityNerdSymbols.ttf"),
            Vec2::new(4200.0, 40.0),
            20.0,
            |layout, cx| {
                let run = Run {
                    text: "\u{e0c0}0",
                    face: Face::Regular,
                    columns: 1,
                };
                let initial = shape_run(run.text, run.face, layout, cx).unwrap();
                assert_eq!(initial.glyphs.len(), 2);
                let target_texture = initial.glyphs[1].atlas_info.texture;
                let target_rect = initial.glyphs[1].atlas_info.rect.as_urect();
                let translate = Vec2::new(0.0, layout.raster.baseline - initial.baseline);
                let fitted = fit_run(run, layout, cx, initial, translate).unwrap();
                assert!(fitted.stretch.is_some());
                assert_ne!(
                    fitted.run.glyphs[1].atlas_info.texture, target_texture,
                    "rescaling must select a distinct retry atlas"
                );

                let mut saved = None;
                for atlases in cx.font_atlas_set.values_mut() {
                    for atlas in atlases.iter_mut() {
                        if atlas.texture.id() != target_texture {
                            continue;
                        }
                        for loc in atlas.glyph_to_atlas_index.values_mut() {
                            if atlas.texture_atlas.textures[loc.glyph_index] == target_rect {
                                saved = Some((
                                    loc.offset,
                                    atlas.texture_atlas.textures[loc.glyph_index],
                                ));
                                loc.offset.x = f32::INFINITY;
                                atlas.texture_atlas.textures[loc.glyph_index] =
                                    URect::new(0, 0, 0, 1);
                            }
                        }
                    }
                }
                let (saved_offset, saved_rect) = saved.expect("initial second glyph in atlas");

                let (mut shapes, mut atlas) =
                    (ShapeCaches::default(), UnifiedGlyphAtlas::default());
                let mut stats = TerminalStats::default();
                let mut context = ShapeContext {
                    layout,
                    cx,
                    shapes: &mut shapes,
                    atlas: &mut atlas,
                    stats: &mut stats,
                };
                assert!(cached_shape(&mut context, run).is_empty());
                assert!(
                    matches!(
                        context.cx.failure,
                        Some(ShapingFailure::AtlasUnavailable { .. })
                    ),
                    "corrupt initial raster must fail closed before rescaling"
                );
                assert_eq!(context.shapes.lookup(run.face, run.text, 1), None);

                for atlases in context.cx.font_atlas_set.values_mut() {
                    for atlas in atlases.iter_mut() {
                        if atlas.texture.id() != target_texture {
                            continue;
                        }
                        for loc in atlas.glyph_to_atlas_index.values_mut() {
                            if loc.offset.x.is_infinite() {
                                loc.offset = saved_offset;
                                atlas.texture_atlas.textures[loc.glyph_index] = saved_rect;
                            }
                        }
                    }
                }
                context.cx.failure = None;
                assert_eq!(cached_shape(&mut context, run).len(), 2);
            },
        );
    }
}
