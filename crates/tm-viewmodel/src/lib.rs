//! UI-independent presentation state machine.
//!
//! The native GPUI shell and the browser shell both drive this same type. It
//! owns the "what is on screen" state (sorting, filtering, selection, dialog,
//! refresh cadence) and emits [`Effect`] values that the shell executes
//! (`sample now`, `send a signal`). Because there is no I/O here, every
//! interaction is a deterministic unit test.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::time::Duration;

mod commands;
mod dashboard;
pub mod filter_input;
mod presets;
pub mod settings;
pub mod settings_policy;
pub mod tabs;
mod trend;

pub use commands::{
    signal_confirmation_note, Command, Effect, PendingKill, StatusMessage, STATUS_PREFIX_ERROR,
    STATUS_PREFIX_INFO,
};
pub use dashboard::Dashboard;
pub use filter_input::{EditOutcome, FilterInput};
pub use presets::{
    filter_preset, FilterPreset, FilterPresetId, FILTER_PRESETS, PRESET_HIGH_CPU_PERCENT,
    PRESET_HIGH_MEMORY_BYTES, PRESET_LARGE_VIRTUAL_MEMORY_BYTES,
};
pub use settings::{ChartStyle, Settings, Theme, SETTINGS_VERSION};
pub use settings_policy::{
    merged_map_with_baseline, parse_document, strip_bom, SettingsDocument, SettingsNotice,
    CORRUPT_BACKUP_LIMIT, MAX_SETTINGS_BYTES,
};
pub use tabs::{TabBarState, ViewTab, DEFAULT_TAB_TITLE, MAX_VIEW_TABS};
pub use trend::{trend_delta, TrendDelta, TrendDirection, TrendUnit};

/// Lowest refresh interval the UI accepts (250 ms).
pub const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
/// Highest refresh interval the UI accepts (10 s).
pub const MAX_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// Default refresh interval (1 s).
pub const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_millis(1_000);
/// Number of chart samples kept (two minutes at the default cadence).
pub const HISTORY_CAPACITY: usize = 120;
