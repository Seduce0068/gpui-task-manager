//! Palette and small presentational helpers for the browser shell.
//!
//! The colours mirror the native shell's tokens (`app/src/theme.rs`). They are
//! duplicated as `const`s on purpose: the wasm crate must not depend on the
//! native app crate, which pulls in `gpui-kit`. Six variants are provided —
//! **Dark**, **Light**, **WarmLight**, **Nord**, **HighContrastDark**, and
//! **HighContrastLight** — and the active one is selected at runtime by
//! [`set_theme`] and read via [`palette`].

use std::sync::atomic::{AtomicU8, Ordering};

use tm_viewmodel::Theme;

/// Full colour palette for one theme variant.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub base: u32,
    pub mantle: u32,
    pub surface: u32,
    pub surface_hi: u32,
    pub text: u32,
    pub subtext: u32,
    pub muted: u32,
    pub dim: u32,
    pub blue: u32,
    pub green: u32,
    pub yellow: u32,
    pub red: u32,
    pub mauve: u32,
    pub teal: u32,
    pub peach: u32,
}

/// Catppuccin Mocha (dark).
pub const DARK: Palette = Palette {
    base: 0x11111b,
    mantle: 0x181825,
    surface: 0x313244,
    surface_hi: 0x45475a,
    text: 0xcdd6f4,
    subtext: 0xa6adc8,
    muted: 0x7f849c,
    dim: 0x585b70,
    blue: 0x89b4fa,
    green: 0xa6e3a1,
    yellow: 0xf9e2af,
    red: 0xf38ba8,
    mauve: 0xcba6f7,
    teal: 0x94e2d5,
    peach: 0xfab387,
};

/// High-contrast light palette mirroring `app/src/theme.rs`: white cards
/// (`mantle`) on a cool-grey canvas (`base`), with semantic accents tuned to
/// clear WCAG AA (4.5:1) on both `base` and `mantle`.
pub const LIGHT: Palette = Palette {
    base: 0xf3f5f9,
    mantle: 0xffffff,
    surface: 0xdbe0ea,
    surface_hi: 0xc5ccd9,
    text: 0x1e2433,
    subtext: 0x3b4254,
    muted: 0x555e70,
    dim: 0x626c80,
    blue: 0x1d5fd6,
    green: 0x187334,
    yellow: 0x8f5400,
    red: 0xc41c3b,
    mauve: 0x7230d6,
    teal: 0x0b6e72,
    peach: 0xb54405,
};

/// Warm paper light palette mirroring `app/src/theme.rs`.
pub const WARM_LIGHT: Palette = Palette {
    base: 0xf5f0e6,
    mantle: 0xfffdf8,
    surface: 0xe6dfd1,
    surface_hi: 0xd5cbb8,
    text: 0x241e18,
    subtext: 0x453b31,
    muted: 0x5c5044,
    dim: 0x675a4d,
    blue: 0x1b56b8,
    green: 0x1e6b34,
    yellow: 0x8a5100,
    red: 0xb82234,
    mauve: 0x6e32b8,
    teal: 0x0e686b,
    peach: 0xa64208,
};

/// Arctic blue-grey dark palette inspired by Nord, mirroring `app/src/theme.rs`.
pub const NORD: Palette = Palette {
    base: 0x242933,
    mantle: 0x2e3440,
    surface: 0x3b4252,
    surface_hi: 0x4c566a,
    text: 0xeceff4,
    subtext: 0xd8dee9,
    muted: 0xabb6c8,
    dim: 0x9aa6ba,
    blue: 0x88c0d0,
    green: 0xa3be8c,
    yellow: 0xebcb8b,
    red: 0xf08c96,
    mauve: 0xc9a8d8,
    teal: 0x8fbcbb,
    peach: 0xe8a586,
};

/// High-contrast dark palette targeting WCAG AAA (7.0:1), mirroring `app/src/theme.rs`.
pub const HIGH_CONTRAST_DARK: Palette = Palette {
    base: 0x000000,
    mantle: 0x0e1116,
    surface: 0x1c212b,
    surface_hi: 0x2d3545,
    text: 0xffffff,
    subtext: 0xe6edf3,
    muted: 0xc2ccd8,
    dim: 0xa6b2c2,
    blue: 0x79c0ff,
    green: 0x7ee787,
    yellow: 0xffdf5d,
    red: 0xff8a8a,
    mauve: 0xd2a8ff,
    teal: 0x56e4d5,
    peach: 0xffa657,
};

/// High-contrast light palette targeting WCAG AAA (7.0:1), mirroring `app/src/theme.rs`.
pub const HIGH_CONTRAST_LIGHT: Palette = Palette {
    base: 0xf2f4f8,
    mantle: 0xffffff,
    surface: 0xd8dde8,
    surface_hi: 0xbac3d4,
    text: 0x000000,
    subtext: 0x1a202c,
    muted: 0x2d3748,
    dim: 0x3b4557,
    blue: 0x0041a8,
    green: 0x085722,
    yellow: 0x6b3b00,
    red: 0x990f24,
    mauve: 0x4f189c,
    teal: 0x005256,
    peach: 0x852c00,
};

static CURRENT_THEME: AtomicU8 = AtomicU8::new(0);

/// Returns the currently active theme.
pub fn theme() -> Theme {
    match CURRENT_THEME.load(Ordering::Relaxed) {
        1 => Theme::Light,
        2 => Theme::WarmLight,
        3 => Theme::Nord,
        4 => Theme::HighContrastDark,
        5 => Theme::HighContrastLight,
        _ => Theme::Dark,
    }
}

/// Switches the active theme at runtime.
pub fn set_theme(t: Theme) {
    let value = match t {
        Theme::Dark => 0u8,
        Theme::Light => 1u8,
        Theme::WarmLight => 2u8,
        Theme::Nord => 3u8,
        Theme::HighContrastDark => 4u8,
        Theme::HighContrastLight => 5u8,
    };
    CURRENT_THEME.store(value, Ordering::Relaxed);
}

/// Returns the palette for any specific [`Theme`] variant.
pub const fn palette_for(t: Theme) -> &'static Palette {
    match t {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
        Theme::WarmLight => &WARM_LIGHT,
        Theme::Nord => &NORD,
        Theme::HighContrastDark => &HIGH_CONTRAST_DARK,
        Theme::HighContrastLight => &HIGH_CONTRAST_LIGHT,
    }
}

/// Returns the palette for the currently active theme.
pub fn palette() -> &'static Palette {
    palette_for(theme())
}

pub const WCAG_AA_NORMAL: f64 = 4.5;
pub const WCAG_AAA_NORMAL: f64 = 7.0;

/// Linearises one 8-bit sRGB channel for WCAG relative-luminance math.
///
/// Pure integer-in / float-out helper: no theme state is consulted.
fn linearize(channel: u8) -> f64 {
    let value = f64::from(channel) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.x relative luminance of an `0xRRGGBB` colour, in `0.0..=1.0`.
pub fn relative_luminance(color: u32) -> f64 {
    let r = linearize(((color >> 16) & 0xff) as u8);
    let g = linearize(((color >> 8) & 0xff) as u8);
    let b = linearize((color & 0xff) as u8);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG 2.x contrast ratio between two `0xRRGGBB` colours, in `1.0..=21.0`.
///
/// Symmetric by construction; which colour is "foreground" does not matter.
pub fn contrast_ratio(a: u32, b: u32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// High-contrast foreground for text drawn on a filled `bg`.
///
/// Keeps the caller's `fg` when it already clears [`WCAG_AA_NORMAL`]; otherwise
/// picks whichever of near-black / near-white has more contrast on `bg`. This
/// keeps `base`-coloured text on light accent fills legible without changing
/// the palette or the caller's colour semantics.
pub fn on_fill_text_color(fg: u32, bg: u32) -> u32 {
    if contrast_ratio(fg, bg) >= WCAG_AA_NORMAL {
        return fg;
    }
    const NEAR_BLACK: u32 = 0x11111b;
    const NEAR_WHITE: u32 = 0xffffff;
    if contrast_ratio(NEAR_WHITE, bg) >= contrast_ratio(NEAR_BLACK, bg) {
        NEAR_WHITE
    } else {
        NEAR_BLACK
    }
}

/// Readable foreground for the status bar, which is filled with `mantle`.
///
/// `dim` is intentionally *not* used: on dark `mantle` it is only ~2.6:1,
/// well below WCAG AA. `subtext` keeps the muted visual intent while clearing
/// 4.5:1 on every variant; `on_fill_text_color` is the final guard so a future
/// palette tweak cannot silently regress the status bar again.
pub fn status_message_color() -> u32 {
    let p = palette();
    on_fill_text_color(p.subtext, p.mantle)
}

/// Readable foreground for a filled settings-command button (`active` state).
///
/// The fill is `surface` and the accent is `blue`. In the light variant
/// blue-on-surface is ~3.18:1, so the same `on_fill_text_color` guard used by
/// `widgets::pill` promotes the text to a readable colour.
pub fn filled_button_text_color(fg: u32, bg: u32) -> u32 {
    on_fill_text_color(fg, bg)
}

/// Height of one process table row (shared by the virtual list and the header).
pub const ROW_HEIGHT: f32 = 30.0;

/// Colour for a 0..=100 utilisation value: green → yellow → red.
pub fn usage_color(percent: f32) -> u32 {
    let p = palette();
    if percent >= 85.0 {
        p.red
    } else if percent >= 60.0 {
        p.yellow
    } else {
        p.green
    }
}

/// UTC clock label for a Unix timestamp (no timezone dependency in wasm).
pub fn format_clock(unix_secs: u64) -> String {
    let seconds_of_day = unix_secs % 86_400;
    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    use super::*;

    /// Serialises the tests that read or mutate the process-global theme.
    static THEME_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Holds `THEME_TEST_LOCK` for the whole test and restores the theme that
    /// was active when it was created. Restoration runs from `Drop`, so the
    /// global theme is left untouched even if the test panics.
    struct ThemeGuard {
        original: Theme,
        // Held until after `Drop::drop` restores `original`; field order matters.
        _lock: MutexGuard<'static, ()>,
    }

    impl ThemeGuard {
        fn new() -> Self {
            // Recover from a poisoned lock so one panicking test does not
            // cascade into unrelated theme tests.
            let lock = match THEME_TEST_LOCK.lock() {
                Ok(lock) => lock,
                Err(poisoned) => poisoned.into_inner(),
            };
            Self {
                original: theme(),
                _lock: lock,
            }
        }
    }

    impl Drop for ThemeGuard {
        fn drop(&mut self) {
            set_theme(self.original);
        }
    }

    #[test]
    fn clock_formats_utc_time_of_day() {
        assert_eq!(format_clock(0), "00:00:00 UTC");
        assert_eq!(format_clock(3_661), "01:01:01 UTC");
        assert_eq!(format_clock(86_399), "23:59:59 UTC");
    }

    #[test]
    fn usage_colours_follow_thresholds() {
        let _theme_guard = ThemeGuard::new();
        let p = palette();
        assert_eq!(usage_color(0.0), p.green);
        assert_eq!(usage_color(59.9), p.green);
        assert_eq!(usage_color(60.0), p.yellow);
        assert_eq!(usage_color(85.0), p.red);
    }

    #[test]
    fn light_theme_differs_from_dark() {
        assert_ne!(DARK.base, LIGHT.base);
        assert_ne!(DARK.text, LIGHT.text);
    }

    #[test]
    fn set_theme_switches_palette() {
        let _theme_guard = ThemeGuard::new();
        for variant in Theme::ALL {
            set_theme(variant);
            assert_eq!(theme(), variant);
            assert_eq!(palette().base, palette_for(variant).base);
        }
    }

    #[test]
    fn wcag_contrast_helpers_are_pure_and_symmetric() {
        assert_eq!(relative_luminance(0x000000), 0.0);
        assert!((relative_luminance(0xffffff) - 1.0).abs() < 1e-9);
        let black_white = contrast_ratio(0x000000, 0xffffff);
        assert!((black_white - 21.0).abs() < 1e-9, "{black_white}");
        assert!((contrast_ratio(0xffffff, 0x000000) - black_white).abs() < 1e-9);
        assert!((contrast_ratio(0x12345678, 0x12345678) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn dark_status_text_on_mantle_meets_wcag_aa() {
        // The status bar is filled with `mantle`. Pin `dim` on `mantle` as a
        // known-bad pair so a future refactor cannot reintroduce it (~2.6:1),
        // and pin the tokens that are safe to draw there at 4.5:1.
        assert!(
            contrast_ratio(DARK.dim, DARK.mantle) < WCAG_AA_NORMAL,
            "dim on dark mantle must stay marked as unreadable"
        );
        for (name, fg) in [
            ("text", DARK.text),
            ("subtext", DARK.subtext),
            ("muted", DARK.muted),
            ("dim-corrected", on_fill_text_color(DARK.dim, DARK.mantle)),
        ] {
            let ratio = contrast_ratio(fg, DARK.mantle);
            assert!(
                ratio >= WCAG_AA_NORMAL,
                "DARK {name} on mantle: {ratio:.2}:1 < {WCAG_AA_NORMAL}:1"
            );
        }
        let _theme_guard = ThemeGuard::new();
        for expected in Theme::ALL {
            set_theme(expected);
            let p = palette();
            let ratio = contrast_ratio(status_message_color(), p.mantle);
            assert!(
                ratio >= WCAG_AA_NORMAL,
                "{expected:?} status_message_color on mantle: {ratio:.2}:1"
            );
        }
    }

    #[test]
    fn light_and_nord_semantic_colours_preserve_hue_on_base_and_mantle() {
        for variant in [
            Theme::Light,
            Theme::WarmLight,
            Theme::Nord,
            Theme::HighContrastDark,
            Theme::HighContrastLight,
        ] {
            let p = palette_for(variant);
            for (bg_name, bg) in [("base", p.base), ("mantle", p.mantle)] {
                for (fg_name, fg) in [
                    ("text", p.text),
                    ("subtext", p.subtext),
                    ("muted", p.muted),
                    ("dim", p.dim),
                    ("blue", p.blue),
                    ("green", p.green),
                    ("yellow", p.yellow),
                    ("red", p.red),
                    ("mauve", p.mauve),
                    ("teal", p.teal),
                    ("peach", p.peach),
                ] {
                    let ratio = contrast_ratio(fg, bg);
                    assert!(
                        ratio >= WCAG_AA_NORMAL,
                        "{variant:?} {fg_name} ({fg:06x}) on {bg_name} ({bg:06x}) is {ratio:.2}:1"
                    );
                    assert_eq!(on_fill_text_color(fg, bg), fg);
                }
            }
        }
    }

    #[test]
    fn high_contrast_presets_clear_wcag_aaa_on_base_and_mantle() {
        for variant in [Theme::HighContrastDark, Theme::HighContrastLight] {
            let p = palette_for(variant);
            for (bg_name, bg) in [("base", p.base), ("mantle", p.mantle)] {
                for (fg_name, fg) in [
                    ("text", p.text),
                    ("subtext", p.subtext),
                    ("muted", p.muted),
                    ("dim", p.dim),
                    ("blue", p.blue),
                    ("green", p.green),
                    ("yellow", p.yellow),
                    ("red", p.red),
                    ("mauve", p.mauve),
                    ("teal", p.teal),
                    ("peach", p.peach),
                ] {
                    let ratio = contrast_ratio(fg, bg);
                    assert!(
                        ratio >= WCAG_AAA_NORMAL,
                        "{variant:?} {fg_name} ({fg:06x}) on {bg_name} ({bg:06x}) is {ratio:.2}:1"
                    );
                }
            }
        }
    }

    #[test]
    fn light_blue_on_surface_is_promoted_to_wcag_aa() {
        // Settings modal active button: blue on surface stays below WCAG AA before correction.
        assert!(contrast_ratio(LIGHT.blue, LIGHT.surface) < WCAG_AA_NORMAL);
        let fg = filled_button_text_color(LIGHT.blue, LIGHT.surface);
        let ratio = contrast_ratio(fg, LIGHT.surface);
        assert!(
            ratio >= WCAG_AA_NORMAL,
            "LIGHT blue-on-surface corrected to {fg:06x}: {ratio:.2}:1"
        );
    }

    #[test]
    fn on_fill_text_color_clears_wcag_aa_on_every_light_fill() {
        for (name, fill) in [
            ("blue", LIGHT.blue),
            ("green", LIGHT.green),
            ("yellow", LIGHT.yellow),
            ("red", LIGHT.red),
            ("mauve", LIGHT.mauve),
            ("teal", LIGHT.teal),
            ("peach", LIGHT.peach),
            ("surface_hi", LIGHT.surface_hi),
        ] {
            let fg = on_fill_text_color(LIGHT.base, fill);
            let ratio = contrast_ratio(fg, fill);
            assert!(
                ratio >= WCAG_AA_NORMAL,
                "LIGHT {name} fill {fill:06x}: {fg:06x} gives {ratio:.2}:1"
            );
        }
    }

    #[test]
    fn every_palette_colour_is_corrected_to_wcag_aa_on_every_surface() {
        // Exhaustive computed check (no hard-coded ratios): every text token
        // the shells can draw with, on every background token they draw on,
        // in every variant, must clear AA once `on_fill_text_color` guards it.
        // The shells apply exactly this guard at their text sites, so this
        // enumeration is the contract those sites rely on.
        let mut min_ratio = f64::INFINITY;
        let mut min_pair = String::new();
        for variant in Theme::ALL {
            let p = palette_for(variant);
            let foregrounds: [(&str, u32); 12] = [
                ("base", p.base),
                ("text", p.text),
                ("subtext", p.subtext),
                ("muted", p.muted),
                ("dim", p.dim),
                ("blue", p.blue),
                ("green", p.green),
                ("yellow", p.yellow),
                ("red", p.red),
                ("mauve", p.mauve),
                ("teal", p.teal),
                ("peach", p.peach),
            ];
            let backgrounds: [(&str, u32); 4] = [
                ("base", p.base),
                ("mantle", p.mantle),
                ("surface", p.surface),
                ("surface_hi", p.surface_hi),
            ];
            for (fg_name, fg) in foregrounds {
                for (bg_name, bg) in backgrounds {
                    let corrected = on_fill_text_color(fg, bg);
                    let ratio = contrast_ratio(corrected, bg);
                    if ratio < min_ratio {
                        min_ratio = ratio;
                        min_pair = format!("{variant:?} {fg_name} on {bg_name}");
                    }
                    assert!(
                        ratio >= WCAG_AA_NORMAL,
                        "{variant:?} {fg_name} ({fg:06x}) on {bg_name} ({bg:06x}): \
                         guarded {corrected:06x} gives {ratio:.2}:1"
                    );
                }
            }
        }
        assert!(
            min_ratio >= WCAG_AA_NORMAL,
            "weakest corrected pair {min_pair} is {min_ratio:.2}:1"
        );
    }
}
