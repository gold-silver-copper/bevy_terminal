use std::sync::LazyLock;

use crate::scene::TerminalColor;
use bevy::color::{LinearRgba, Srgba};
use bevy::prelude::Color as BevyColor;

/// Default colors and the 16-color ANSI palette used by the renderer.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalTheme {
    /// Foreground used for [`TerminalColor::Default`].
    pub foreground: BevyColor,
    /// Background used for [`TerminalColor::Default`].
    pub background: BevyColor,
    /// ANSI colors 0 through 15 (normal, then bright).
    pub ansi: [BevyColor; 16],
}

impl Default for TerminalTheme {
    fn default() -> Self {
        Self {
            foreground: BevyColor::srgb_u8(229, 229, 229),
            background: BevyColor::srgb_u8(18, 18, 18),
            ansi: [
                BevyColor::srgb_u8(0, 0, 0),
                BevyColor::srgb_u8(205, 0, 0),
                BevyColor::srgb_u8(0, 205, 0),
                BevyColor::srgb_u8(205, 205, 0),
                BevyColor::srgb_u8(0, 0, 238),
                BevyColor::srgb_u8(205, 0, 205),
                BevyColor::srgb_u8(0, 205, 205),
                BevyColor::srgb_u8(229, 229, 229),
                BevyColor::srgb_u8(127, 127, 127),
                BevyColor::srgb_u8(255, 0, 0),
                BevyColor::srgb_u8(0, 255, 0),
                BevyColor::srgb_u8(255, 255, 0),
                BevyColor::srgb_u8(92, 92, 255),
                BevyColor::srgb_u8(255, 0, 255),
                BevyColor::srgb_u8(0, 255, 255),
                BevyColor::srgb_u8(255, 255, 255),
            ],
        }
    }
}

impl TerminalTheme {
    /// Resolves `color`, using `default` for [`TerminalColor::Default`]:
    /// the per-cell conversion [`Palette`] replaces, kept as its reference.
    #[cfg(test)]
    pub(crate) fn resolve(&self, color: TerminalColor, default: BevyColor) -> BevyColor {
        match color {
            TerminalColor::Default => default,
            TerminalColor::Rgb(red, green, blue) => BevyColor::srgb_u8(red, green, blue),
            TerminalColor::Indexed(index) => self.indexed(index),
        }
    }

    fn indexed(&self, index: u8) -> BevyColor {
        if let Some(&ansi) = self.ansi.get(usize::from(index)) {
            ansi
        } else if let Some(gray) = index.checked_sub(232) {
            let value = 8 + gray * 10;
            BevyColor::srgb_u8(value, value, value)
        } else {
            let offset = index - 16;
            BevyColor::srgb_u8(cube(offset / 36), cube(offset % 36 / 6), cube(offset % 6))
        }
    }
}

const fn cube(component: u8) -> u8 {
    if component == 0 {
        0
    } else {
        55 + component * 40
    }
}

/// A colour in the two forms the scene uses: linear for drawing, sRGB for
/// dimming (which mixes in sRGB space).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Resolved {
    pub(crate) linear: LinearRgba,
    srgba: Srgba,
}

impl Resolved {
    fn new(color: BevyColor) -> Self {
        Self {
            linear: color.to_linear(),
            srgba: color.to_srgba(),
        }
    }

    /// Mixes halfway toward `background` in sRGB space, keeping the alpha.
    pub(crate) fn dim(self, background: Self) -> Self {
        let (foreground, background) = (self.srgba, background.srgba);
        let srgba = Srgba::new(
            foreground.red.mul_add(0.5, background.red * 0.5),
            foreground.green.mul_add(0.5, background.green * 0.5),
            foreground.blue.mul_add(0.5, background.blue * 0.5),
            foreground.alpha,
        );
        Self {
            linear: srgba.into(),
            srgba,
        }
    }
}

/// A theme with every colour resolved once, so cells resolve theirs by
/// table lookup instead of converting sRGB to linear per cell. The
/// conversions are Bevy's own, so the results are bit-identical.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Palette {
    pub(crate) foreground: Resolved,
    pub(crate) background: Resolved,
    indexed: [Resolved; 256],
    channels: &'static [f32; 256],
}

/// Linear value of each 8-bit sRGB channel value, for true colours. It does
/// not depend on the theme, so every palette shares it.
static CHANNELS: LazyLock<[f32; 256]> =
    LazyLock::new(|| std::array::from_fn(|value| Srgba::gamma_function(value as f32 / 255.0)));

impl Palette {
    pub(crate) fn new(theme: &TerminalTheme) -> Self {
        Self {
            foreground: Resolved::new(theme.foreground),
            background: Resolved::new(theme.background),
            indexed: std::array::from_fn(|index| Resolved::new(theme.indexed(index as u8))),
            channels: &CHANNELS,
        }
    }

    /// Resolves `color` straight to linear RGBA (skipping sRGB work when not
    /// dimming), using `default` for [`TerminalColor::Default`].
    #[inline]
    pub(crate) fn resolve_linear(&self, color: TerminalColor, default: LinearRgba) -> LinearRgba {
        match color {
            TerminalColor::Default => default,
            TerminalColor::Indexed(index) => self
                .indexed
                .get(usize::from(index))
                .map_or(default, |resolved| resolved.linear),
            TerminalColor::Rgb(red, green, blue) => {
                let channels = self.channels;
                let [r, g, b] = [red, green, blue].map(|value| {
                    channels
                        .get(usize::from(value))
                        .copied()
                        .unwrap_or_default()
                });
                LinearRgba::new(r, g, b, 1.0)
            }
        }
    }

    /// Resolves `color`, using `default` for [`TerminalColor::Default`].
    #[inline]
    pub(crate) fn resolve(&self, color: TerminalColor, default: Resolved) -> Resolved {
        match color {
            TerminalColor::Default => default,
            TerminalColor::Indexed(index) => self
                .indexed
                .get(usize::from(index))
                .copied()
                .unwrap_or(default),
            TerminalColor::Rgb(red, green, blue) => {
                let channels = self.channels;
                let [r, g, b] = [red, green, blue].map(|value| {
                    channels
                        .get(usize::from(value))
                        .copied()
                        .unwrap_or_default()
                });
                Resolved {
                    linear: LinearRgba::new(r, g, b, 1.0),
                    srgba: Srgba::rgb_u8(red, green, blue),
                }
            }
        }
    }
}

impl Default for Palette {
    fn default() -> Self {
        Self::new(&TerminalTheme::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(color: BevyColor) -> (u8, u8, u8) {
        let color = color.to_srgba();
        (
            (color.red * 255.0).round() as u8,
            (color.green * 255.0).round() as u8,
            (color.blue * 255.0).round() as u8,
        )
    }

    #[test]
    fn indexed_colors_cover_palette_cube_and_grayscale() {
        let theme = TerminalTheme::default();
        assert_eq!(
            theme.resolve(TerminalColor::Indexed(1), BevyColor::NONE),
            theme.ansi[1]
        );
        assert_eq!(
            rgb(theme.resolve(TerminalColor::Indexed(16), BevyColor::NONE)),
            (0, 0, 0)
        );
        assert_eq!(
            rgb(theme.resolve(TerminalColor::Indexed(196), BevyColor::NONE)),
            (255, 0, 0)
        );
        assert_eq!(
            rgb(theme.resolve(TerminalColor::Indexed(232), BevyColor::NONE)),
            (8, 8, 8)
        );
        assert_eq!(
            rgb(theme.resolve(TerminalColor::Indexed(255), BevyColor::NONE)),
            (238, 238, 238)
        );
    }

    #[test]
    fn default_uses_the_contextual_color() {
        let theme = TerminalTheme::default();
        let palette = Palette::new(&theme);
        let default = palette.resolve(TerminalColor::Default, palette.foreground);
        assert_eq!(default.linear, theme.foreground.to_linear());
    }

    /// The tables must reproduce the per-cell conversions they replace
    /// bit for bit, or pixels would change.
    #[test]
    fn palette_tables_match_bevys_conversions_bit_for_bit() {
        let mut theme = TerminalTheme::default();
        // Palette entries of any colour space, as a theme may use.
        theme.ansi[3] = BevyColor::linear_rgba(0.2, 0.4, 0.6, 0.8);
        theme.ansi[4] = BevyColor::hsla(200.0, 0.5, 0.4, 1.0);
        let palette = Palette::new(&theme);
        use bevy::color::ColorToComponents;
        let bits = |color: LinearRgba| color.to_f32_array().map(f32::to_bits);
        for value in 0..=255u8 {
            let color = TerminalColor::Rgb(value, 255 - value, value / 3);
            let expected = theme.resolve(color, BevyColor::NONE);
            let resolved = palette.resolve(color, palette.foreground);
            assert_eq!(
                bits(resolved.linear),
                bits(expected.to_linear()),
                "{color:?}"
            );
            assert_eq!(resolved.srgba, expected.to_srgba(), "{color:?}");
            let color = TerminalColor::Indexed(value);
            let expected = theme.resolve(color, BevyColor::NONE);
            let resolved = palette.resolve(color, palette.foreground);
            assert_eq!(
                bits(resolved.linear),
                bits(expected.to_linear()),
                "{color:?}"
            );
            assert_eq!(resolved.srgba, expected.to_srgba(), "{color:?}");
        }
        // Dimming mixes in sRGB, as the replaced `Color` code did.
        let (fg, bg) = (theme.ansi[4], BevyColor::srgb_u8(18, 40, 90));
        let (f, b) = (fg.to_srgba(), bg.to_srgba());
        let expected = BevyColor::srgba(
            f.red.mul_add(0.5, b.red * 0.5),
            f.green.mul_add(0.5, b.green * 0.5),
            f.blue.mul_add(0.5, b.blue * 0.5),
            f.alpha,
        );
        let dimmed = Resolved::new(fg).dim(Resolved::new(bg));
        assert_eq!(bits(dimmed.linear), bits(expected.to_linear()));
    }
}
