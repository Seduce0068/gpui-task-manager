//! Persisted presentation preferences, shared by the native and browser shells.
//!
//! Only presentation state is stored: refresh interval, sort key/direction and
//! details-panel visibility. Process data, filters, host names and tokens are
//! deliberately **not** persisted.
//!
//! The shells own the storage medium (a JSON file on native, `localStorage` in
//! the browser); this module owns the schema so both stay compatible.

use serde::{Deserialize, Serialize};
use tm_core::SortSpec;

use crate::{MAX_REFRESH_INTERVAL, MIN_REFRESH_INTERVAL};

/// Available colour themes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Theme {
    /// Dark theme (Catppuccin Mocha).
    #[default]
    Dark,
    /// High-contrast light theme (cool-grey canvas with white cards).
    Light,
    /// Warm paper light theme (ivory canvas with soft warm-white cards).
    WarmLight,
    /// Arctic blue-grey dark theme inspired by Nord.
    Nord,
    /// High-contrast dark theme targeting WCAG AAA legibility.
    HighContrastDark,
    /// High-contrast light theme targeting WCAG AAA legibility.
    HighContrastLight,
}

impl Theme {
    /// All supported themes in UI display / cycling order.
    pub const ALL: [Theme; 6] = [
        Theme::Dark,
        Theme::Light,
        Theme::WarmLight,
        Theme::Nord,
        Theme::HighContrastDark,
        Theme::HighContrastLight,
    ];

    /// Short Japanese display label used on theme buttons and selectors.
    pub const fn label(self) -> &'static str {
        match self {
            Theme::Dark => "ダーク",
            Theme::Light => "ライト",
            Theme::WarmLight => "ウォームライト",
            Theme::Nord => "Nord",
            Theme::HighContrastDark => "ハイコントラスト(暗)",
            Theme::HighContrastLight => "ハイコントラスト(明)",
        }
    }

    /// Stable lowercase ASCII slug used in DOM proof strings and diagnostics.
    pub const fn slug(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::WarmLight => "warm-light",
            Theme::Nord => "nord",
            Theme::HighContrastDark => "high-contrast-dark",
            Theme::HighContrastLight => "high-contrast-light",
        }
    }

    /// Next theme in [`Theme::ALL`] order, wrapping around to [`Theme::Dark`].
    pub const fn next(self) -> Self {
        match self {
            Theme::Dark => Theme::Light,
            Theme::Light => Theme::WarmLight,
            Theme::WarmLight => Theme::Nord,
            Theme::Nord => Theme::HighContrastDark,
            Theme::HighContrastDark => Theme::HighContrastLight,
            Theme::HighContrastLight => Theme::Dark,
        }
    }

    /// Returns `true` when the theme uses a light background surface.
    pub const fn is_light(self) -> bool {
        matches!(
            self,
            Theme::Light | Theme::WarmLight | Theme::HighContrastLight
        )
    }
}

/// Overview chart rendering style.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ChartStyle {
    /// Traditional time-series sparklines and per-core bar meters.
    #[default]
    Bar,
    /// Donut pie charts showing current resource breakdowns.
    Pie,
}

impl ChartStyle {
    /// Returns the opposite chart style.
    pub const fn toggle(self) -> Self {
        match self {
            Self::Bar => Self::Pie,
            Self::Pie => Self::Bar,
        }
    }

    /// Short Japanese display label used on toolbar and settings buttons.
    pub const fn button_label(self) -> &'static str {
        match self {
            Self::Bar => "棒グラフ",
            Self::Pie => "円グラフ",
        }
    }
}

/// Current settings schema version.
pub const SETTINGS_VERSION: u32 = 2;

/// Persisted presentation preferences.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Schema version, so future migrations can recognise old files.
    pub version: u32,
    /// Refresh interval in milliseconds.
    pub interval_ms: u64,
    /// Sort column and direction.
    pub sort: SortSpec,
    /// Whether the details panel is visible.
    pub details_visible: bool,
    /// Whether the process table is shown as a process tree.
    pub tree_view: bool,
    /// Colour theme.
    pub theme: Theme,
    /// Whether application icons are shown in the process table.
    pub show_app_icons: bool,
    /// Whether processes are grouped into Applications / Background sections.
    pub group_by_type: bool,
    /// Overview chart display style (bar or pie).
    pub chart_style: ChartStyle,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            interval_ms: 1_000,
            sort: SortSpec::default(),
            details_visible: true,
            tree_view: false,
            theme: Theme::Dark,
            show_app_icons: true,
            group_by_type: true,
            chart_style: ChartStyle::Bar,
        }
    }
}

impl Settings {
    /// Clamps values into the range the view-model accepts.
    pub fn normalized(mut self) -> Self {
        self.version = SETTINGS_VERSION;
        let minimum = MIN_REFRESH_INTERVAL.as_millis() as u64;
        let maximum = MAX_REFRESH_INTERVAL.as_millis() as u64;
        self.interval_ms = self.interval_ms.clamp(minimum, maximum);
        self
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use tm_core::{SortDirection, SortKey};

    #[test]
    fn defaults_match_the_documented_values() {
        let settings = Settings::default();
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(settings.interval_ms, 1_000);
        assert_eq!(settings.sort.key, SortKey::Cpu);
        assert!(settings.details_visible);
        assert!(!settings.tree_view);
        assert_eq!(settings.theme, Theme::Dark);
        assert!(settings.show_app_icons);
        assert!(settings.group_by_type);
        assert_eq!(settings.chart_style, ChartStyle::Bar);
    }

    #[test]
    fn normalization_clamps_the_interval_and_sets_the_version() {
        let settings = Settings {
            version: 0,
            interval_ms: 1,
            ..Settings::default()
        }
        .normalized();
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(
            settings.interval_ms,
            MIN_REFRESH_INTERVAL.as_millis() as u64
        );

        let settings = Settings {
            interval_ms: u64::MAX,
            ..Settings::default()
        }
        .normalized();
        assert_eq!(
            settings.interval_ms,
            MAX_REFRESH_INTERVAL.as_millis() as u64
        );
    }

    #[test]
    fn json_round_trip_keeps_the_schema_stable() {
        let settings = Settings {
            version: SETTINGS_VERSION,
            interval_ms: 2_000,
            sort: SortSpec {
                key: SortKey::Memory,
                direction: SortDirection::Descending,
            },
            details_visible: false,
            tree_view: true,
            theme: Theme::Light,
            show_app_icons: false,
            group_by_type: false,
            chart_style: ChartStyle::Pie,
        };
        let json = serde_json::to_string(&settings).expect("serialize");
        assert!(json.contains("\"interval_ms\":2000"), "{json}");
        assert!(json.contains("\"tree_view\":true"), "{json}");
        assert!(json.contains("\"show_app_icons\":false"), "{json}");
        assert!(json.contains("\"group_by_type\":false"), "{json}");
        assert!(json.contains("\"chart_style\":\"Pie\""), "{json}");
        let restored: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored, settings);
    }

    #[test]
    fn theme_presets_round_trip_cycle_and_have_unique_metadata() {
        let mut slugs = HashSet::new();
        let mut labels = HashSet::new();
        let mut cursor = Theme::Dark;

        for expected in Theme::ALL {
            assert_eq!(cursor, expected);
            assert!(!expected.label().is_empty());
            assert!(
                slugs.insert(expected.slug()),
                "duplicate slug: {}",
                expected.slug()
            );
            assert!(
                labels.insert(expected.label()),
                "duplicate label: {}",
                expected.label()
            );

            let settings = Settings {
                theme: expected,
                ..Settings::default()
            };
            let json = serde_json::to_string(&settings).expect("serialize theme");
            let restored: Settings = serde_json::from_str(&json).expect("deserialize theme");
            assert_eq!(restored.theme, expected);

            cursor = cursor.next();
        }

        // Full cycle returns to Dark.
        assert_eq!(cursor, Theme::Dark);
        assert!(!Theme::Dark.is_light());
        assert!(!Theme::Nord.is_light());
        assert!(!Theme::HighContrastDark.is_light());
        assert!(Theme::Light.is_light());
        assert!(Theme::WarmLight.is_light());
        assert!(Theme::HighContrastLight.is_light());
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let restored: Settings = serde_json::from_str("{\"interval_ms\":3000}").expect("partial");
        assert_eq!(restored.interval_ms, 3_000);
        assert_eq!(restored.sort, SortSpec::default());
        assert!(restored.details_visible);
        // Fields added in schema v2 must fall back too (v1 files have neither).
        assert!(!restored.tree_view);
        assert_eq!(restored.theme, Theme::Dark);
        assert!(restored.show_app_icons);
        assert!(restored.group_by_type);
        assert_eq!(restored.chart_style, ChartStyle::Bar);
    }

    #[test]
    fn unknown_fields_are_ignored_for_forward_compatibility() {
        let restored: Settings = serde_json::from_str(
            "{\"version\":1,\"interval_ms\":1500,\"sort\":{\"key\":\"Pid\",\"direction\":\"Ascending\"},\"details_visible\":false,\"future\":42}",
        )
        .expect("forward compatible");
        assert_eq!(restored.interval_ms, 1_500);
        assert!(!restored.details_visible);
    }

    #[test]
    fn chart_style_toggles_and_round_trips() {
        assert_eq!(ChartStyle::default(), ChartStyle::Bar);
        assert_eq!(ChartStyle::Bar.toggle(), ChartStyle::Pie);
        assert_eq!(ChartStyle::Pie.toggle(), ChartStyle::Bar);
        assert_eq!(ChartStyle::Bar.button_label(), "棒グラフ");
        assert_eq!(ChartStyle::Pie.button_label(), "円グラフ");

        for style in [ChartStyle::Bar, ChartStyle::Pie] {
            let settings = Settings {
                chart_style: style,
                ..Settings::default()
            };
            let json = serde_json::to_string(&settings).expect("serialize chart_style");
            let restored: Settings = serde_json::from_str(&json).expect("deserialize chart_style");
            assert_eq!(restored.chart_style, style);
        }
    }
}
