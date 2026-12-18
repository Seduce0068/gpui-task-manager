//! Palette and layout tokens for the native shell.
//!
//! Two variants are provided: **Dark** (Catppuccin Mocha) and **Light**
//! (high-contrast light surface hierarchy with white cards on a cool-grey
//! canvas and WCAG AA-compliant accent tokens).  The active variant is
//! controlled at runtime via [`set_theme`] / [`theme`] and is reflected in
//! every colour lookup through [`palette`].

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

/// High-contrast light palette: white cards (`mantle`) on a cool-grey canvas
/// (`base`), with accent and muted tokens tuned to clear WCAG AA (4.5:1) on
/// both `base` and `mantle` so semantic colours are preserved instead of
/// falling back to black.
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

static CURRENT_THEME: AtomicU8 = AtomicU8::new(0);

/// Returns the currently active theme.
pub fn theme() -> Theme {
    match CURRENT_THEME.load(Ordering::Relaxed) {
        1 => Theme::Light,
        _ => Theme::Dark,
    }
}

/// Switches the active theme at runtime.
pub fn set_theme(t: Theme) {
    let value = match t {
        Theme::Dark => 0u8,
        Theme::Light => 1u8,
    };
    CURRENT_THEME.store(value, Ordering::Relaxed);
}

/// Returns the palette for the currently active theme.
pub fn palette() -> &'static Palette {
    match theme() {
        Theme::Dark => &DARK,
        Theme::Light => &LIGHT,
    }
}

// ---------------------------------------------------------------------------
// Backward-compatible constants removed: use `palette()` for theme-aware colours.
// ---------------------------------------------------------------------------

pub const WCAG_AA_NORMAL: f64 = 4.5;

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

/// Readable foreground for a filled settings-command button (`active` state).
///
/// The fill is `surface` and the accent is `blue`. In the light variant
/// blue-on-surface is below WCAG AA, so the same [`on_fill_text_color`] guard
/// used by [`crate::ui::pill`] promotes the text to a readable colour. This is
/// the native counterpart of the browser shell helper of the same name, so
/// both shells correct the fill in exactly the same way.
pub fn filled_button_text_color(fg: u32, bg: u32) -> u32 {
    on_fill_text_color(fg, bg)
}

// ---------------------------------------------------------------------------
// Backward-compatible constants removed: use `palette()` for theme-aware colours.
// ---------------------------------------------------------------------------

/// Height of one process table row, shared by the virtual list and the header.
pub const ROW_HEIGHT: f32 = 30.0;

/// Resident memory threshold above which a process row is tinted as elevated (512 MiB).
pub const MEMORY_ELEVATED_BYTES: u64 = 512 * 1024 * 1024;
/// Resident memory threshold above which a process row is tinted as high (2 GiB).
pub const MEMORY_HIGH_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// CPU threshold above which a process cell receives an elevated tint and emphasis.
pub const CPU_ELEVATED_PERCENT: f32 = 25.0;
/// Overview utilisation threshold above which [`usage_color`] switches to yellow.
pub const CPU_WARNING_PERCENT: f32 = 60.0;
/// Utilisation threshold above which both overview and process cells switch to red.
pub const CPU_HIGH_PERCENT: f32 = 85.0;

/// Colour for a 0..=100 overview utilisation value: green → yellow → red.
pub fn usage_color(percent: f32) -> u32 {
    let p = palette();
    if percent >= CPU_HIGH_PERCENT {
        p.red
    } else if percent >= CPU_WARNING_PERCENT {
        p.yellow
    } else {
        p.green
    }
}

/// Foreground colour for a process-table CPU cell, aligned with [`cpu_cell_bg`]
/// thresholds so elevated (`>= 25%`) cells pair yellow text with the yellow
/// tint and high (`>= 85%`) cells pair red text with the red tint.
pub fn cpu_cell_color(percent: f32) -> u32 {
    let p = palette();
    if percent >= CPU_HIGH_PERCENT {
        p.red
    } else if percent >= CPU_ELEVATED_PERCENT {
        p.yellow
    } else {
        p.green
    }
}

/// Colour for a process resident-memory value: subtext → yellow → red.
pub fn memory_usage_color(bytes: u64) -> u32 {
    let p = palette();
    if bytes >= MEMORY_HIGH_BYTES {
        p.red
    } else if bytes >= MEMORY_ELEVATED_BYTES {
        p.yellow
    } else {
        p.subtext
    }
}

/// Subtle heat-tint background for high-CPU process cells on unselected rows.
pub fn cpu_cell_bg(percent: f32, selected: bool) -> Option<u32> {
    if selected || !percent.is_finite() || percent < CPU_ELEVATED_PERCENT {
        return None;
    }
    let high = percent >= CPU_HIGH_PERCENT;
    Some(match (theme(), high) {
        (Theme::Light, true) => 0xfde8ec,
        (Theme::Light, false) => 0xfef4dc,
        (Theme::Dark, true) => 0x351c28,
        (Theme::Dark, false) => 0x322a1b,
    })
}

/// Subtle heat-tint background for high-memory process cells on unselected rows.
pub fn memory_cell_bg(bytes: u64, selected: bool) -> Option<u32> {
    if selected || bytes < MEMORY_ELEVATED_BYTES {
        return None;
    }
    let high = bytes >= MEMORY_HIGH_BYTES;
    Some(match (theme(), high) {
        (Theme::Light, true) => 0xfde8ec,
        (Theme::Light, false) => 0xfef4dc,
        (Theme::Dark, true) => 0x351c28,
        (Theme::Dark, false) => 0x322a1b,
    })
}

/// UTC clock label for a Unix timestamp (no timezone dependency).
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

    /// Serialises tests that read or mutate the process-global theme.
    static THEME_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Restores the active theme on drop even if a test panics.
    struct ThemeGuard {
        original: Theme,
        _lock: MutexGuard<'static, ()>,
    }

    impl ThemeGuard {
        fn new() -> Self {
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
        let _guard = ThemeGuard::new();
        let p = palette();
        assert_eq!(usage_color(0.0), p.green);
        assert_eq!(usage_color(59.9), p.green);
        assert_eq!(usage_color(CPU_WARNING_PERCENT), p.yellow);
        assert_eq!(usage_color(CPU_HIGH_PERCENT), p.red);
    }

    #[test]
    fn cpu_cell_colours_align_with_heat_tint_thresholds() {
        let _guard = ThemeGuard::new();
        let p = palette();
        assert_eq!(cpu_cell_color(0.0), p.green);
        assert_eq!(cpu_cell_color(24.9), p.green);
        assert_eq!(cpu_cell_color(CPU_ELEVATED_PERCENT), p.yellow);
        assert_eq!(cpu_cell_color(CPU_HIGH_PERCENT), p.red);
    }

    #[test]
    fn memory_usage_colours_follow_thresholds() {
        let _guard = ThemeGuard::new();
        let p = palette();
        assert_eq!(memory_usage_color(0), p.subtext);
        assert_eq!(memory_usage_color(MEMORY_ELEVATED_BYTES - 1), p.subtext);
        assert_eq!(memory_usage_color(MEMORY_ELEVATED_BYTES), p.yellow);
        assert_eq!(memory_usage_color(MEMORY_HIGH_BYTES), p.red);
    }

    #[test]
    fn heat_tints_only_apply_to_elevated_unselected_cells() {
        let _guard = ThemeGuard::new();
        assert_eq!(cpu_cell_bg(10.0, false), None);
        assert_eq!(cpu_cell_bg(90.0, true), None);
        assert_eq!(cpu_cell_bg(f32::NAN, false), None);
        assert!(cpu_cell_bg(30.0, false).is_some());
        assert!(cpu_cell_bg(90.0, false).is_some());

        assert_eq!(memory_cell_bg(128 * 1024 * 1024, false), None);
        assert_eq!(memory_cell_bg(MEMORY_HIGH_BYTES, true), None);
        assert!(memory_cell_bg(MEMORY_ELEVATED_BYTES, false).is_some());
        assert!(memory_cell_bg(MEMORY_HIGH_BYTES, false).is_some());
    }

    #[test]
    fn light_theme_differs_from_dark() {
        assert_ne!(DARK.base, LIGHT.base);
        assert_ne!(DARK.text, LIGHT.text);
    }

    #[test]
    fn set_theme_switches_palette() {
        let _guard = ThemeGuard::new();
        set_theme(tm_viewmodel::Theme::Light);
        assert_eq!(palette().base, LIGHT.base);
        set_theme(tm_viewmodel::Theme::Dark);
        assert_eq!(palette().base, DARK.base);
    }

    #[test]
    fn light_semantic_colours_preserve_hue_on_base_and_mantle() {
        // Light theme accent and muted tokens must clear WCAG AA on both base
        // (table rows) and mantle (cards) so `on_fill_text_color` preserves
        // semantic colour coding instead of collapsing everything to black.
        for (bg_name, bg) in [("base", LIGHT.base), ("mantle", LIGHT.mantle)] {
            for (fg_name, fg) in [
                ("text", LIGHT.text),
                ("subtext", LIGHT.subtext),
                ("muted", LIGHT.muted),
                ("dim", LIGHT.dim),
                ("blue", LIGHT.blue),
                ("green", LIGHT.green),
                ("yellow", LIGHT.yellow),
                ("red", LIGHT.red),
                ("mauve", LIGHT.mauve),
                ("teal", LIGHT.teal),
                ("peach", LIGHT.peach),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= WCAG_AA_NORMAL,
                    "LIGHT {fg_name} ({fg:06x}) on {bg_name} ({bg:06x}) is {ratio:.2}:1 (< {WCAG_AA_NORMAL})"
                );
                assert_eq!(
                    on_fill_text_color(fg, bg),
                    fg,
                    "LIGHT {fg_name} on {bg_name} unexpectedly fell back"
                );
            }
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
    fn filled_button_text_color_clears_wcag_aa_on_both_surface_fills() {
        // The accent is genuinely unsafe before correction in the light theme,
        // so this proves the guard does work rather than passing fg through.
        assert!(contrast_ratio(LIGHT.blue, LIGHT.surface) < WCAG_AA_NORMAL);
        for (name, p) in [("DARK", DARK), ("LIGHT", LIGHT)] {
            let fg = filled_button_text_color(p.blue, p.surface);
            let ratio = contrast_ratio(fg, p.surface);
            assert!(
                ratio >= WCAG_AA_NORMAL,
                "{name} filled button: {fg:06x} on {surface:06x} gives {ratio:.2}:1",
                surface = p.surface
            );
        }
    }

    #[test]
    fn every_palette_colour_is_corrected_to_wcag_aa_on_every_surface() {
        // Exhaustive computed check (no hard-coded ratios): every text token
        // the shells can draw with, on every background token they draw on,
        // in both variants, must clear AA once `on_fill_text_color` guards it.
        // The shells apply exactly this guard at their text sites, so this
        // enumeration is the contract those sites rely on.
        let mut min_ratio = f64::INFINITY;
        let mut min_pair = String::new();
        for (variant, p) in [("DARK", &DARK), ("LIGHT", &LIGHT)] {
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
                        min_pair = format!("{variant} {fg_name} on {bg_name}");
                    }
                    assert!(
                        ratio >= WCAG_AA_NORMAL,
                        "{variant} {fg_name} ({fg:06x}) on {bg_name} ({bg:06x}): \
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
