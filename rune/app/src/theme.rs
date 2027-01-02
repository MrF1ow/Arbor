//! Theme tokens, fonts, and layout constants ported from `desktop/src/index.css`.
//!
//! B46: the active theme comes solely from `settings.json`'s `appearance` plus the OS dark-mode
//! flag; there is no separate UI-store theme key.

use arbor_core::settings::Appearance;
use rune::Color;
use rune_core::color::srgb_decode;

fn rgb(r: u8, g: u8, b: u8) -> Color {
    rgba(r, g, b, 0xFF)
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color {
        r: srgb_decode(f32::from(r) / 255.0),
        g: srgb_decode(f32::from(g) / 255.0),
        b: srgb_decode(f32::from(b) / 255.0),
        a: f32::from(a) / 255.0,
    }
}

/// Bundled Inter (400, 500, 600) and JetBrains Mono (400) WOFF2 faces.
/// Licences live beside the files in `rune/app/assets/fonts/`.
pub static FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/inter-latin-400-normal.woff2"),
    include_bytes!("../assets/fonts/inter-latin-500-normal.woff2"),
    include_bytes!("../assets/fonts/inter-latin-600-normal.woff2"),
    include_bytes!("../assets/fonts/jetbrains-mono-latin-400-normal.woff2"),
];

pub const FONT_SANS: &str = "Inter";
pub const FONT_MONO: &str = "JetBrains Mono";

/// Arbor mark PNGs for light and dark surfaces.
pub static ARBOR_MARK_LIGHT: &[u8] = include_bytes!("../assets/arbor-mark.png");
pub static ARBOR_MARK_DARK: &[u8] = include_bytes!("../assets/arbor-mark-dark.png");

/// Window & shell layout dimensions (points, matching `desktop/src/index.css`).
pub const WINDOW_DEFAULT_SIZE: (f32, f32) = (1100.0, 760.0);
pub const WINDOW_MIN_SIZE: (f32, f32) = (760.0, 520.0);
pub const HEADER_HEIGHT: f32 = 52.0;
pub const SIDEBAR_WIDTH: f32 = 236.0;
pub const MOBILE_BREAKPOINT: f32 = 768.0;
pub const SIDEBAR_DEFAULT_HIDE_BREAKPOINT: f32 = 1024.0;
pub const LOG_DEFAULT_HEIGHT: f32 = 220.0;
pub const LOG_MIN_HEIGHT: f32 = 120.0;
pub const LOG_MAX_HEIGHT_RATIO: f32 = 0.6;
pub const LOG_RESIZE_STEP: f32 = 16.0;
pub const LOG_RESIZE_STEP_FAST: f32 = 40.0;

pub const RADIUS_SM: f32 = 6.0;
pub const RADIUS_MD: f32 = 8.0;
pub const RADIUS_LG: f32 = 12.0;
#[allow(dead_code)]
pub const RADIUS_XL: f32 = 16.0;
pub const RADIUS_PILL: f32 = 999.0;

/// Full semantic palette for either light or dark mode.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub dark: bool,
    pub background: Color,
    pub foreground: Color,
    pub card: Color,
    pub card_foreground: Color,
    pub popover: Color,
    pub popover_foreground: Color,
    pub sidebar: Color,
    pub sidebar_foreground: Color,
    pub muted: Color,
    pub muted_foreground: Color,
    pub faint_foreground: Color,
    pub primary: Color,
    pub primary_hover: Color,
    pub primary_foreground: Color,
    pub accent: Color,
    pub accent_foreground: Color,
    pub highlight: Color,
    pub surface_inverse: Color,
    pub text_inverse: Color,
    pub selected: Color,
    pub border: Color,
    pub input: Color,
    pub ring: Color,
    pub success: Color,
    pub destructive: Color,
    pub destructive_hover: Color,
    pub destructive_surface: Color,
    pub success_surface: Color,
    pub warning_surface: Color,
    pub warning_foreground: Color,
    pub info: Color,
    pub backdrop: Color,
    pub course_palette: [Color; 8],
}

impl Theme {
    /// Resolves light/dark strictly from `settings.json` `appearance` and the OS dark-mode flag.
    pub fn resolve_dark(appearance: Appearance, system_dark: bool) -> bool {
        match appearance {
            Appearance::System => system_dark,
            Appearance::Light => false,
            Appearance::Dark => true,
        }
    }

    pub fn for_appearance(appearance: Appearance, system_dark: bool) -> Self {
        if Self::resolve_dark(appearance, system_dark) {
            Self::dark()
        } else {
            Self::light()
        }
    }

    pub fn light() -> Self {
        Self {
            dark: false,
            background: rgb(0xFA, 0xFA, 0xF8),
            foreground: rgb(0x18, 0x18, 0x1B),
            card: rgb(0xFF, 0xFF, 0xFF),
            card_foreground: rgb(0x18, 0x18, 0x1B),
            popover: rgb(0xFF, 0xFF, 0xFF),
            popover_foreground: rgb(0x18, 0x18, 0x1B),
            sidebar: rgb(0xF6, 0xF5, 0xF2),
            sidebar_foreground: rgb(0x18, 0x18, 0x1B),
            muted: rgb(0xF3, 0xF3, 0xF0),
            muted_foreground: rgb(0x52, 0x52, 0x5B),
            faint_foreground: rgb(0x8E, 0x8E, 0x95),
            primary: rgb(0x4D, 0x62, 0x45),
            primary_hover: rgb(0x3F, 0x52, 0x38),
            primary_foreground: rgb(0xFF, 0xFF, 0xFF),
            accent: rgb(0xE8, 0xEE, 0xE6),
            accent_foreground: rgb(0x34, 0x47, 0x2E),
            highlight: rgb(0xEA, 0xF0, 0xE8),
            surface_inverse: rgb(0x18, 0x18, 0x1B),
            text_inverse: rgb(0xFA, 0xFA, 0xF8),
            selected: rgba(0x4D, 0x62, 0x45, 0x1A), // 10%
            border: rgb(0xE5, 0xE5, 0xE1),
            input: rgb(0xE5, 0xE5, 0xE1),
            ring: rgb(0x4D, 0x62, 0x45),
            success: rgb(0x3D, 0x7A, 0x4A),
            destructive: rgb(0xB8, 0x3B, 0x33),
            destructive_hover: rgb(0x9E, 0x30, 0x29),
            destructive_surface: rgb(0xFB, 0xEC, 0xEB),
            success_surface: rgb(0xEB, 0xF4, 0xED),
            warning_surface: rgb(0xFC, 0xF3, 0xE3),
            warning_foreground: rgb(0x92, 0x5A, 0x12),
            info: rgb(0x2E, 0x61, 0x8F),
            backdrop: rgba(0x14, 0x14, 0x16, 0x52), // 32%
            course_palette: [
                rgb(0x4D, 0x62, 0x45), // olive
                rgb(0x8A, 0x62, 0x40), // bark
                rgb(0xA6, 0x5E, 0x4E), // clay
                rgb(0x45, 0x6B, 0x8A), // sky
                rgb(0x7A, 0x55, 0x7D), // plum
                rgb(0x9C, 0x7C, 0x38), // sand
                rgb(0x4F, 0x63, 0x75), // slate
                rgb(0x3E, 0x7A, 0x6E), // moss
            ],
        }
    }

    pub fn dark() -> Self {
        Self {
            dark: true,
            background: rgb(0x14, 0x14, 0x16),
            foreground: rgb(0xEC, 0xEC, 0xEA),
            card: rgb(0x1A, 0x1A, 0x1D),
            card_foreground: rgb(0xEC, 0xEC, 0xEA),
            popover: rgb(0x1A, 0x1A, 0x1D),
            popover_foreground: rgb(0xEC, 0xEC, 0xEA),
            sidebar: rgb(0x17, 0x17, 0x1A),
            sidebar_foreground: rgb(0xEC, 0xEC, 0xEA),
            muted: rgb(0x21, 0x21, 0x25),
            muted_foreground: rgb(0x9C, 0x9C, 0xA4),
            faint_foreground: rgb(0x6D, 0x6D, 0x75),
            primary: rgb(0x8E, 0xAD, 0x82),
            primary_hover: rgb(0x9F, 0xBD, 0x94),
            primary_foreground: rgb(0x14, 0x1A, 0x12),
            accent: rgb(0x24, 0x30, 0x20),
            accent_foreground: rgb(0xC8, 0xDC, 0xC1),
            highlight: rgb(0x21, 0x2B, 0x1E),
            surface_inverse: rgb(0xEC, 0xEC, 0xEA),
            text_inverse: rgb(0x14, 0x14, 0x16),
            selected: rgba(0x8E, 0xAD, 0x82, 0x29), // 16%
            border: rgb(0x29, 0x29, 0x2E),
            input: rgb(0x29, 0x29, 0x2E),
            ring: rgb(0x8E, 0xAD, 0x82),
            success: rgb(0x6C, 0xA8, 0x78),
            destructive: rgb(0xDF, 0x6B, 0x64),
            destructive_hover: rgb(0xE8, 0x80, 0x7A),
            destructive_surface: rgb(0x2F, 0x1B, 0x1B),
            success_surface: rgb(0x1A, 0x2A, 0x1E),
            warning_surface: rgb(0x2E, 0x24, 0x16),
            warning_foreground: rgb(0xE6, 0xB3, 0x6A),
            info: rgb(0x70, 0xA1, 0xCF),
            backdrop: rgba(0x00, 0x00, 0x00, 0x8F), // 56%
            course_palette: [
                rgb(0x8E, 0xAD, 0x82), // olive
                rgb(0xC4, 0x9A, 0x74), // bark
                rgb(0xD4, 0x8E, 0x7E), // clay
                rgb(0x7A, 0xA4, 0xC4), // sky
                rgb(0xB4, 0x8F, 0xB8), // plum
                rgb(0xCF, 0xB0, 0x6B), // sand
                rgb(0x87, 0x9C, 0xB0), // slate
                rgb(0x6F, 0xB3, 0xA6), // moss
            ],
        }
    }

    pub fn course_color(&self, course_name: &str) -> Color {
        let mut hash: u32 = 2166136261;
        for b in course_name.as_bytes() {
            hash ^= u32::from(*b);
            hash = hash.wrapping_mul(16777619);
        }
        self.course_palette[(hash as usize) % self.course_palette.len()]
    }

    #[allow(dead_code)]
    pub fn arbor_mark_bytes(&self) -> &'static [u8] {
        if self.dark {
            ARBOR_MARK_DARK
        } else {
            ARBOR_MARK_LIGHT
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_resolves_only_from_settings_and_system_dark() {
        assert!(!Theme::for_appearance(Appearance::Light, false).dark);
        assert!(!Theme::for_appearance(Appearance::Light, true).dark);
        assert!(Theme::for_appearance(Appearance::Dark, false).dark);
        assert!(Theme::for_appearance(Appearance::Dark, true).dark);
        assert!(!Theme::for_appearance(Appearance::System, false).dark);
        assert!(Theme::for_appearance(Appearance::System, true).dark);
    }

    #[test]
    fn bundled_fonts_and_marks_are_non_empty() {
        assert_eq!(FONTS.len(), 4);
        for bytes in FONTS {
            assert!(bytes.starts_with(b"wOF2"));
        }
        assert!(ARBOR_MARK_LIGHT.starts_with(b"\x89PNG"));
        assert!(ARBOR_MARK_DARK.starts_with(b"\x89PNG"));
    }
}
