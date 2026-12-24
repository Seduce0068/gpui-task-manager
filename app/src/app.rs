//! Native GPUI shell: window, overview cards, process table and details panel.
//!
//! The shell is intentionally thin. All presentation decisions that can be
//! tested live in `tm-viewmodel`; this file only renders [`Dashboard`] state and
//! forwards user intentions as [`Command`] values. The `SystemProbe` is kept
//! behind an `Arc<Mutex<...>>` and is only touched from the GPUI background
//! executor, so the UI thread never blocks on `/proc` reads.

mod actions;
mod details;
mod input;
mod model;
mod overlays;
mod overview;
mod processes;
mod render;
mod runtime;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_icons;
#[cfg(test)]
mod tests_snapshots;
#[cfg(test)]
mod ui_snapshot;
mod views;

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use tm_core::demo::DemoProbe;
use tm_core::format;
use tm_core::{PlatformInfo, ProcessKey, ProcessStatus, Signal, SortKey, SystemProbe};
use tm_viewmodel::{
    Command, Dashboard, EditOutcome, Effect, FilterInput, TabBarState, ViewTab,
    DEFAULT_REFRESH_INTERVAL,
};

use crate::app_icons::{AppIconCache, AppIconCategory};
use crate::settings::Settings;
use crate::theme::*;
use crate::ui::{
    action_button, card, kv, metric_bar, pie_chart_with_legend, pill, section_title, sparkline,
    PieSlice,
};
use crate::updater::{self, UpdateStatus};

use model::*;

/// Native application state.
pub struct TaskManagerApp {
    dashboard: Dashboard,
    probe: SharedProbe,
    /// Lock-free share of the native probe's window-visibility cell.
    ///
    /// Captured from the concrete `NativeProbe` before it is boxed behind
    /// `dyn SystemProbe`, so `apply_window_visibility` is one atomic store
    /// and never takes `probe`'s mutex on the UI thread. `None` for the
    /// demo / failed backends, which have no native cell to update.
    window_visibility_handle: Option<tm_platform::WindowVisibilityHandle>,
    sampling_in_flight: bool,
    filter_editing: bool,
    /// 絞り込み欄の編集状態（IME の未確定文字列を含む）。
    ///
    /// 確定済み文字列だけを `dashboard` に反映する。IME からの UTF-16 編集は
    /// すべて [`EntityInputHandler`] 経由でここを通る。
    filter_input: FilterInput,
    show_help: bool,
    settings_snapshot: Option<SettingsSnapshot>,
    settings_error: Option<&'static str>,
    tabs: TabBarState,
    context_menu: Option<input::ContextMenuState>,
    app_icon_cache: AppIconCache,
    show_app_icons: bool,
    group_by_type: bool,
    apps_group_collapsed: bool,
    bg_group_collapsed: bool,
    chart_style: ChartStyle,
    nav_section: NavSection,
    sidebar_collapsed: bool,
    disk_read_history: VecDeque<f32>,
    disk_write_history: VecDeque<f32>,
    gpu_history: VecDeque<f32>,
    update_status: UpdateStatus,
    focus_region: input::FocusRegion,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    demo_mode: bool,
    redact: bool,
    /// Cached overview/status summary keyed by `(Dashboard::summary_generation(), self.redact)`.
    summary_cache: Option<SummaryCache>,
    /// The native probe could not be created: no synthetic data is substituted,
    /// the persistent startup error stays visible and sampling is suppressed so
    /// a transient "probe is not available" message cannot replace it (R3-S02B).
    probe_unavailable: bool,
}

/// Startup window-visibility value shared by the probe and the dashboard (R3-A).
///
/// Both sides must begin from the same value so the plan embedded in the first
/// snapshot agrees with the view-model. Focus-driven Hidden/Visible tracking is
/// deliberately out of scope for this change.
fn startup_window_visibility() -> tm_core::WindowVisibility {
    tm_core::WindowVisibility::Visible
}

/// Makes the startup default explicit on the concrete probe before it is
/// erased behind `dyn SystemProbe` (the trait cannot be widened in this scope).
fn init_native_visibility(probe: &mut tm_platform::NativeProbe) {
    probe.set_window_visibility(startup_window_visibility());
}

/// Process-lifetime cache of `HOME` and `USER`/`LOGNAME` used by redaction.
///
/// Reading the environment once avoids repeated `std::env::var` lookups across
/// every redacted cell, overview field and export call.
static REDACTION_ENV: OnceLock<(String, String)> = OnceLock::new();

fn resolve_redaction_env(lookup: impl Fn(&str) -> Option<String>) -> (String, String) {
    let home = lookup("HOME").unwrap_or_default();
    let user = lookup("USER")
        .filter(|value| !value.is_empty())
        .or_else(|| lookup("LOGNAME").filter(|value| !value.is_empty()))
        .unwrap_or_default();
    (home, user)
}

pub(crate) fn cached_redaction_env() -> &'static (String, String) {
    REDACTION_ENV.get_or_init(|| resolve_redaction_env(|key| std::env::var(key).ok()))
}

/// Whether a signal button must be interactive for the selected process.
///
/// Kept pure so the per-signal capability gate can be regression-tested without
/// a GPUI window. `protected` is the view model's PID 1 / self safety rule;
/// button ids (`signal-term`, `signal-kill`, `signal-stop`, `signal-cont`) stay
/// unchanged so existing DOM hooks keep working.
fn signal_enabled(platform: &PlatformInfo, protected: bool, signal: Signal) -> bool {
    !protected && platform.supports_signal(signal)
}

fn overlay_text(message: impl Into<String>, color: u32) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_sm()
                .text_color(rgb(on_fill_text_color(color, palette().base)))
                .child(message.into()),
        )
}

fn app_icon_color(category: AppIconCategory) -> u32 {
    match category {
        AppIconCategory::Browser => palette().blue,
        AppIconCategory::Terminal => palette().green,
        AppIconCategory::Editor => palette().mauve,
        AppIconCategory::Chat => palette().yellow,
        AppIconCategory::Media => palette().red,
        AppIconCategory::System => palette().subtext,
        AppIconCategory::Service => palette().muted,
        AppIconCategory::Generic => palette().text,
    }
}

fn status_color(status: ProcessStatus) -> u32 {
    match status {
        ProcessStatus::Running => palette().green,
        ProcessStatus::Sleeping => palette().subtext,
        ProcessStatus::Idle => palette().muted,
        ProcessStatus::Stopped => palette().yellow,
        ProcessStatus::Zombie => palette().red,
        ProcessStatus::Tracing => palette().mauve,
        ProcessStatus::Unknown => palette().dim,
    }
}

/// Only active or abnormal scheduler states get a pill badge in the table so
/// sleeping/idle rows do not create a wall of identical grey pills.
fn status_uses_pill(status: ProcessStatus) -> bool {
    matches!(
        status,
        ProcessStatus::Running
            | ProcessStatus::Stopped
            | ProcessStatus::Zombie
            | ProcessStatus::Tracing
    )
}

/// Rendered numeric columns are right-aligned in both the table header and process rows.
fn is_numeric_column(key: SortKey) -> bool {
    matches!(
        key,
        SortKey::Cpu | SortKey::Memory | SortKey::Pid | SortKey::Threads
    )
}
