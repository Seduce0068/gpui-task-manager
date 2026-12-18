//! Native GPUI shell: window, overview cards, process table and details panel.
//!
//! The shell is intentionally thin. All presentation decisions that can be
//! tested live in `tm-viewmodel`; this file only renders [`Dashboard`] state and
//! forwards user intentions as [`Command`] values. The `SystemProbe` is kept
//! behind an `Arc<Mutex<...>>` and is only touched from the GPUI background
//! executor, so the UI thread never blocks on `/proc` reads.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use tm_core::demo::DemoProbe;
use tm_core::format;
use tm_core::{PlatformInfo, ProcessKey, ProcessStatus, Signal, SortKey, SystemProbe, Timestamp};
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

const COL_CPU: f32 = 76.0;
const COL_MEMORY: f32 = 96.0;
const COL_PID: f32 = 64.0;
const COL_USER: f32 = 104.0;
const COL_STATUS: f32 = 78.0;
const COL_THREADS: f32 = 64.0;
const DETAILS_WIDTH: f32 = 320.0;
const MIN_DETAILS_WIDTH: f32 = 240.0;
const CONTEXT_MENU_WIDTH: f32 = 216.0;
const CONTEXT_MENU_MARGIN: f32 = 8.0;
/// Overview card height aligned with the web shell (260 px) so the system card
/// accommodates host, uptime, process count, 2 disks and up to 3 temperature
/// sensors without overflowing into the toolbar.
const OVERVIEW_CARD_HEIGHT: f32 = 260.0;
/// Viewport width below which overview cards wrap into a 2x2 grid and the
/// filter box / details panel narrow to avoid horizontal clipping.
const NARROW_LAYOUT_WIDTH: f32 = 960.0;
const FILTER_BOX_WIDTH: f32 = 300.0;
const NARROW_FILTER_BOX_WIDTH: f32 = 200.0;
const SIDEBAR_WIDTH_EXPANDED: f32 = 176.0;
const SIDEBAR_WIDTH_COLLAPSED: f32 = 52.0;
const DISK_IO_HISTORY_CAP: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq)]
struct ResponsiveLayout {
    overview_columns: usize,
    filter_box_width: f32,
    details_width: f32,
}

fn responsive_layout(viewport_width: f32) -> ResponsiveLayout {
    let narrow = viewport_width > 0.0 && viewport_width < NARROW_LAYOUT_WIDTH;
    if narrow {
        ResponsiveLayout {
            overview_columns: 2,
            filter_box_width: NARROW_FILTER_BOX_WIDTH,
            details_width: (viewport_width * 0.34).clamp(MIN_DETAILS_WIDTH, DETAILS_WIDTH),
        }
    } else {
        ResponsiveLayout {
            overview_columns: 4,
            filter_box_width: FILTER_BOX_WIDTH,
            details_width: DETAILS_WIDTH,
        }
    }
}

/// Read-only power / sampling / cgroup summary for the status bar (R1-I10..I12).
///
/// All values come from the snapshot's fixed identifiers and labels, which were
/// sanitised at the probe boundary; no host name or user text is added here.
fn power_summary_text(snapshot: Option<&tm_core::SystemSnapshot>) -> String {
    match snapshot {
        Some(snapshot) => format!(
            "電源 {} / {} / cgroup {} グループ",
            snapshot.power.source.label(),
            snapshot.sampling.profile.label(),
            snapshot.cgroups.len()
        ),
        None => "電源 —".to_string(),
    }
}

/// Read-only cgroup grouping row: normalised label plus member count (R1-I12).
fn cgroup_group_text(label: &str, members: usize) -> String {
    format!("{label} — {members} 件")
}

type SharedProbe = Arc<Mutex<Option<Box<dyn SystemProbe>>>>;

/// Startup decision for the native shell (R3-S02B).
///
/// This is the window-side counterpart of the `main.rs` preflight. Both use
/// `tm_core::demo::choose_backend` and `tm_core::demo::probe_failure_message`,
/// so the policy and the wording stay identical across every entry point:
/// `--demo` is the *only* route to synthetic data, and a failed native probe is
/// an explicit error rather than an implicit switch to demo data (R3-S02).
///
/// A failed startup deliberately carries no probe: [`TaskManagerApp`] keeps an
/// empty `SharedProbe`, shows the shared failure message as a persistent status
/// and never displays the DEMO badge.
#[derive(Clone, Debug, PartialEq, Eq)]
enum BackendInit<P> {
    /// Synthetic data, requested explicitly with a validated `--demo`.
    Demo,
    /// Live data from a successfully created native probe.
    Native(P),
    /// The native probe failed; the message is shown as a persistent status.
    Failed(String),
}

impl<P> BackendInit<P> {
    /// Resolves the backend once, without ever creating a native probe for
    /// `--demo` (the same guarantee the GUI preflight gives in `main.rs`).
    fn resolve(demo: bool, native: impl FnOnce() -> Result<P, tm_core::ProbeError>) -> Self {
        match tm_core::demo::choose_backend(demo, native) {
            Ok(tm_core::demo::BackendChoice::Demo) => Self::Demo,
            Ok(tm_core::demo::BackendChoice::Native(probe)) => Self::Native(probe),
            Err(error) => Self::Failed(tm_core::demo::probe_failure_message(&error)),
        }
    }

    /// Persistent startup status to surface in the status bar.
    fn startup_status(&self) -> Option<&str> {
        match self {
            Self::Demo | Self::Native(_) => None,
            Self::Failed(message) => Some(message.as_str()),
        }
    }

    /// Whether the DEMO badge and synthetic data are justified.
    fn is_demo(&self) -> bool {
        matches!(self, Self::Demo)
    }
}

/// Small snapshot of the values the overview and status bar render.
///
/// Cloning these values instead of the whole process list keeps `render` cheap:
/// process rows are built lazily by the virtual list from the live snapshot.
struct Summary {
    cpu_total: f32,
    cores: Vec<f32>,
    load: [f32; 3],
    uptime_secs: u64,
    frequency_mhz: Option<u64>,
    mem_used: u64,
    mem_total: u64,
    mem_percent: f32,
    swap_used: u64,
    swap_total: u64,
    swap_percent: f32,
    rx_rate: u64,
    tx_rate: u64,
    disk_read_rate: u64,
    disk_write_rate: u64,
    process_count: usize,
    visible_count: usize,
    hostname: String,
    kernel: String,
    sampled_at: Option<Timestamp>,
    paused: bool,
    interval_ms: u64,
    disks: Vec<DiskRow>,
    cpu_history: Vec<f32>,
    mem_history: Vec<f32>,
    rx_history: Vec<f32>,
    tx_history: Vec<f32>,
}

struct DiskRow {
    mount: String,
    percent: f32,
    used_bytes: u64,
    total_bytes: u64,
    available_bytes: u64,
    read_rate: u64,
    write_rate: u64,
}

/// Primary navigation sections displayed in the collapsible left sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavSection {
    Processes,
    Performance,
    Storage,
    Network,
}

impl NavSection {
    const ALL: [Self; 4] = [
        Self::Processes,
        Self::Performance,
        Self::Storage,
        Self::Network,
    ];

    const fn id(self) -> &'static str {
        match self {
            Self::Processes => "nav-processes",
            Self::Performance => "nav-performance",
            Self::Storage => "nav-storage",
            Self::Network => "nav-network",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Processes => "プロセス",
            Self::Performance => "パフォーマンス",
            Self::Storage => "ストレージ",
            Self::Network => "ネットワーク",
        }
    }

    const fn badge(self) -> &'static str {
        match self {
            Self::Processes => "P",
            Self::Performance => "G",
            Self::Storage => "S",
            Self::Network => "N",
        }
    }

    fn accent(self) -> u32 {
        match self {
            Self::Processes => palette().blue,
            Self::Performance => palette().mauve,
            Self::Storage => palette().green,
            Self::Network => palette().teal,
        }
    }
}

struct SummaryCache {
    key: (u64, bool),
    summary: Arc<Summary>,
}

/// Overview visualisation style selectable from the top bar and settings modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChartStyle {
    /// Traditional time-series sparklines and per-core bar meters.
    Bar,
    /// Donut pie charts showing current resource breakdowns.
    Pie,
}

impl ChartStyle {
    const fn toggle(self) -> Self {
        match self {
            Self::Bar => Self::Pie,
            Self::Pie => Self::Bar,
        }
    }

    const fn button_label(self) -> &'static str {
        match self {
            Self::Bar => "棒グラフ",
            Self::Pie => "円グラフ",
        }
    }
}

/// Aggregated resource totals for a process group (Applications or Background).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct GroupTotals {
    count: usize,
    cpu_percent: f32,
    memory_bytes: u64,
    threads: u32,
}

impl GroupTotals {
    fn add_process(&mut self, cpu_percent: f32, memory_bytes: u64, threads: Option<u32>) {
        self.count += 1;
        if cpu_percent.is_finite() && cpu_percent > 0.0 {
            self.cpu_percent += cpu_percent;
        }
        self.memory_bytes = self.memory_bytes.saturating_add(memory_bytes);
        self.threads = self.threads.saturating_add(threads.unwrap_or(0));
    }
}

/// Row rendered inside the virtualised process table.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DisplayRow {
    GroupHeader {
        label: &'static str,
        totals: GroupTotals,
    },
    Process {
        visible_index: usize,
    },
}

/// Snapshot of presentation settings captured when the Settings modal opens.
///
/// Enables live preview inside the modal while guaranteeing clean rollback on
/// Cancel or Escape without touching the persisted settings file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SettingsSnapshot {
    theme: tm_viewmodel::Theme,
    interval: Duration,
    details_visible: bool,
    tree_view: bool,
    show_app_icons: bool,
    group_by_type: bool,
    chart_style: ChartStyle,
}

impl SettingsSnapshot {
    fn defaults() -> Self {
        let defaults = Settings::default();
        Self {
            theme: defaults.theme,
            interval: Duration::from_millis(defaults.interval_ms),
            details_visible: defaults.details_visible,
            tree_view: defaults.tree_view,
            show_app_icons: true,
            group_by_type: true,
            chart_style: ChartStyle::Bar,
        }
    }

    fn capture(
        dashboard: &Dashboard,
        theme: tm_viewmodel::Theme,
        show_app_icons: bool,
        group_by_type: bool,
        chart_style: ChartStyle,
    ) -> Self {
        Self {
            theme,
            interval: dashboard.interval(),
            details_visible: dashboard.details_visible(),
            tree_view: dashboard.tree_view(),
            show_app_icons,
            group_by_type,
            chart_style,
        }
    }

    /// Applies this snapshot to `dashboard` without persisting to disk and
    /// returns the theme that should be restored on the shell palette.
    fn apply_to_dashboard(&self, dashboard: &mut Dashboard) -> tm_viewmodel::Theme {
        for command in [
            Command::SetInterval(self.interval),
            Command::SetDetailsVisible(self.details_visible),
            Command::SetTreeView(self.tree_view),
        ] {
            let _ = dashboard.apply(command);
        }
        self.theme
    }
}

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
    context_menu: Option<ContextMenuState>,
    app_icon_cache: AppIconCache,
    show_app_icons: bool,
    group_by_type: bool,
    chart_style: ChartStyle,
    nav_section: NavSection,
    sidebar_collapsed: bool,
    disk_read_history: VecDeque<f32>,
    disk_write_history: VecDeque<f32>,
    update_status: UpdateStatus,
    focus_region: FocusRegion,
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

impl TaskManagerApp {
    /// Creates the application with the requested backend.
    pub fn new(cx: &mut Context<Self>, demo: bool, redact: bool) -> Self {
        // Same policy as the `main.rs` preflight and `--export`: demo data is
        // only ever an explicit `--demo` opt-in. A failed native probe is an
        // error state with no probe and a persistent shared failure message;
        // it must never silently become a demo session (R3-S02 / R3-S02B).
        let backend = BackendInit::resolve(demo, tm_platform::NativeProbe::new);
        let demo_mode = backend.is_demo();
        let startup_status = backend.startup_status().map(str::to_owned);
        let platform = match &backend {
            BackendInit::Demo => PlatformInfo::demo(),
            BackendInit::Native(probe) => probe.platform_info(),
            // Read-only and non-demo: no data, no process control, no DEMO badge.
            BackendInit::Failed(_) => PlatformInfo::native_read_only("収集不可"),
        };
        let mut window_visibility_handle: Option<tm_platform::WindowVisibilityHandle> = None;
        let probe: Option<Box<dyn SystemProbe>> = match backend {
            BackendInit::Demo => Some(Box::new(DemoProbe::new())),
            BackendInit::Native(mut probe) => {
                // Set before boxing: `init_native_visibility` is a concrete
                // probe decision here, not a trait-object call.
                init_native_visibility(&mut probe);
                // Share the visibility cell before boxing so later updates
                // need no lock on the boxed trait object.
                window_visibility_handle = Some(probe.window_visibility_handle());
                Some(Box::new(probe))
            }
            BackendInit::Failed(_) => None,
        };
        let mut dashboard = Dashboard::new(platform, DEFAULT_REFRESH_INTERVAL);
        let had_startup_error = startup_status.is_some();
        if let Some(message) = startup_status {
            // Startup failures must stay visible until the user acts.
            dashboard.set_persistent_status(message);
        }
        let (settings, notice) = crate::settings::load_with_notice();
        // A startup failure takes precedence; otherwise surface a settings
        // load/backup notice as a persistent status message.
        if !had_startup_error {
            if let Some(notice) = notice {
                dashboard.set_persistent_status(notice.text);
            }
        }
        for command in [
            Command::SetInterval(Duration::from_millis(settings.interval_ms)),
            Command::SetSortSpec(settings.sort),
            Command::SetDetailsVisible(settings.details_visible),
            Command::SetTreeView(settings.tree_view),
            // Window visibility is not persisted; align the dashboard with the
            // startup default shared with the probe (R3-A).
            Command::SetWindowVisibility(startup_window_visibility()),
        ] {
            // Restoring settings only changes display state; these commands
            // return no effects today. Check explicitly so a future effect is
            // not silently dropped (R2-C01). The web shell does the same.
            for effect in dashboard.apply(command) {
                match effect {
                    Effect::SampleNow => {}
                    Effect::Signal { .. } => {}
                }
            }
        }
        // Apply persisted theme.
        crate::theme::set_theme(settings.theme);
        Self {
            dashboard,
            probe: Arc::new(Mutex::new(probe)),
            window_visibility_handle,
            sampling_in_flight: false,
            filter_editing: false,
            filter_input: FilterInput::new(),
            show_help: false,
            settings_snapshot: None,
            settings_error: None,
            tabs: TabBarState::new(settings.sort, settings.tree_view, settings.details_visible),
            context_menu: None,
            app_icon_cache: AppIconCache::from_system_env(),
            show_app_icons: true,
            group_by_type: true,
            chart_style: ChartStyle::Bar,
            nav_section: NavSection::Processes,
            sidebar_collapsed: false,
            disk_read_history: VecDeque::with_capacity(DISK_IO_HISTORY_CAP),
            disk_write_history: VecDeque::with_capacity(DISK_IO_HISTORY_CAP),
            update_status: UpdateStatus::Idle,
            focus_region: FocusRegion::Table,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            demo_mode,
            redact,
            summary_cache: None,
            probe_unavailable: had_startup_error,
        }
    }

    /// Focus handle used by the window and by keyboard shortcuts.
    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// Starts the sampling loop and requests the first sample.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.start_timer(cx);
        self.handle_command(Command::Tick, cx);
        self.spawn_ime_debug_hook(cx);
        self.debug_save_settings_once();
    }

    /// Applies one window-visibility value to every consumer in a fixed order:
    /// the probe's shared atomic cell first, then the dashboard, then a
    /// repaint. Used for both the initial GPUI value and every observer event.
    ///
    /// `Command::SetWindowVisibility` is effect-free, so the returned effect
    /// list is intentionally discarded here; the startup loop in `new` still
    /// checks effects explicitly so a future effect is never silently lost
    /// (R2-C01). The probe update is a lock-free atomic store through the
    /// captured [`tm_platform::WindowVisibilityHandle`]: the UI thread never
    /// takes the probe mutex, so a visibility event cannot wait behind a
    /// background sample. The demo / failed backends have no handle and only
    /// the dashboard is updated.
    pub fn apply_window_visibility(
        &mut self,
        visibility: tm_core::WindowVisibility,
        cx: &mut Context<Self>,
    ) {
        if let Some(handle) = &self.window_visibility_handle {
            handle.set_window_visibility(visibility);
        }
        let _ = self
            .dashboard
            .apply(Command::SetWindowVisibility(visibility));
        cx.notify();
    }

    /// デバッグ専用: 設定の保存経路を GUI 操作なしで確認するフック。
    /// `TM_DEBUG_SETTINGS=1` のときだけ動き、通常起動では無効。
    fn debug_save_settings_once(&self) {
        if std::env::var("TM_DEBUG_SETTINGS").as_deref() != Ok("1") {
            return;
        }
        let settings = Settings {
            version: crate::settings::CURRENT_VERSION,
            interval_ms: self.dashboard.interval().as_millis() as u64,
            sort: self.dashboard.sort_spec(),
            details_visible: self.dashboard.details_visible(),
            tree_view: self.dashboard.tree_view(),
            theme: crate::theme::theme(),
        };
        match crate::settings::save(&settings) {
            Ok(()) => eprintln!(
                "TM_DEBUG_SETTINGS: saved interval_ms={} key={:?} direction={:?} details={} path={:?}",
                settings.interval_ms,
                settings.sort.key,
                settings.sort.direction,
                settings.details_visible,
                crate::settings::config_path()
            ),
            Err(error) => eprintln!("TM_DEBUG_SETTINGS: save failed: {error}"),
        }
    }

    fn start_timer(&self, cx: &mut Context<Self>) {
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            // Adaptive sampling may raise the configured cadence on battery or
            // low power (R1-I11). Read it every cycle so the floor follows the
            // newest ingested snapshot without restarting the timer.
            let interval = match this.update(cx, |this, _| this.dashboard.effective_interval()) {
                Ok(interval) => interval,
                Err(_) => break,
            };
            background.timer(interval).await;
            if this
                .update(cx, |this, cx| this.handle_command(Command::Tick, cx))
                .is_err()
            {
                break;
            }
        })
        .detach();
    }

    fn request_sample(&mut self, cx: &mut Context<Self>) {
        // With no probe there is nothing to sample. Keep the persistent startup
        // error visible instead of replacing it with a transient
        // "probe is not available" status on every tick (R3-S02B).
        if self.probe_unavailable || self.sampling_in_flight || self.dashboard.paused() {
            return;
        }
        self.sampling_in_flight = true;
        let probe = self.probe.clone();
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = background
                .spawn(async move {
                    let mut guard = probe
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match guard.as_mut() {
                        Some(probe) => probe.sample(),
                        None => Err(tm_core::ProbeError::Io(
                            "probe is not available".to_string(),
                        )),
                    }
                })
                .await;
            if this
                .update(cx, |this, cx| {
                    this.sampling_in_flight = false;
                    match result {
                        Ok(snapshot) => {
                            let (read_rate, write_rate) = total_disk_io_rates(&snapshot.disks);
                            push_bounded(
                                &mut this.disk_read_history,
                                read_rate as f32,
                                DISK_IO_HISTORY_CAP,
                            );
                            push_bounded(
                                &mut this.disk_write_history,
                                write_rate as f32,
                                DISK_IO_HISTORY_CAP,
                            );
                            let before = this.dashboard.selected_key();
                            this.dashboard.ingest(snapshot);
                            // If ingest had to move the selection (e.g. the
                            // previously selected process disappeared), keep
                            // it on screen. Do not scroll on every sample.
                            if this.dashboard.selected_key() != before {
                                if let Some(position) = this.dashboard.selected_visible_index() {
                                    let display_index =
                                        this.display_row_index_for_visible(position);
                                    this.scroll_handle
                                        .scroll_to_item(display_index, ScrollStrategy::Nearest);
                                }
                            }
                        }
                        Err(error) => this.dashboard.set_status(error.to_string(), true),
                    }
                    cx.notify();
                })
                .is_err()
            {
                // The view was dropped while sampling was in flight; nothing
                // left to do in this terminal callback.
            }
        })
        .detach();
    }

    fn send_signal(&mut self, key: ProcessKey, signal: Signal, cx: &mut Context<Self>) {
        let probe = self.probe.clone();
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = background
                .spawn(async move {
                    let mut guard = probe
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match guard.as_mut() {
                        Some(probe) => probe.control(key, signal),
                        None => Err(tm_core::ControlError::Unsupported),
                    }
                })
                .await;
            if this
                .update(cx, |this, cx| {
                    match result {
                        Ok(()) => this.dashboard.set_status(
                            format!("{} を送信しました（PID {}）", signal.short_label(), key.pid),
                            false,
                        ),
                        Err(error) => this.dashboard.set_status(error.to_string(), true),
                    }
                    this.request_sample(cx);
                    cx.notify();
                })
                .is_err()
            {
                // The view was dropped while the signal was in flight; nothing
                // left to do in this terminal callback.
            }
        })
        .detach();
    }

    fn execute_effects(&mut self, effects: Vec<Effect>, cx: &mut Context<Self>) {
        for effect in effects {
            match effect {
                Effect::SampleNow => self.request_sample(cx),
                Effect::Signal { key, signal } => self.send_signal(key, signal, cx),
            }
        }
    }

    /// Whether applying `command` may scroll the selected row into view.
    ///
    /// Only commands that move the selection or replace the visible row set
    /// qualify. In particular `Command::Tick` (and every other presentation
    /// command) must never steal the scroll position: the 2s sampling tick
    /// would otherwise yank the list back to the selected row while the user
    /// is reading elsewhere. Selection loss after an ingest is handled
    /// separately in `request_sample`, which scrolls only when the selected
    /// key actually changed.
    fn should_scroll_to_selected(command: &Command) -> bool {
        matches!(
            command,
            Command::Select(_)
                | Command::SelectRelative(_)
                | Command::ApplyFilterPreset(_)
                | Command::SetFilterText(_)
                | Command::ClearFilter
        )
    }

    /// Returns the single currently active modal overlay, if any.
    ///
    /// Both keyboard dispatch (`on_key_down`) and visual rendering (`render`)
    /// read from this single source of truth so confirmation dialogs always take
    /// precedence over the help overlay and two modals can never stack.
    fn active_modal(&self) -> Option<ActiveModal> {
        resolve_active_modal(
            self.dashboard.pending_kill().is_some(),
            self.settings_snapshot.is_some(),
            self.show_help,
        )
    }

    /// Opens the settings modal unless a confirmation dialog is active,
    /// capturing a snapshot so live previews can be rolled back on cancel.
    fn open_settings(&mut self, cx: &mut Context<Self>) {
        if self.dashboard.pending_kill().is_none() && self.settings_snapshot.is_none() {
            self.context_menu = None;
            self.show_help = false;
            self.settings_error = None;
            self.settings_snapshot = Some(SettingsSnapshot::capture(
                &self.dashboard,
                crate::theme::theme(),
                self.show_app_icons,
                self.group_by_type,
                self.chart_style,
            ));
            cx.notify();
        }
    }

    /// Commits the live-previewed settings to disk and closes the settings modal
    /// only if persistence succeeds. On failure, preserves the rollback snapshot
    /// and surfaces a redacted error notice inside the modal.
    fn commit_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_snapshot.is_none() {
            return;
        }
        let save_result = self.try_save_settings();
        let _closed = finish_settings_commit(
            &mut self.settings_snapshot,
            &mut self.settings_error,
            save_result,
        );
        cx.notify();
    }

    /// Restores the pre-modal snapshot and closes the settings modal without saving.
    fn cancel_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.settings_snapshot.take() {
            self.settings_error = None;
            let restored_theme = snapshot.apply_to_dashboard(&mut self.dashboard);
            self.show_app_icons = snapshot.show_app_icons;
            self.group_by_type = snapshot.group_by_type;
            self.chart_style = snapshot.chart_style;
            crate::theme::set_theme(restored_theme);
            if !self.dashboard.details_visible() && self.focus_region == FocusRegion::Details {
                self.focus_region = FocusRegion::Table;
            }
            cx.notify();
        }
    }

    /// Previews factory-default presentation settings inside the open modal.
    fn reset_settings_preview(&mut self, cx: &mut Context<Self>) {
        if self.settings_snapshot.is_some() {
            self.settings_error = None;
            let defaults = SettingsSnapshot::defaults();
            let theme = defaults.apply_to_dashboard(&mut self.dashboard);
            self.show_app_icons = defaults.show_app_icons;
            self.group_by_type = defaults.group_by_type;
            self.chart_style = defaults.chart_style;
            crate::theme::set_theme(theme);
            cx.notify();
        }
    }

    fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_status,
            UpdateStatus::Checking | UpdateStatus::Installing { .. }
        ) {
            return;
        }
        self.update_status = UpdateStatus::Checking;
        cx.notify();
        let current = env!("CARGO_PKG_VERSION").to_string();
        let task = cx
            .background_executor()
            .spawn(async move { updater::check_for_update(&current) });
        cx.spawn(async move |this, cx| {
            let status = task.await;
            let _ = this.update(cx, |app, cx| {
                app.update_status = status;
                cx.notify();
            });
        })
        .detach();
    }

    fn install_available_update(&mut self, cx: &mut Context<Self>) {
        let UpdateStatus::Available {
            version,
            asset_url,
            sha256,
        } = self.update_status.clone()
        else {
            return;
        };
        self.update_status = UpdateStatus::Installing {
            version: version.clone(),
        };
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { updater::install_update(&version, &asset_url, &sha256) });
        cx.spawn(async move |this, cx| {
            let status = task.await;
            let _ = this.update(cx, |app, cx| {
                app.update_status = status;
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the help overlay unless a higher-priority modal is open.
    fn open_help(&mut self, cx: &mut Context<Self>) {
        if self.dashboard.pending_kill().is_none() && self.settings_snapshot.is_none() {
            self.context_menu = None;
            self.show_help = true;
            cx.notify();
        }
    }

    fn dismiss_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    fn sync_active_tab(&mut self) {
        self.tabs.sync_active(
            self.dashboard.filter_text(),
            self.dashboard.sort_spec(),
            self.dashboard.tree_view(),
            self.dashboard.details_visible(),
        );
    }

    fn apply_view_tab(&mut self, tab: &ViewTab, cx: &mut Context<Self>) {
        self.context_menu = None;
        if self.filter_editing {
            self.filter_editing = false;
            self.filter_input.unmark();
        }
        self.filter_input.clear();
        if !tab.filter.is_empty() {
            self.filter_input.replace_text(None, &tab.filter);
        }
        let commands = [
            Command::SetFilterText(tab.filter.clone()),
            Command::SetSortSpec(tab.sort_spec),
            Command::SetTreeView(tab.tree_view),
            Command::SetDetailsVisible(tab.details_visible),
        ];
        for command in commands {
            let effects = self.dashboard.apply(command);
            self.execute_effects(effects, cx);
        }
        if !tab.details_visible && self.focus_region == FocusRegion::Details {
            self.focus_region = FocusRegion::Table;
        }
        cx.notify();
    }

    fn select_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.sync_active_tab();
        if let Some(tab) = self.tabs.select(index).cloned() {
            self.apply_view_tab(&tab, cx);
        } else {
            cx.notify();
        }
    }

    fn add_new_tab(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.sync_active_tab();
        let sort_spec = self.dashboard.sort_spec();
        let tree_view = self.dashboard.tree_view();
        let details_visible = self.dashboard.details_visible();
        if let Some(tab) = self
            .tabs
            .add_new(sort_spec, tree_view, details_visible)
            .cloned()
        {
            self.apply_view_tab(&tab, cx);
        } else {
            cx.notify();
        }
    }

    fn run_tab_context_action(
        &mut self,
        index: usize,
        action: TabContextAction,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        self.sync_active_tab();
        let next_active = match action {
            TabContextAction::Duplicate => self.tabs.duplicate(index).cloned(),
            TabContextAction::Close => self.tabs.close(index).cloned(),
            TabContextAction::CloseOthers => self.tabs.close_others(index).cloned(),
            TabContextAction::CloseRight => self.tabs.close_right(index).cloned(),
        };
        if let Some(tab) = next_active {
            self.apply_view_tab(&tab, cx);
        } else {
            cx.notify();
        }
    }

    fn run_process_context_action(
        &mut self,
        key: ProcessKey,
        pid: u32,
        name: String,
        command: String,
        action: ProcessContextAction,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        match action {
            ProcessContextAction::ShowDetails => {
                self.handle_command(Command::Select(Some(key)), cx);
                if !self.dashboard.details_visible() {
                    self.handle_command(Command::SetDetailsVisible(true), cx);
                }
            }
            ProcessContextAction::CopyPid => {
                cx.write_to_clipboard(ClipboardItem::new_string(pid.to_string()));
                cx.notify();
            }
            ProcessContextAction::CopyName => {
                if !name.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(name));
                }
                cx.notify();
            }
            ProcessContextAction::CopyCommand => {
                if !command.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(command));
                }
                cx.notify();
            }
            ProcessContextAction::Terminate => {
                self.handle_command(Command::Select(Some(key)), cx);
                self.handle_command(
                    Command::RequestSignal {
                        key,
                        signal: Signal::Terminate,
                    },
                    cx,
                );
            }
            ProcessContextAction::ForceKill => {
                self.handle_command(Command::Select(Some(key)), cx);
                self.handle_command(
                    Command::RequestSignal {
                        key,
                        signal: Signal::Kill,
                    },
                    cx,
                );
            }
        }
    }

    /// Closes the help overlay.
    fn close_help(&mut self, cx: &mut Context<Self>) {
        if self.show_help {
            self.show_help = false;
            cx.notify();
        }
    }

    fn handle_command(&mut self, command: Command, cx: &mut Context<Self>) {
        // Suppress redundant repaints from periodic ticks while sampling is paused.
        if matches!(command, Command::Tick) && self.dashboard.paused() {
            return;
        }
        // Only presentation preferences are persisted; sampling ticks and
        // process actions must not touch the disk.
        let persist = matches!(
            &command,
            Command::SetInterval(_)
                | Command::SetSortKey(_)
                | Command::SetSortSpec(_)
                | Command::ToggleDetails
                | Command::SetDetailsVisible(_)
                | Command::ToggleTreeView
                | Command::SetTreeView(_)
        );
        let scroll_to_selection = Self::should_scroll_to_selected(&command);
        let effects = self.dashboard.apply(command);
        self.execute_effects(effects, cx);
        if scroll_to_selection {
            if let Some(position) = self.dashboard.selected_visible_index() {
                let display_index = self.display_row_index_for_visible(position);
                self.scroll_handle
                    .scroll_to_item(display_index, ScrollStrategy::Nearest);
            }
        }
        if persist {
            self.save_settings();
        }
        cx.notify();
    }

    /// Persists the current presentation preferences, returning a redacted
    /// user-facing notice when the settings file cannot be written.
    fn try_save_settings(&self) -> Result<(), &'static str> {
        let settings = Settings {
            version: crate::settings::CURRENT_VERSION,
            interval_ms: self.dashboard.interval().as_millis() as u64,
            sort: self.dashboard.sort_spec(),
            details_visible: self.dashboard.details_visible(),
            tree_view: self.dashboard.tree_view(),
            theme: crate::theme::theme(),
        };
        match crate::settings::save(&settings) {
            Ok(()) => {
                if crate::settings::take_save_conflict() {
                    eprintln!(
                        "gpui-task-manager: {}",
                        crate::settings::NOTICE_SAVE_CONFLICT
                    );
                }
                Ok(())
            }
            Err(error) => {
                eprintln!(
                    "gpui-task-manager: {} ({error})",
                    crate::settings::NOTICE_SAVE_FAILED
                );
                Err(crate::settings::NOTICE_SAVE_FAILED)
            }
        }
    }

    /// Persists the current presentation preferences for immediate toolbar toggles.
    fn save_settings(&self) {
        let _ = self.try_save_settings();
    }

    /// 絞り込み編集を開始する。現在の確定文字列を入力欄へ引き継ぐ。
    fn begin_filter_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.filter_editing {
            self.filter_input.clear();
            let current = self.dashboard.filter_text().to_string();
            if !current.is_empty() {
                self.filter_input.replace_text(None, &current);
            }
            self.filter_editing = true;
        }
        self.focus_region = FocusRegion::Filter;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 絞り込み編集を終了する。確定文字列は Dashboard に残したままにする。
    fn end_filter_editing(&mut self, cx: &mut Context<Self>) {
        self.filter_editing = false;
        if self.focus_region == FocusRegion::Filter {
            self.focus_region = FocusRegion::Table;
        }
        self.filter_input.unmark();
        cx.notify();
    }

    /// 絞り込み欄を空にして、一覧の絞り込みも解除する。
    fn clear_filter(&mut self, cx: &mut Context<Self>) {
        self.filter_input.clear();
        self.handle_command(Command::ClearFilter, cx);
    }

    /// [`EntityInputHandler`] からの編集結果を表示と Dashboard に反映する。
    ///
    /// IME 変換中（[`EditOutcome::Composing`]）は表示だけ更新し、確定文字列を
    /// フィルタへ渡さない。確定・削除・貼り付けのときだけ
    /// [`Command::SetFilterText`] / [`Command::ClearFilter`] を発行する。
    fn apply_input_outcome(&mut self, outcome: EditOutcome, cx: &mut Context<Self>) {
        if outcome == EditOutcome::Committed {
            let committed = self.filter_input.committed_text();
            let command = if committed.is_empty() {
                Command::ClearFilter
            } else {
                Command::SetFilterText(committed)
            };
            self.handle_command(command, cx);
        } else if outcome == EditOutcome::Composing {
            cx.notify();
        }
    }

    /// デバッグ専用: 実 IME を注入できない環境で composition の表示と確定反映を
    /// 確認するためのフック。`TM_DEBUG_IME=1` のときだけ動き、通常起動では無効。
    ///
    /// 実際のプラットフォーム IME 経路（Wayland text-input-v3 / X11 XIM）は
    /// 迂回し、[`FilterInput`] の状態遷移と Dashboard 反映だけを再現する。
    fn spawn_ime_debug_hook(&self, cx: &mut Context<Self>) {
        if std::env::var("TM_DEBUG_IME").as_deref() != Ok("1") {
            return;
        }
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            // (表示テキスト, 待ち時間 ms)。3 ステップ目で確定する。
            let steps = [("にほんご", 2_500u64), ("日本語", 4_000), ("", 4_000)];
            for (text, delay) in steps {
                background.timer(Duration::from_millis(delay)).await;
                let alive = this.update(cx, |this, cx| {
                    if text.is_empty() {
                        let outcome = this.filter_input.replace_text(None, "日本語");
                        this.apply_input_outcome(outcome, cx);
                        eprintln!(
                            "TM_DEBUG_IME: committed filter={:?} composing={} field={:?}",
                            this.dashboard.filter_text(),
                            this.filter_input.is_composing(),
                            this.filter_input.text()
                        );
                    } else {
                        if !this.filter_editing {
                            this.filter_editing = true;
                            this.filter_input.clear();
                        }
                        let outcome = this.filter_input.replace_and_mark(None, text, None);
                        this.apply_input_outcome(outcome, cx);
                        eprintln!(
                            "TM_DEBUG_IME: composing field={:?} marked={:?} filter={:?}",
                            this.filter_input.text(),
                            this.filter_input.marked_range(),
                            this.dashboard.filter_text()
                        );
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.to_lowercase();
        let modifiers = event.keystroke.modifiers;

        // Single modal dispatch matching `render`'s `ActiveModal` resolution:
        // confirmation dialog always outranks help, and while any modal is active
        // keystrokes never leak through to the underlying table or filter.
        match self.active_modal() {
            Some(ActiveModal::ConfirmKill) => {
                if let Some(command) = dialog_command(&key, modifiers) {
                    self.handle_command(command, cx);
                }
                cx.stop_propagation();
                return;
            }
            Some(ActiveModal::Settings) => {
                if !self.filter_input.is_composing() {
                    match settings_modal_action(&key, modifiers) {
                        Some(SettingsModalAction::Cancel) => self.cancel_settings(cx),
                        Some(SettingsModalAction::Commit) => self.commit_settings(cx),
                        None => {}
                    }
                }
                cx.stop_propagation();
                return;
            }
            Some(ActiveModal::Help) => {
                // While an IME composition is active, Esc/F1 belong to the input
                // method rather than the help overlay, but still must not leak.
                if !self.filter_input.is_composing() {
                    let unmodified = !modifiers.control
                        && !modifiers.platform
                        && !modifiers.alt
                        && !modifiers.shift
                        && !modifiers.function;
                    if unmodified && (key == "escape" || key == "f1") {
                        self.close_help(cx);
                    }
                }
                cx.stop_propagation();
                return;
            }
            None => {}
        }

        if self.context_menu.is_some() && !self.filter_input.is_composing() && key == "escape" {
            self.dismiss_context_menu(cx);
            cx.stop_propagation();
            return;
        }

        // Single resolution point for every other keystroke. `key_action`
        // suppresses navigation and shell shortcuts while the filter is being
        // edited (IME candidate selection included), which is the native half
        // of the cross-shell keyboard contract.
        let Some(action) = key_action(
            &key,
            modifiers,
            self.filter_editing,
            self.filter_input.is_composing(),
        ) else {
            // 文字入力・貼り付け・IME 変換は EntityInputHandler が受ける。
            // ここで文字を足すと二重挿入になるので何もしない
            // （stop_propagation するとプラットフォーム側の挿入も止まる）。
            return;
        };

        match action {
            // Esc: 絞り込みを解除して編集モードを抜ける。
            KeyAction::CancelFilter => {
                self.filter_editing = false;
                self.clear_filter(cx);
                cx.stop_propagation();
            }
            // Enter: IME の確定はプラットフォーム側が行う。編集モードを抜ける。
            KeyAction::CommitFilter => {
                self.end_filter_editing(cx);
                cx.stop_propagation();
            }
            // Backspace はネイティブではプラットフォームが処理しないため、
            // ここで入力欄の状態を更新する（Web はブラウザ既定動作が担当）。
            KeyAction::BackspaceFilter => {
                let outcome = self.filter_input.backspace();
                self.apply_input_outcome(outcome, cx);
                cx.stop_propagation();
            }
            KeyAction::BeginFilter => self.begin_filter_editing(window, cx),
            KeyAction::RequestTerminate => {
                // Protection (PID 1 / self) is decided by the view model, so the
                // shell must always forward the request: that way the user gets
                // the same "protected" message as the button path instead of a
                // silently ignored shortcut.
                if let Some(process) = self.dashboard.selected_process() {
                    self.handle_command(
                        Command::RequestSignal {
                            key: process.key,
                            signal: Signal::Terminate,
                        },
                        cx,
                    );
                }
            }
            KeyAction::SelectRelative(delta) => {
                self.handle_command(Command::SelectRelative(delta), cx);
            }
            KeyAction::CollapseTreeNode if self.dashboard.tree_view() => {
                if let Some(key) = self.dashboard.selected_key() {
                    let has_children = self
                        .dashboard
                        .selected_visible_index()
                        .and_then(|pos| self.dashboard.visible_has_children().get(pos).copied())
                        .unwrap_or(false);
                    if has_children && !self.dashboard.is_collapsed(key) {
                        self.handle_command(Command::ToggleTreeNode(key), cx);
                    }
                }
            }
            KeyAction::ExpandTreeNode if self.dashboard.tree_view() => {
                if let Some(key) = self.dashboard.selected_key() {
                    let has_children = self
                        .dashboard
                        .selected_visible_index()
                        .and_then(|pos| self.dashboard.visible_has_children().get(pos).copied())
                        .unwrap_or(false);
                    if has_children && self.dashboard.is_collapsed(key) {
                        self.handle_command(Command::ToggleTreeNode(key), cx);
                    }
                }
            }
            KeyAction::CollapseTreeNode | KeyAction::ExpandTreeNode => {}
            KeyAction::TogglePaused => {
                let paused = !self.dashboard.paused();
                self.handle_command(Command::SetPaused(paused), cx);
            }
            KeyAction::ToggleDetails => {
                self.handle_command(Command::ToggleDetails, cx);
                if !self.dashboard.details_visible() && self.focus_region == FocusRegion::Details {
                    self.focus_region = FocusRegion::Table;
                }
            }
            KeyAction::FocusNextRegion | KeyAction::FocusPrevRegion => {
                let reverse = matches!(action, KeyAction::FocusPrevRegion);
                let next = self
                    .focus_region
                    .step(reverse, self.dashboard.details_visible());
                self.focus_region = next;
                match next {
                    FocusRegion::Filter => self.begin_filter_editing(window, cx),
                    FocusRegion::Table | FocusRegion::Details => {
                        if self.filter_editing {
                            self.filter_editing = false;
                            self.filter_input.unmark();
                        }
                        cx.notify();
                    }
                }
                cx.stop_propagation();
            }
            KeyAction::Refresh => self.handle_command(Command::Tick, cx),
            KeyAction::ShowSettings => self.open_settings(cx),
            KeyAction::ShowHelp => self.open_help(cx),
            KeyAction::NewTab => {
                self.add_new_tab(cx);
                cx.stop_propagation();
            }
            KeyAction::CloseTab => {
                let active = self.tabs.active_index();
                self.run_tab_context_action(active, TabContextAction::Close, cx);
                cx.stop_propagation();
            }
            KeyAction::ClearFilter => {
                if self.dashboard.filter().is_active() {
                    self.handle_command(Command::ClearFilter, cx);
                }
            }
        }
    }

    /// Returns a display string with local identifiers redacted when
    /// `--redact` / `TM_REDACT=1` is active (used for public screenshots).
    fn display(&self, value: &str) -> String {
        display_for_dashboard(&self.dashboard, self.redact, value)
    }

    fn summary(&mut self) -> Arc<Summary> {
        cached_summary(&mut self.summary_cache, &self.dashboard, self.redact)
    }

    fn top_bar(&mut self, summary: &Summary, cx: &mut Context<Self>) -> Stateful<Div> {
        let paused = summary.paused;
        let pause_label = if paused { "再開" } else { "一時停止" };
        let pause_color = if paused {
            palette().green
        } else {
            palette().blue
        };
        h_flex()
            .id("top-bar")
            .role(Role::Banner)
            .aria_label("システム概要バー")
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .px_4()
            .py_2()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(palette().text))
                            .child("GPUI Task Manager"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                            .child(format!("{} · {}", summary.hostname, summary.kernel)),
                    )
                    .when(self.demo_mode, |this| {
                        this.child(pill("DEMO", palette().base, palette().yellow))
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .child(action_button(
                        "pause-toggle",
                        pause_label,
                        pause_color,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            let paused = !this.dashboard.paused();
                            this.handle_command(Command::SetPaused(paused), cx);
                        }),
                    ))
                    .child(action_button(
                        "toggle-chart-style",
                        self.chart_style.button_label(),
                        if self.chart_style == ChartStyle::Pie {
                            palette().blue
                        } else {
                            palette().surface_hi
                        },
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.chart_style = this.chart_style.toggle();
                            cx.notify();
                        }),
                    ))
                    .child(action_button(
                        "toggle-details",
                        "詳細",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.handle_command(Command::ToggleDetails, cx);
                        }),
                    ))
                    .child(action_button(
                        "show-settings",
                        "設定",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.open_settings(cx);
                        }),
                    ))
                    .child(action_button(
                        "show-help",
                        "ヘルプ",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.open_help(cx);
                        }),
                    ))
                    .child(action_button(
                        "toggle-theme",
                        crate::theme::theme().next().label(),
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            let new_theme = crate::theme::theme().next();
                            crate::theme::set_theme(new_theme);
                            this.save_settings();
                            cx.notify();
                        }),
                    )),
            )
    }

    fn tab_bar(&mut self, cx: &mut Context<Self>) -> Stateful<Div> {
        let active_index = self.tabs.active_index();
        let can_add = self.tabs.can_add();
        let tab_items: Vec<(usize, String, bool, bool, bool, bool)> = self
            .tabs
            .tabs()
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let is_active = index == active_index;
                let has_filter = if is_active {
                    self.dashboard.filter().is_active()
                } else {
                    !tab.filter.is_empty()
                };
                let is_tree = if is_active {
                    self.dashboard.tree_view()
                } else {
                    tab.tree_view
                };
                (
                    index,
                    tab.title.clone(),
                    is_active,
                    self.tabs.can_close(index),
                    has_filter,
                    is_tree,
                )
            })
            .collect();

        let mut strip = h_flex()
            .id("view-tab-bar")
            .role(Role::TabList)
            .aria_label("ビュータブ")
            .items_center()
            .gap_1()
            .px_3()
            .py_1()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .overflow_hidden();

        for (index, title, is_active, can_close, has_filter, is_tree) in tab_items {
            let tab_bg = if is_active {
                palette().base
            } else {
                palette().surface
            };
            let tab_border = if is_active {
                palette().blue
            } else {
                palette().surface_hi
            };
            let tab_fg = on_fill_text_color(
                if is_active {
                    palette().text
                } else {
                    palette().subtext
                },
                tab_bg,
            );
            let badge_fg = on_fill_text_color(palette().blue, tab_bg);

            let mut tab_el = h_flex()
                .id(("view-tab", index))
                .role(Role::Tab)
                .aria_label(title.clone())
                .items_center()
                .gap_1()
                .px_2()
                .py(px(3.0))
                .rounded_sm()
                .bg(rgb(tab_bg))
                .border_1()
                .border_color(rgb(tab_border))
                .cursor_pointer()
                .when(!is_active, |this| {
                    this.hover(|style| style.bg(rgb(palette().surface_hi)))
                })
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.select_tab(index, cx);
                }))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _event, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.run_tab_context_action(index, TabContextAction::Close, cx);
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.context_menu = Some(ContextMenuState {
                            target: ContextMenuTarget::Tab { index },
                            position: event.position,
                        });
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(rgb(tab_fg))
                        .child(title),
                );

            if has_filter {
                tab_el = tab_el.child(div().text_xs().text_color(rgb(badge_fg)).child("·絞込"));
            }
            if is_tree {
                tab_el = tab_el.child(div().text_xs().text_color(rgb(badge_fg)).child("·木"));
            }
            if can_close {
                tab_el = tab_el.child(
                    div()
                        .id(("view-tab-close", index))
                        .role(Role::Button)
                        .aria_label("タブを閉じる")
                        .px(px(3.0))
                        .rounded_sm()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, tab_bg)))
                        .hover(|style| style.bg(rgb(palette().surface_hi)))
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.run_tab_context_action(index, TabContextAction::Close, cx);
                            cx.stop_propagation();
                        }))
                        .child("×"),
                );
            }
            strip = strip.child(tab_el);
        }

        let add_bg = palette().surface;
        let add_fg = on_fill_text_color(
            if can_add {
                palette().text
            } else {
                palette().muted
            },
            add_bg,
        );
        strip.child(
            div()
                .id("view-tab-add")
                .role(Role::Button)
                .aria_label("新しいタブを追加")
                .px_2()
                .py(px(3.0))
                .rounded_sm()
                .bg(rgb(add_bg))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(add_fg))
                .when(can_add, |this| {
                    this.cursor_pointer()
                        .hover(|style| style.bg(rgb(palette().surface_hi)))
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.add_new_tab(cx);
                        }))
                })
                .child("+"),
        )
    }

    fn compute_group_totals(&mut self) -> (GroupTotals, GroupTotals) {
        let mut app_totals = GroupTotals::default();
        let mut bg_totals = GroupTotals::default();
        let visible_count = self.dashboard.visible_count();
        for visible_index in 0..visible_count {
            let Some((name, command, cpu_percent, memory_bytes, threads)) =
                self.dashboard.snapshot().and_then(|snap| {
                    let row_index = *self.dashboard.visible_indices().get(visible_index)?;
                    let proc = snap.processes.get(row_index)?;
                    Some((
                        proc.name.clone(),
                        proc.command.clone(),
                        proc.cpu_percent,
                        proc.memory_bytes,
                        proc.threads,
                    ))
                })
            else {
                continue;
            };
            let is_app = self
                .app_icon_cache
                .lookup(&name, &command)
                .is_foreground_app();
            if is_app {
                app_totals.add_process(cpu_percent, memory_bytes, threads);
            } else {
                bg_totals.add_process(cpu_percent, memory_bytes, threads);
            }
        }
        (app_totals, bg_totals)
    }

    fn overview(&mut self, summary: &Summary, layout: ResponsiveLayout) -> Div {
        if self.chart_style == ChartStyle::Pie {
            return self.overview_pie(summary, layout);
        }
        let max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let frequency = summary
            .frequency_mhz
            .map(|mhz| format!(" / {:.2} GHz", mhz as f32 / 1_000.0))
            .unwrap_or_default();

        let cpu_card = card(
            "CPU",
            palette().blue,
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    usage_color(summary.cpu_total),
                                    palette().mantle,
                                )))
                                .child(format::format_percent(summary.cpu_total)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child(format!("{} コア{}", summary.cores.len(), frequency)),
                        ),
                )
                .child(sparkline(&summary.cpu_history, 100.0, palette().blue, 34.0))
                .child(
                    h_flex().items_end().gap(px(2.0)).h(px(16.0)).children(
                        summary
                            .cores
                            .iter()
                            .map(|&percent| {
                                div()
                                    .flex_1()
                                    .h(px(((percent / 100.0) * 16.0).max(1.0)))
                                    .rounded_sm()
                                    .bg(rgb(usage_color(percent)))
                            })
                            .collect::<Vec<_>>(),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "Load {}",
                            format::format_load_average(summary.load)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let memory_card = card(
            "メモリ",
            palette().mauve,
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    usage_color(summary.mem_percent),
                                    palette().mantle,
                                )))
                                .child(format::format_percent(summary.mem_percent)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child(format::format_used_of_total(
                                    summary.mem_used,
                                    summary.mem_total,
                                )),
                        ),
                )
                .child(metric_bar(
                    summary.mem_percent,
                    usage_color(summary.mem_percent),
                ))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .justify_between()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(div().flex_shrink_0().child("スワップ"))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(format::format_used_of_total(
                                    summary.swap_used,
                                    summary.swap_total,
                                )),
                        ),
                )
                .child(metric_bar(summary.swap_percent, palette().peach))
                .child(sparkline(
                    &summary.mem_history,
                    100.0,
                    palette().mauve,
                    22.0,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "空き {}",
                            format::format_bytes(
                                summary.mem_total.saturating_sub(summary.mem_used)
                            )
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let network_card = card(
            "ネットワーク",
            palette().teal,
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    palette().teal,
                                    palette().mantle,
                                )))
                                .child(format::format_rate(summary.rx_rate)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child("受信"),
                        ),
                )
                .child(sparkline(
                    &summary.rx_history,
                    max_rate,
                    palette().teal,
                    22.0,
                ))
                .child(
                    h_flex()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(on_fill_text_color(
                                    palette().peach,
                                    palette().mantle,
                                )))
                                .child(format::format_rate(summary.tx_rate)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child("送信"),
                        ),
                )
                .child(sparkline(
                    &summary.tx_history,
                    max_rate,
                    palette().peach,
                    14.0,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "スケール上限 {}",
                            format::format_rate(max_rate as u64)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let disk_rows: Vec<Div> = summary
            .disks
            .iter()
            .take(2)
            .map(|disk| {
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .justify_between()
                            .text_xs()
                            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                            .child(div().min_w_0().truncate().child(disk.mount.clone()))
                            .child(div().flex_shrink_0().child(format!("{:.0}%", disk.percent))),
                    )
                    .child(metric_bar(disk.percent, usage_color(disk.percent)))
            })
            .collect();

        let mut system_body = v_flex()
            .gap_1()
            .child(kv("ホスト", summary.hostname.clone()))
            .child(kv("稼働時間", format::format_duration(summary.uptime_secs)))
            .child(kv("プロセス", format::format_count(summary.process_count)))
            .child(kv(
                "ストレージ I/O",
                format!(
                    "読 {} · 書 {}",
                    format::format_rate(summary.disk_read_rate),
                    format::format_rate(summary.disk_write_rate)
                ),
            ))
            .children(disk_rows);
        let components = self
            .dashboard
            .snapshot()
            .map(|s| s.components.as_slice())
            .unwrap_or(&[]);
        if components.is_empty() {
            system_body = system_body.child(kv("温度", "センサーなし".to_string()));
        } else {
            for component in components.iter().take(3) {
                let label = if component.label.is_empty() {
                    "センサー".to_string()
                } else {
                    component.label.clone()
                };
                let value = match (
                    component.temperature_c,
                    component.max_c,
                    component.critical_c,
                ) {
                    (Some(t), Some(max), Some(crit)) => {
                        format!("{t:.0}°C (max {max:.0}° / crit {crit:.0}°)")
                    }
                    (Some(t), Some(max), None) => format!("{t:.0}°C (max {max:.0}°)"),
                    (Some(t), None, Some(crit)) => format!("{t:.0}°C (crit {crit:.0}°)"),
                    (Some(t), None, None) => format!("{t:.0}°C"),
                    _ => "—".to_string(),
                };
                system_body = system_body.child(kv(&label, value));
            }
        }

        let system_card = card("システム", palette().green, system_body)
            .h(px(OVERVIEW_CARD_HEIGHT))
            .flex_1()
            .min_w_0();

        if layout.overview_columns <= 2 {
            v_flex()
                .gap_3()
                .px_4()
                .py_3()
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(cpu_card)
                        .child(memory_card),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(network_card)
                        .child(system_card),
                )
        } else {
            h_flex().gap_3().px_4().py_3().items_start().children(vec![
                cpu_card,
                memory_card,
                network_card,
                system_card,
            ])
        }
    }

    fn overview_pie(&mut self, summary: &Summary, layout: ResponsiveLayout) -> Div {
        let (app_totals, bg_totals) = self.compute_group_totals();
        let max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let frequency = summary
            .frequency_mhz
            .map(|mhz| format!(" / {:.2} GHz", mhz as f32 / 1_000.0))
            .unwrap_or_default();

        let idle_cpu = (100.0 - summary.cpu_total).max(0.0);
        let cpu_slices = vec![
            PieSlice {
                label: "アプリ".into(),
                value_text: format::format_cpu_percent(app_totals.cpu_percent).into(),
                value: app_totals.cpu_percent,
                color: palette().blue,
            },
            PieSlice {
                label: "バック".into(),
                value_text: format::format_cpu_percent(bg_totals.cpu_percent).into(),
                value: bg_totals.cpu_percent,
                color: palette().mauve,
            },
            PieSlice {
                label: "アイドル".into(),
                value_text: format::format_percent(idle_cpu).into(),
                value: idle_cpu,
                color: palette().surface_hi,
            },
        ];
        let cpu_card = card(
            "CPU",
            palette().blue,
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &cpu_slices,
                    76.0,
                    format::format_percent(summary.cpu_total),
                    usage_color(summary.cpu_total),
                ))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "{} コア{} · Load {}",
                            summary.cores.len(),
                            frequency,
                            format::format_load_average(summary.load)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let free_mem = summary.mem_total.saturating_sub(summary.mem_used);
        let mem_slices = vec![
            PieSlice {
                label: "アプリ".into(),
                value_text: format::format_bytes(app_totals.memory_bytes).into(),
                value: app_totals.memory_bytes as f32,
                color: palette().mauve,
            },
            PieSlice {
                label: "バック".into(),
                value_text: format::format_bytes(bg_totals.memory_bytes).into(),
                value: bg_totals.memory_bytes as f32,
                color: palette().blue,
            },
            PieSlice {
                label: "空き".into(),
                value_text: format::format_bytes(free_mem).into(),
                value: free_mem as f32,
                color: palette().surface_hi,
            },
        ];
        let memory_card = card(
            "メモリ",
            palette().mauve,
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &mem_slices,
                    76.0,
                    format::format_percent(summary.mem_percent),
                    usage_color(summary.mem_percent),
                ))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "スワップ {} ({})",
                            format::format_used_of_total(summary.swap_used, summary.swap_total),
                            format::format_percent(summary.swap_percent)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let total_net = summary.rx_rate.saturating_add(summary.tx_rate);
        let net_slices = vec![
            PieSlice {
                label: "受信".into(),
                value_text: format::format_rate(summary.rx_rate).into(),
                value: summary.rx_rate as f32,
                color: palette().teal,
            },
            PieSlice {
                label: "送信".into(),
                value_text: format::format_rate(summary.tx_rate).into(),
                value: summary.tx_rate as f32,
                color: palette().peach,
            },
        ];
        let network_card = card(
            "ネットワーク",
            palette().teal,
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &net_slices,
                    76.0,
                    format::format_rate(total_net),
                    palette().teal,
                ))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "スケール上限 {}",
                            format::format_rate(max_rate as u64)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let mut system_body = v_flex().gap_2();
        if let Some(disk) = summary.disks.first() {
            let free_pct = (100.0 - disk.percent).max(0.0);
            let disk_slices = vec![
                PieSlice {
                    label: disk.mount.clone().into(),
                    value_text: format!("{:.0}%", disk.percent).into(),
                    value: disk.percent,
                    color: usage_color(disk.percent),
                },
                PieSlice {
                    label: "空き".into(),
                    value_text: format!("{free_pct:.0}%").into(),
                    value: free_pct,
                    color: palette().surface_hi,
                },
            ];
            system_body = system_body.child(pie_chart_with_legend(
                &disk_slices,
                72.0,
                format!("{:.0}%", disk.percent),
                usage_color(disk.percent),
            ));
        }
        system_body = system_body
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "I/O 読 {} · 書 {}",
                        format::format_rate(summary.disk_read_rate),
                        format::format_rate(summary.disk_write_rate)
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "稼働 {} · {} プロセス",
                        format::format_duration(summary.uptime_secs),
                        format::format_count(summary.process_count)
                    )),
            );
        let system_card = card("システム", palette().green, system_body)
            .h(px(OVERVIEW_CARD_HEIGHT))
            .flex_1()
            .min_w_0();

        if layout.overview_columns <= 2 {
            v_flex()
                .gap_3()
                .px_4()
                .py_3()
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(cpu_card)
                        .child(memory_card),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(network_card)
                        .child(system_card),
                )
        } else {
            h_flex().gap_3().px_4().py_3().items_start().children(vec![
                cpu_card,
                memory_card,
                network_card,
                system_card,
            ])
        }
    }

    fn toolbar(
        &mut self,
        summary: &Summary,
        layout: ResponsiveLayout,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let editing = self.filter_editing;
        let sort = self.dashboard.sort_spec();
        let active_interval = self.dashboard.interval();

        // 表示は「確定前 + 変換中 + 確定後」の 3 分割。IME 変換中の文字列は
        // 青 + 下線で見せ、Dashboard の絞り込みにはまだ渡さない。
        // 編集中でなければ Dashboard の確定文字列をそのまま表示する。
        let (before, composing, after) = if editing {
            let (before, composing, after) = self.filter_input.display_parts();
            (before.to_string(), composing.to_string(), after.to_string())
        } else {
            (
                self.dashboard.filter_text().to_string(),
                String::new(),
                String::new(),
            )
        };
        let composing_active = !composing.is_empty();
        let field_is_empty = before.is_empty() && composing.is_empty() && after.is_empty();

        let mut field_children: Vec<Div> = Vec::new();
        if field_is_empty {
            field_children.push(div().child("名前・コマンド・ユーザー・PID"));
        } else {
            if !before.is_empty() {
                field_children.push(div().child(before));
            }
            if composing_active {
                field_children.push(
                    div()
                        .text_color(rgb(on_fill_text_color(palette().blue, palette().base)))
                        .underline()
                        .child(composing),
                );
            }
            if !after.is_empty() {
                field_children.push(div().child(after));
            }
        }

        // IME ハンドラは絞り込み編集中だけ、フィルタボックスの bounds に対して登録する。
        // `Window::handle_input` は paint 中に呼ぶのが GPUI の作法。
        let input_view = cx.entity();
        let input_focus_handle = self.focus_handle.clone();

        let filter_box = div()
            .id("filter-box")
            .role(Role::SearchInput)
            .aria_label("プロセスフィルター")
            .aria_keyshortcuts("Control+F")
            .relative()
            .flex()
            .items_center()
            .gap_2()
            .w(px(layout.filter_box_width))
            .h(px(30.0))
            .px_3()
            .rounded_md()
            .bg(rgb(palette().base))
            .border_1()
            .border_color(rgb(if editing {
                palette().blue
            } else {
                palette().surface
            }))
            .cursor_pointer()
            .on_click(cx.listener(|this, _event, window, cx| {
                this.begin_filter_editing(window, cx);
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                    .child("検索"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(rgb(if field_is_empty {
                        on_fill_text_color(palette().dim, palette().base)
                    } else {
                        palette().text
                    }))
                    .truncate()
                    .children(field_children),
            )
            .when(editing, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().blue, palette().base)))
                        .child(if composing_active { "変換中" } else { "▌" }),
                )
            })
            .when(
                accepts_filter_text_input(editing, self.active_modal()),
                |this| {
                    this.child(
                        canvas(
                            |bounds, _window, _cx| bounds,
                            move |bounds, _prepaint, window, cx| {
                                window.handle_input(
                                    &input_focus_handle,
                                    ElementInputHandler::new(bounds, input_view.clone()),
                                    cx,
                                );
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                },
            );

        let clear_button = action_button(
            "filter-clear",
            "クリア",
            palette().surface_hi,
            self.dashboard.filter().is_active(),
            cx.listener(|this, _event, window, cx| {
                this.focus_handle.focus(window, cx);
                this.filter_editing = false;
                this.filter_input.clear();
                this.handle_command(Command::ClearFilter, cx);
            }),
        );

        let mut interval_buttons = Vec::new();
        for (millis, label) in [
            (500u64, "0.5s"),
            (1_000, "1s"),
            (2_000, "2s"),
            (5_000, "5s"),
        ] {
            let active = active_interval == Duration::from_millis(millis);
            interval_buttons.push(action_button(
                format!("interval-{millis}"),
                label,
                if active {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.handle_command(Command::SetInterval(Duration::from_millis(millis)), cx);
                }),
            ));
        }

        h_flex()
            .id("toolbar")
            .role(Role::Toolbar)
            .aria_label("フィルターと操作")
            .flex_wrap()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .child(filter_box)
            .child(clear_button)
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "並び: {} {}",
                        sort.key.label(),
                        sort.direction.arrow()
                    )),
            )
            .child(h_flex().items_center().gap_1().children(interval_buttons))
            .child(div().flex_1())
            .child(
                div()
                    .id("toggle-tree")
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .border_1()
                    .border_color(rgb(palette().surface))
                    .bg(rgb(if self.dashboard.tree_view() {
                        palette().surface
                    } else {
                        palette().mantle
                    }))
                    .text_color(rgb(if self.dashboard.tree_view() {
                        // Blue on a surface fill is ~3.18:1 in the light
                        // palette. Use the shared WCAG AA guard, as the
                        // browser shell's filled buttons do.
                        filled_button_text_color(palette().blue, palette().surface)
                    } else {
                        on_fill_text_color(palette().muted, palette().mantle)
                    }))
                    .hover(|style| {
                        style
                            .bg(rgb(palette().surface))
                            .text_color(rgb(palette().text))
                    })
                    .on_click(cx.listener(|this, _event, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.handle_command(Command::ToggleTreeView, cx);
                    }))
                    .child(if self.dashboard.tree_view() {
                        "ツリー: ON"
                    } else {
                        "ツリー"
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "表示 {} / 全 {} 件",
                        summary.visible_count, summary.process_count
                    )),
            )
    }

    fn table_header(&mut self, cx: &mut Context<Self>) -> Div {
        let sort = self.dashboard.sort_spec();
        let columns: [(&'static str, SortKey, Option<f32>); 7] = [
            ("名前", SortKey::Name, None),
            ("CPU", SortKey::Cpu, Some(COL_CPU)),
            ("メモリ", SortKey::Memory, Some(COL_MEMORY)),
            ("PID", SortKey::Pid, Some(COL_PID)),
            ("ユーザー", SortKey::User, Some(COL_USER)),
            ("状態", SortKey::Status, Some(COL_STATUS)),
            ("スレッド", SortKey::Threads, Some(COL_THREADS)),
        ];
        let mut headers = Vec::new();
        for (index, (label, key, width)) in columns.iter().enumerate() {
            let active = sort.key == *key;
            let text = if active {
                format!("{label}{}", sort.direction.arrow())
            } else {
                (*label).to_string()
            };
            let key = *key;
            let mut cell = div()
                .id(("header", index))
                .flex()
                .items_center()
                .when(is_numeric_column(key), |this| this.justify_end().px_1())
                .cursor_pointer()
                .text_xs()
                .when(active, |this| this.font_weight(FontWeight::SEMIBOLD))
                .text_color(rgb(if active {
                    on_fill_text_color(palette().blue, palette().mantle)
                } else {
                    on_fill_text_color(palette().muted, palette().mantle)
                }))
                .hover(|style| style.text_color(rgb(palette().text)))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.handle_command(Command::SetSortKey(key), cx);
                }))
                .child(text);
            cell = match width {
                Some(width) => cell.w(px(*width)),
                None => cell.flex_1().min_w(px(200.0)),
            };
            headers.push(cell);
        }
        h_flex()
            .w_full()
            .h(px(30.0))
            .px_3()
            .gap_2()
            .items_center()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .children(headers)
    }

    fn build_display_rows(&mut self) -> Vec<DisplayRow> {
        let visible_count = self.dashboard.visible_count();
        if !self.group_by_type || self.dashboard.tree_view() {
            return (0..visible_count)
                .map(|visible_index| DisplayRow::Process { visible_index })
                .collect();
        }
        let mut apps = Vec::new();
        let mut background = Vec::new();
        let mut app_totals = GroupTotals::default();
        let mut bg_totals = GroupTotals::default();
        for visible_index in 0..visible_count {
            let proc_info = self.dashboard.snapshot().and_then(|snap| {
                let row_index = *self.dashboard.visible_indices().get(visible_index)?;
                let proc = snap.processes.get(row_index)?;
                Some((
                    proc.name.clone(),
                    proc.command.clone(),
                    proc.cpu_percent,
                    proc.memory_bytes,
                    proc.threads,
                ))
            });
            let (is_app, cpu_percent, memory_bytes, threads) = match proc_info {
                Some((name, command, cpu, mem, threads)) => (
                    self.app_icon_cache
                        .lookup(&name, &command)
                        .is_foreground_app(),
                    cpu,
                    mem,
                    threads,
                ),
                None => (false, 0.0, 0, None),
            };
            if is_app {
                apps.push(visible_index);
                app_totals.add_process(cpu_percent, memory_bytes, threads);
            } else {
                background.push(visible_index);
                bg_totals.add_process(cpu_percent, memory_bytes, threads);
            }
        }
        let mut rows = Vec::with_capacity(visible_count + 2);
        if !apps.is_empty() {
            rows.push(DisplayRow::GroupHeader {
                label: "アプリケーション",
                totals: app_totals,
            });
            rows.extend(
                apps.into_iter()
                    .map(|visible_index| DisplayRow::Process { visible_index }),
            );
        }
        if !background.is_empty() {
            rows.push(DisplayRow::GroupHeader {
                label: "バックグラウンド プロセス",
                totals: bg_totals,
            });
            rows.extend(
                background
                    .into_iter()
                    .map(|visible_index| DisplayRow::Process { visible_index }),
            );
        }
        rows
    }

    fn display_row_index_for_visible(&mut self, target_visible_index: usize) -> usize {
        if !self.group_by_type || self.dashboard.tree_view() {
            return target_visible_index;
        }
        let rows = self.build_display_rows();
        rows.iter()
            .position(|row| {
                matches!(
                    row,
                    DisplayRow::Process { visible_index } if *visible_index == target_visible_index
                )
            })
            .unwrap_or(target_visible_index)
    }

    fn process_group_header(&self, label: &'static str, totals: GroupTotals) -> AnyElement {
        let header_bg = palette().mantle;
        let label_fg = on_fill_text_color(palette().blue, header_bg);
        let value_fg = on_fill_text_color(palette().text, header_bg);
        let muted_fg = on_fill_text_color(palette().muted, header_bg);
        div()
            .w_full()
            .h(px(ROW_HEIGHT))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(rgb(header_bg))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.0))
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(label_fg))
                    .child(format!("{label} ({})", totals.count)),
            )
            .child(
                div()
                    .w(px(COL_CPU))
                    .px_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(value_fg))
                    .child(format::format_cpu_percent(totals.cpu_percent)),
            )
            .child(
                div()
                    .w(px(COL_MEMORY))
                    .px_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(value_fg))
                    .child(format::format_bytes(totals.memory_bytes)),
            )
            .child(div().w(px(COL_PID)).px_1())
            .child(div().w(px(COL_USER)))
            .child(div().w(px(COL_STATUS)))
            .child(
                div()
                    .w(px(COL_THREADS))
                    .px_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_xs()
                    .text_color(rgb(muted_fg))
                    .child(totals.threads.to_string()),
            )
            .into_any_element()
    }

    fn process_list(&mut self, cx: &mut Context<Self>) -> Div {
        let count = self.dashboard.visible_count();
        let display_rows = self.build_display_rows();
        let display_count = display_rows.len();
        let list = uniform_list(
            "process-list",
            display_count,
            cx.processor(
                move |this: &mut Self, range: std::ops::Range<usize>, _window, cx| {
                    range
                        .filter_map(|index| match display_rows.get(index).copied()? {
                            DisplayRow::GroupHeader { label, totals } => {
                                Some(this.process_group_header(label, totals))
                            }
                            DisplayRow::Process { visible_index } => {
                                this.process_row(visible_index, cx)
                            }
                        })
                        .collect::<Vec<_>>()
                },
            ),
        )
        .h_full()
        .track_scroll(&self.scroll_handle);

        let overlay = if self.probe_unavailable {
            // Reuse the shared failure message from the status bar so the error
            // is explicit and the wording stays aligned with `main.rs`.
            self.dashboard
                .status()
                .map(|status| overlay_text(self.display(&status.text), palette().red))
        } else if self.dashboard.snapshot().is_none() {
            Some(overlay_text(
                "システム情報を取得しています…",
                palette().muted,
            ))
        } else if count == 0 {
            Some(overlay_text(
                "一致するプロセスがありません",
                palette().muted,
            ))
        } else {
            None
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .bg(rgb(palette().base))
            .child(list)
            .children(overlay)
    }

    fn process_row(&mut self, index: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (
            key,
            name,
            command,
            cpu,
            memory,
            pid,
            user,
            status,
            threads,
            selected,
            depth,
            has_children,
        ) = {
            let snapshot = self.dashboard.snapshot()?;
            let row_index = *self.dashboard.visible_indices().get(index)?;
            let depth = self
                .dashboard
                .visible_depths()
                .get(index)
                .copied()
                .unwrap_or(0);
            let has_children = self
                .dashboard
                .visible_has_children()
                .get(index)
                .copied()
                .unwrap_or(false);
            let process = snapshot.processes.get(row_index)?;
            (
                process.key,
                self.display(&process.name),
                process.command.clone(),
                process.cpu_percent,
                process.memory_bytes,
                process.key.pid,
                process.user.clone().unwrap_or_else(|| "—".to_string()),
                process.status,
                process.threads,
                self.dashboard.selected_key() == Some(process.key),
                depth,
                has_children,
            )
        };

        let tree_view = self.dashboard.tree_view();
        let collapsed = self.dashboard.is_collapsed(key);
        let resolved_icon = self
            .show_app_icons
            .then(|| self.app_icon_cache.lookup(&name, &command));
        let user = self.display(&user);
        let command = self.display(&command);
        let indent_px = if tree_view {
            (depth as f32) * 14.0
        } else {
            0.0
        };
        let row_bg = if selected {
            palette().surface
        } else {
            palette().base
        };
        let cpu_tint = cpu_cell_bg(cpu, selected);
        let cpu_bg = cpu_tint.unwrap_or(row_bg);
        let mem_tint = memory_cell_bg(memory, selected);
        let mem_bg = mem_tint.unwrap_or(row_bg);
        let status_cell = if status_uses_pill(status) {
            div().w(px(COL_STATUS)).flex().items_center().child(pill(
                status.label(),
                status_color(status),
                palette().surface,
            ))
        } else {
            div()
                .w(px(COL_STATUS))
                .flex()
                .items_center()
                .px_2()
                .text_xs()
                .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                .child(status.label())
        };

        Some(
            div()
                .id(("row", index))
                .flex()
                .items_center()
                .w_full()
                .h(px(ROW_HEIGHT))
                .px_3()
                .gap_2()
                .cursor_pointer()
                .when(selected, |this| this.bg(rgb(palette().surface)))
                .when(!selected, |this| {
                    this.hover(|style| style.bg(rgb(palette().mantle)))
                })
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.context_menu = None;
                    this.handle_command(Command::Select(Some(key)), cx);
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener({
                        let row_name = name.clone();
                        let row_command = command.clone();
                        move |this, event: &MouseDownEvent, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.handle_command(Command::Select(Some(key)), cx);
                            this.context_menu = Some(ContextMenuState {
                                target: ContextMenuTarget::Process {
                                    key,
                                    pid,
                                    name: row_name.clone(),
                                    command: row_command.clone(),
                                },
                                position: event.position,
                            });
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.0))
                        .flex()
                        .items_center()
                        .gap_2()
                        .overflow_hidden()
                        .when(indent_px > 0.0, |this| this.pl(px(indent_px)))
                        .child(if let Some(icon) = resolved_icon {
                            let accent = app_icon_color(icon.category);
                            let glyph_fg = on_fill_text_color(accent, palette().surface);
                            let glyph = icon.category.glyph();
                            let badge = div()
                                .id(("app-icon", index))
                                .aria_label(icon.category.label())
                                .w(px(18.0))
                                .h(px(18.0))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_sm()
                                .bg(rgb(palette().surface))
                                .border_1()
                                .border_color(rgb(status_color(status)))
                                .overflow_hidden();
                            if let Some(path) = icon.icon_path {
                                badge
                                    .child(
                                        img(path)
                                            .w(px(14.0))
                                            .h(px(14.0))
                                            .object_fit(ObjectFit::Contain)
                                            .with_fallback(move || {
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(glyph_fg))
                                                    .child(glyph)
                                                    .into_any_element()
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                badge
                                    .text_xs()
                                    .text_color(rgb(glyph_fg))
                                    .child(glyph)
                                    .into_any_element()
                            }
                        } else {
                            div()
                                .w(px(6.0))
                                .h(px(6.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(rgb(status_color(status)))
                                .into_any_element()
                        })
                        .when(tree_view && has_children, |this| {
                            this.child(
                                div()
                                    .id(("tree-toggle", index))
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_sm()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(palette().subtext, row_bg)))
                                    .hover(|style| style.bg(rgb(palette().surface_hi)))
                                    .on_click(cx.listener(move |this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.handle_command(Command::ToggleTreeNode(key), cx);
                                        cx.stop_propagation();
                                    }))
                                    .child(if collapsed { "▸" } else { "▾" }),
                            )
                        })
                        .child(
                            div()
                                .text_sm()
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(rgb(on_fill_text_color(palette().text, row_bg)))
                                .max_w(px(200.0))
                                .truncate()
                                .child(name),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(palette().dim, row_bg)))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(command),
                        ),
                )
                .child(
                    div()
                        .w(px(COL_CPU))
                        .h(px(ROW_HEIGHT - 6.0))
                        .px_1()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_end()
                        .when_some(cpu_tint, |this, tint| this.bg(rgb(tint)))
                        .text_sm()
                        .when(cpu >= CPU_ELEVATED_PERCENT, |this| {
                            this.font_weight(FontWeight::SEMIBOLD)
                        })
                        // `f32::min(NaN, 100.0)` returns 100.0 (red) while the
                        // label shows 0.0%; cpu_cell_color already handles NaN.
                        .text_color(rgb(on_fill_text_color(cpu_cell_color(cpu), cpu_bg)))
                        .child(format::format_cpu_percent(cpu)),
                )
                .child(
                    div()
                        .w(px(COL_MEMORY))
                        .h(px(ROW_HEIGHT - 6.0))
                        .px_1()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_end()
                        .when_some(mem_tint, |this, tint| this.bg(rgb(tint)))
                        .text_sm()
                        .when(memory >= MEMORY_ELEVATED_BYTES, |this| {
                            this.font_weight(FontWeight::SEMIBOLD)
                        })
                        .text_color(rgb(on_fill_text_color(memory_usage_color(memory), mem_bg)))
                        .child(format::format_bytes(memory)),
                )
                .child(
                    div()
                        .w(px(COL_PID))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                        .child(pid.to_string()),
                )
                .child(
                    div()
                        .w(px(COL_USER))
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().subtext, row_bg)))
                        .truncate()
                        .child(user),
                )
                .child(status_cell)
                .child(
                    div()
                        .w(px(COL_THREADS))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                        .child(
                            threads
                                .map(|threads| threads.to_string())
                                .unwrap_or_else(|| "—".to_string()),
                        ),
                )
                .into_any_element(),
        )
    }

    fn details_panel(&mut self, layout: ResponsiveLayout, cx: &mut Context<Self>) -> Stateful<Div> {
        let selected = self.dashboard.selected_process().cloned();
        let platform = self.dashboard.platform_info();
        let supports_control = platform.supports_process_control;
        let mut content = v_flex().gap_2();

        match selected {
            Some(process) => {
                let key = process.key;
                let protected = self.dashboard.is_protected(key);
                let now = self
                    .dashboard
                    .snapshot()
                    .map(|snapshot| snapshot.sampled_at.as_secs())
                    .unwrap_or_else(now_unix_secs);
                content = content
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(self.display(&process.name)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(pill(
                                process.status.label(),
                                status_color(process.status),
                                palette().surface,
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(
                                        palette().muted,
                                        palette().mantle,
                                    )))
                                    .child(format!("PID {}", process.key.pid)),
                            ),
                    )
                    .child(kv(
                        "ユーザー",
                        self.display(&process.user.clone().unwrap_or_else(|| "—".to_string())),
                    ))
                    .child(kv(
                        "起動から",
                        format::format_process_age(now, process.key.start_time_secs),
                    ))
                    .child(kv(
                        "スレッド",
                        process
                            .threads
                            .map(|threads| threads.to_string())
                            .unwrap_or_else(|| "—".to_string()),
                    ))
                    .child(kv(
                        "メモリ",
                        format!(
                            "{} / {}",
                            format::format_bytes(process.memory_bytes),
                            format::format_bytes(process.virtual_memory_bytes)
                        ),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                            .child("コマンド"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().subtext))
                            .child(self.display(&process.command)),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(palette().surface)))
                    .child(section_title("シグナル"))
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(action_button(
                                        "signal-term",
                                        "終了",
                                        palette().blue,
                                        signal_enabled(platform, protected, Signal::Terminate),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Terminate,
                                                },
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(action_button(
                                        "signal-kill",
                                        "強制終了",
                                        palette().red,
                                        signal_enabled(platform, protected, Signal::Kill),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Kill,
                                                },
                                                cx,
                                            );
                                        }),
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(action_button(
                                        "signal-stop",
                                        "一時停止",
                                        palette().yellow,
                                        signal_enabled(platform, protected, Signal::Stop),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Stop,
                                                },
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(action_button(
                                        "signal-cont",
                                        "再開",
                                        palette().green,
                                        signal_enabled(platform, protected, Signal::Continue),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Continue,
                                                },
                                                cx,
                                            );
                                        }),
                                    )),
                            ),
                    )
                    .when(
                        supports_control
                            && (!platform.supports_signal(Signal::Stop)
                                || !platform.supports_signal(Signal::Continue)),
                        |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(
                                        palette().yellow,
                                        palette().mantle,
                                    )))
                                    .child("この OS では一時停止 / 再開は利用できません"),
                            )
                        },
                    )
                    .when(!supports_control, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().yellow,
                                    palette().mantle,
                                )))
                                .child("この環境は読み取り専用です（デモ / ブラウザ）"),
                        )
                    })
                    .when(protected, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().yellow,
                                    palette().mantle,
                                )))
                                .child("PID 1 と自分自身は保護されています"),
                        )
                    });
            }
            None => {
                content = content.child(
                    div()
                        .text_sm()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child("行を選択すると詳細を表示します"),
                );
            }
        }
        // cgroup グルーピングは読み取り専用。既存の詳細セクションを消さず、
        // ラベルと件数だけを追加する（R1-I12）。
        content = content.child(section_title("cgroup グループ"));
        let groups = self.dashboard.cgroup_groups();
        if groups.is_empty() {
            content = content.child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("cgroup 情報なし"),
            );
        } else {
            for group in groups {
                content = content.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text))
                        .child(cgroup_group_text(&group.label, group.members.len())),
                );
            }
        }
        content = content.child(section_title("センサー / 温度"));
        let components = self
            .dashboard
            .snapshot()
            .map(|s| s.components.as_slice())
            .unwrap_or(&[]);
        if components.is_empty() {
            content = content.child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("センサーなし"),
            );
        } else {
            for component in components {
                let mut value = component
                    .temperature_c
                    .map(|t| format!("{t:.0}°C"))
                    .unwrap_or_else(|| "—".to_string());
                if let Some(max) = component.max_c {
                    value.push_str(&format!(" / max {max:.0}°C"));
                }
                if let Some(critical) = component.critical_c {
                    value.push_str(&format!(" / crit {critical:.0}°C"));
                }
                let label = if component.label.is_empty() {
                    "センサー".to_string()
                } else {
                    component.label.clone()
                };
                content = content.child(kv(label, value));
            }
        }
        v_flex()
            .id("details-panel")
            .role(Role::Region)
            .aria_label("プロセス詳細")
            .w(px(layout.details_width))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(palette().mantle))
            .border_1()
            .border_color(rgb(if self.focus_region == FocusRegion::Details {
                palette().blue
            } else {
                palette().surface
            }))
            .p_4()
            .gap_3()
            .child(section_title("プロセス詳細"))
            .child(
                div()
                    .id("details-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
            )
    }

    fn main_area(&mut self, layout: ResponsiveLayout, cx: &mut Context<Self>) -> Div {
        let header = self.table_header(cx);
        let list = self.process_list(cx);
        let details = if self.dashboard.details_visible() {
            Some(self.details_panel(layout, cx))
        } else {
            None
        };
        div()
            .flex()
            .flex_row()
            .items_stretch()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(
                v_flex()
                    .id("process-table-region")
                    .role(Role::Region)
                    .aria_label("プロセス一覧")
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .border_1()
                    .border_color(rgb(if self.focus_region == FocusRegion::Table {
                        palette().blue
                    } else {
                        palette().base
                    }))
                    .child(header)
                    .child(list),
            )
            .children(details)
    }

    fn status_bar(&self, summary: &Summary) -> Stateful<Div> {
        let platform = self.dashboard.platform_info().label();
        let status = self.dashboard.status().cloned();
        let left = h_flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
            .child(platform)
            .child(
                div()
                    .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                    .child("|"),
            )
            .child(if summary.paused {
                "一時停止中".to_string()
            } else {
                format!("更新間隔 {} ms", summary.interval_ms)
            })
            .child(
                div()
                    .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                    .child("|"),
            )
            .child(match summary.sampled_at {
                Some(sampled_at) => format!("最終更新 {}", format_clock(sampled_at.as_secs())),
                None => "最終更新 —".to_string(),
            })
            .child(
                div()
                    .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                    .child("|"),
            )
            .child(power_summary_text(self.dashboard.snapshot()));
        let right = match status {
            Some(status) => div()
                .text_xs()
                .text_color(rgb(if status.is_error {
                    on_fill_text_color(palette().red, palette().mantle)
                } else {
                    on_fill_text_color(palette().green, palette().mantle)
                }))
                .truncate()
                // Status text may carry probe/control errors with local paths
                // or identifiers; redact it like every other display string.
                .child(self.display(&status.text))
                .into_any_element(),
            None if self.filter_editing => div()
                .text_xs()
                .text_color(rgb(on_fill_text_color(palette().blue, palette().mantle)))
                .child("日本語 IME 入力可（変換中は青+下線）· Enter で終了 · Esc で解除")
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                .child("↑↓ 選択 · Space 一時停止 · Ctrl+F 検索 · Ctrl+K 終了 · F1 ヘルプ")
                .into_any_element(),
        };
        h_flex()
            .id("status-bar")
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .h(px(26.0))
            .bg(rgb(palette().mantle))
            .border_t_1()
            .border_color(rgb(palette().surface))
            .child(left)
            .child(
                div()
                    .id("status-message")
                    .role(Role::Status)
                    .aria_label("ステータスメッセージ")
                    .child(right),
            )
    }

    fn kill_dialog(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let pending = self.dashboard.pending_kill().cloned()?;
        let age = self
            .dashboard
            .snapshot()
            .map(|snapshot| {
                format::format_process_age(
                    snapshot.sampled_at.as_secs(),
                    pending.key.start_time_secs,
                )
            })
            .unwrap_or_else(|| "—".to_string());
        let user = self.display(pending.user.as_deref().unwrap_or("—"));
        let command = self.display(&pending.command);
        let (color, label) = match pending.signal {
            Signal::Kill => (palette().red, "強制終了"),
            Signal::Terminate => (palette().red, "終了"),
            Signal::Stop => (palette().yellow, "一時停止"),
            Signal::Continue => (palette().green, "再開"),
        };
        // R2X-P4: keep the stable label for DOM hooks, but state what Windows
        // actually does (`taskkill /F`) before the user confirms.
        let terminate_is_forceful = pending.signal == Signal::Terminate
            && !Signal::terminate_is_graceful_on(&self.dashboard.platform_info().os);
        Some(
            div()
                .id("kill-overlay")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                // Guarantee that clicks never reach the process table behind
                // the modal (review s10): `occlude` is GPUI's explicit
                // hitbox-blocking API, unlike the no-op listener alone.
                .occlude()
                .on_click(cx.listener(|_this, _event, _window, _cx| {}))
                .child(
                    v_flex()
                        .id("kill-dialog")
                        .role(Role::AlertDialog)
                        .aria_label("プロセス終了の確認")
                        .w(px(470.0))
                        .p_5()
                        .gap_3()
                        .rounded_lg()
                        .bg(rgb(palette().mantle))
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .shadow_lg()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::BOLD)
                                .child("プロセスの操作確認"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(palette().subtext))
                                .child(format!(
                                    "「{}」（PID {} / ユーザー {} / 起動から {}）に {} を送信します。",
                                    self.display(&pending.name),
                                    pending.key.pid,
                                    user,
                                    age,
                                    pending.signal.label()
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                                .child("コマンド（対象確認用）"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().subtext))
                                .max_h(px(80.0))
                                .overflow_hidden()
                                .child(command),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                                .child(
                                    format!(
                                        "{} Enter でキャンセル、Ctrl+Enter または「{}」ボタンで確定します。",
                                        pending.confirmation_note, label
                                    ),
                                ),
                        )
                        .when(terminate_is_forceful, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(palette().yellow, palette().mantle)))
                                    .child("この OS では「終了」も強制終了 (taskkill /F) として実行されます。"),
                            )
                        })
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(action_button(
                                    "kill-cancel",
                                    "キャンセル",
                                    palette().surface_hi,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.handle_command(Command::CancelKill, cx);
                                    }),
                                ))
                                .child(action_button(
                                    "kill-confirm",
                                    label,
                                    color,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.handle_command(Command::ConfirmKill, cx);
                                    }),
                                )),
                        ),
                ),
        )
    }

    fn help_overlay(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if !self.show_help {
            return None;
        }
        let shortcuts = [
            ("↑ / ↓", "行の選択"),
            ("← / →", "ツリーノードの折りたたみ・展開"),
            ("PgUp / PgDn", "10 行移動"),
            ("Home / End", "先頭 / 末尾"),
            ("Space", "更新の一時停止・再開"),
            ("Ctrl+F / Cmd+F", "絞り込み入力"),
            ("Tab / Shift+Tab", "フィルタ・一覧・詳細のフォーカス移動"),
            ("Ctrl+K / Cmd+K", "選択プロセスの終了"),
            ("F2", "詳細パネルの表示切替"),
            ("F5", "今すぐ更新"),
            ("Ctrl+, / Cmd+,", "設定画面を開く / 閉じる"),
            ("F1 / Esc", "このヘルプを開く / 閉じる"),
            ("Enter", "確認ダイアログをキャンセル（安全側）"),
            ("Ctrl/Cmd+Enter", "確認ダイアログでシグナルを実行"),
            ("Esc", "絞り込み解除 / ダイアログを閉じる"),
        ];
        let rows: Vec<Div> = shortcuts
            .iter()
            .map(|(keys, description)| {
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .text_sm()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(palette().surface))
                            .text_xs()
                            .text_color(rgb(palette().text))
                            .child(*keys),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().subtext))
                            .child(*description),
                    )
            })
            .collect();
        Some(
            div()
                .id("help-overlay")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                .occlude()
                .on_click(cx.listener(|this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.close_help(cx);
                }))
                .child(
                    v_flex()
                        .id("help-dialog")
                        .role(Role::Dialog)
                        .aria_label("キーボードショートカット一覧")
                        .on_click(cx.listener(|_this, _event, _window, cx| {
                            cx.stop_propagation();
                        }))
                        .w(px(520.0))
                        .p_5()
                        .gap_3()
                        .rounded_lg()
                        .bg(rgb(palette().mantle))
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .shadow_lg()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .child("キーボード操作"),
                                )
                                .child(action_button(
                                    "help-close",
                                    "閉じる",
                                    palette().surface_hi,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.close_help(cx);
                                    }),
                                )),
                        )
                        .children(rows),
                ),
        )
    }
    fn settings_overlay(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        self.settings_snapshot?;
        let current_theme = crate::theme::theme();
        let active_interval = self.dashboard.interval();
        let details_visible = self.dashboard.details_visible();
        let tree_view = self.dashboard.tree_view();
        let show_app_icons = self.show_app_icons;
        let group_by_type = self.group_by_type;
        let chart_style = self.chart_style;
        let update_status = self.update_status.clone();

        let mut theme_rows: Vec<Div> = Vec::new();
        for pair in tm_viewmodel::Theme::ALL.chunks(2) {
            let mut row = h_flex().gap_2().items_stretch();
            for &candidate in pair {
                let active = candidate == current_theme;
                let preview = palette_for(candidate);
                let swatches = [
                    preview.base,
                    preview.mantle,
                    preview.blue,
                    preview.green,
                    preview.red,
                ];
                let card_bg = if active {
                    palette().surface
                } else {
                    palette().base
                };
                let swatch_row =
                    h_flex()
                        .items_center()
                        .gap_1()
                        .children(swatches.into_iter().map(|color| {
                            div()
                                .w(px(14.0))
                                .h(px(14.0))
                                .rounded_sm()
                                .bg(rgb(color))
                                .border_1()
                                .border_color(rgb(palette().surface_hi))
                        }));
                row = row.child(
                    v_flex()
                        .id(format!("settings-theme-{}", candidate.slug()))
                        .role(Role::Button)
                        .aria_label(format!("テーマ: {}", candidate.label()))
                        .flex_1()
                        .min_w_0()
                        .p_3()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(rgb(card_bg))
                        .border_1()
                        .border_color(rgb(if active {
                            palette().blue
                        } else {
                            palette().surface
                        }))
                        .hover(|style| style.bg(rgb(palette().surface)))
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            crate::theme::set_theme(candidate);
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(if active {
                                            FontWeight::BOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(rgb(palette().text))
                                        .child(candidate.label()),
                                )
                                .when(active, |this| {
                                    this.child(pill(
                                        "使用中",
                                        filled_button_text_color(palette().base, palette().blue),
                                        palette().blue,
                                    ))
                                }),
                        )
                        .child(swatch_row),
                );
            }
            theme_rows.push(row);
        }

        let interval_buttons: Vec<Stateful<Div>> = [
            (500u64, "0.5s"),
            (1_000, "1s"),
            (2_000, "2s"),
            (5_000, "5s"),
        ]
        .into_iter()
        .map(|(millis, label)| {
            let active = active_interval == Duration::from_millis(millis);
            action_button(
                format!("settings-interval-{millis}"),
                label,
                if active {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    let _ = this
                        .dashboard
                        .apply(Command::SetInterval(Duration::from_millis(millis)));
                    cx.notify();
                }),
            )
        })
        .collect();

        Some(
            div()
                .id("settings-overlay")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                .occlude()
                .on_click(cx.listener(|this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.cancel_settings(cx);
                }))
                .child(
                    v_flex()
                        .id("settings-dialog")
                        .role(Role::Dialog)
                        .aria_label("表示設定")
                        .on_click(cx.listener(|_this, _event, _window, cx| {
                            cx.stop_propagation();
                        }))
                        .w(px(580.0))
                        .p_5()
                        .gap_4()
                        .rounded_lg()
                        .bg(rgb(palette().mantle))
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .shadow_lg()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .child("設定"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(on_fill_text_color(
                                            palette().muted,
                                            palette().mantle,
                                        )))
                                        .child(
                                            "変更は即座にプレビューされます。Ctrl/Cmd+Enter または「保存して閉じる」で永続化し、Esc またはキャンセルで元に戻します。",
                                        ),
                                ),
                        )
                        .when_some(self.settings_error, |this, message| {
                            this.child(
                                div()
                                    .id("settings-error")
                                    .role(Role::Alert)
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .bg(rgb(palette().base))
                                    .border_1()
                                    .border_color(rgb(palette().red))
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(
                                        palette().red,
                                        palette().base,
                                    )))
                                    .child(message),
                            )
                        })
                        .child(
                            v_flex()
                                .gap_2()
                                .child(section_title("テーマ（カラーモード）"))
                                .children(theme_rows),
                        )
                        .child(
                            v_flex()
                                .gap_2()
                                .child(section_title("更新間隔"))
                                .child(h_flex().items_center().gap_2().children(interval_buttons)),
                        )
                        .child(
                            v_flex()
                                .gap_2()
                                .child(section_title("表示オプション"))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("詳細パネルを表示（F2）"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-details",
                                            if details_visible { "ON" } else { "OFF" },
                                            if details_visible {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                let next = !this.dashboard.details_visible();
                                                let _ = this
                                                    .dashboard
                                                    .apply(Command::SetDetailsVisible(next));
                                                if !next
                                                    && this.focus_region == FocusRegion::Details
                                                {
                                                    this.focus_region = FocusRegion::Table;
                                                }
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("プロセスツリー表示"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-tree",
                                            if tree_view { "ON" } else { "OFF" },
                                            if tree_view {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                let next = !this.dashboard.tree_view();
                                                let _ =
                                                    this.dashboard.apply(Command::SetTreeView(next));
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("アプリアイコンを表示 (セッション内)"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-app-icons",
                                            if show_app_icons { "ON" } else { "OFF" },
                                            if show_app_icons {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.show_app_icons = !this.show_app_icons;
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("アプリ／バックグラウンドを分類表示 (セッション内)"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-group-by-type",
                                            if group_by_type { "ON" } else { "OFF" },
                                            if group_by_type {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.group_by_type = !this.group_by_type;
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("概要グラフ表示形式 (セッション内)"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-chart-style",
                                            chart_style.button_label(),
                                            if chart_style == ChartStyle::Pie {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.chart_style = this.chart_style.toggle();
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child({
                                    let (status_label, status_color) = match &update_status {
                                        UpdateStatus::Idle => (
                                            format!("現在: v{}", env!("CARGO_PKG_VERSION")),
                                            palette().subtext,
                                        ),
                                        UpdateStatus::Checking => {
                                            ("更新を確認中…".to_string(), palette().blue)
                                        }
                                        UpdateStatus::UpToDate { latest } => {
                                            (format!("最新です ({latest})"), palette().green)
                                        }
                                        UpdateStatus::Available { version, .. } => (
                                            format!("新バージョン {version} が利用可能"),
                                            palette().yellow,
                                        ),
                                        UpdateStatus::Installing { version } => (
                                            format!("{version} をダウンロード・検証中…"),
                                            palette().blue,
                                        ),
                                        UpdateStatus::Installed { version } => (
                                            format!("{version} を設置済み（再起動で反映）"),
                                            palette().green,
                                        ),
                                        UpdateStatus::Error(err) => {
                                            (format!("エラー: {err}"), palette().red)
                                        }
                                    };
                                    let is_available =
                                        matches!(update_status, UpdateStatus::Available { .. });
                                    let is_busy = matches!(
                                        update_status,
                                        UpdateStatus::Checking | UpdateStatus::Installing { .. }
                                    );
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(palette().text))
                                                        .child("アップデート (GitHub Releases)"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(status_color))
                                                        .overflow_hidden()
                                                        .child(status_label),
                                                ),
                                        )
                                        .child(if is_available {
                                            action_button(
                                                "settings-install-update",
                                                "更新をインストール",
                                                palette().blue,
                                                true,
                                                cx.listener(|this, _event, window, cx| {
                                                    this.focus_handle.focus(window, cx);
                                                    this.install_available_update(cx);
                                                }),
                                            )
                                        } else {
                                            action_button(
                                                "settings-check-update",
                                                "アップデート確認",
                                                palette().surface_hi,
                                                !is_busy,
                                                cx.listener(|this, _event, window, cx| {
                                                    this.focus_handle.focus(window, cx);
                                                    this.check_for_updates(cx);
                                                }),
                                            )
                                        })
                                }),
                        )
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .pt_1()
                                .child(action_button(
                                    "settings-reset",
                                    "デフォルトに戻す",
                                    palette().surface_hi,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.reset_settings_preview(cx);
                                    }),
                                ))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(action_button(
                                            "settings-cancel",
                                            "キャンセル",
                                            palette().surface_hi,
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.cancel_settings(cx);
                                            }),
                                        ))
                                        .child(action_button(
                                            "settings-save",
                                            "保存して閉じる",
                                            palette().blue,
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.commit_settings(cx);
                                            }),
                                        )),
                                ),
                        ),
                ),
        )
    }

    fn context_menu_overlay(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        if self.active_modal().is_some() {
            return None;
        }
        let menu = self.context_menu.clone()?;
        let menu_bg = palette().surface;
        let menu_border = palette().surface_hi;
        let item_hover = palette().surface_hi;

        type MenuClickHandler = Box<
            dyn Fn(&mut TaskManagerApp, &ClickEvent, &mut Window, &mut Context<TaskManagerApp>),
        >;
        let make_item = |id: &'static str,
                         label: &'static str,
                         enabled: bool,
                         danger: bool,
                         on_click: MenuClickHandler| {
            let fg = if !enabled {
                on_fill_text_color(palette().muted, menu_bg)
            } else if danger {
                on_fill_text_color(palette().red, menu_bg)
            } else {
                on_fill_text_color(palette().text, menu_bg)
            };
            div()
                .id(id)
                .role(Role::MenuItem)
                .aria_label(label)
                .w_full()
                .px_3()
                .py(px(6.0))
                .rounded_sm()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(fg))
                .when(enabled, |this| {
                    this.cursor_pointer()
                        .hover(move |style| style.bg(rgb(item_hover)))
                        .on_click(cx.listener(move |this, event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            on_click(this, event, window, cx);
                            cx.stop_propagation();
                        }))
                })
                .child(label)
        };

        let (estimated_height, aria_label, items_box): (f32, &'static str, Div) = match menu.target
        {
            ContextMenuTarget::Tab { index } => {
                let can_add = self.tabs.can_add();
                let can_close = self.tabs.can_close(index);
                let can_close_others = self.tabs.can_close_others(index);
                let can_close_right = self.tabs.can_close_right(index);

                let items = v_flex()
                    .gap(px(2.0))
                    .child(make_item(
                        "ctx-tab-duplicate",
                        "タブを複製",
                        can_add,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::Duplicate, cx);
                        }),
                    ))
                    .child(make_item(
                        "ctx-tab-close",
                        "タブを閉じる",
                        can_close,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::Close, cx);
                        }),
                    ))
                    .child(make_item(
                        "ctx-tab-close-others",
                        "他のタブを閉じる",
                        can_close_others,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::CloseOthers, cx);
                        }),
                    ))
                    .child(make_item(
                        "ctx-tab-close-right",
                        "右側のタブを閉じる",
                        can_close_right,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::CloseRight, cx);
                        }),
                    ));
                (144.0, "タブ操作メニュー", items)
            }
            ContextMenuTarget::Process {
                key,
                pid,
                name,
                command,
            } => {
                let platform = self.dashboard.platform_info();
                let protected = self.dashboard.is_protected(key);
                let can_term = signal_enabled(platform, protected, Signal::Terminate);
                let can_kill = signal_enabled(platform, protected, Signal::Kill);
                let has_cmd = !command.is_empty();
                let has_name = !name.is_empty();

                let name_for_copy = name.clone();
                let cmd_for_copy = command.clone();

                let items = v_flex()
                    .gap(px(2.0))
                    .child(make_item(
                        "ctx-proc-details",
                        "詳細を表示",
                        true,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::ShowDetails,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-copy-pid",
                        "PID をコピー",
                        true,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::CopyPid,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-copy-name",
                        "プロセス名をコピー",
                        has_name,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                name_for_copy.clone(),
                                String::new(),
                                ProcessContextAction::CopyName,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-copy-command",
                        "コマンドをコピー",
                        has_cmd,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                cmd_for_copy.clone(),
                                ProcessContextAction::CopyCommand,
                                cx,
                            );
                        }),
                    ))
                    .child(div().h(px(1.0)).my(px(2.0)).bg(rgb(menu_border)))
                    .child(make_item(
                        "ctx-proc-terminate",
                        "終了 (SIGTERM)",
                        can_term,
                        true,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::Terminate,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-force-kill",
                        "強制終了 (SIGKILL)",
                        can_kill,
                        true,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::ForceKill,
                                cx,
                            );
                        }),
                    ));
                (216.0, "プロセス操作メニュー", items)
            }
        };

        let clamped = clamp_menu_position(
            menu.position,
            window.viewport_size(),
            CONTEXT_MENU_WIDTH,
            estimated_height,
        );

        Some(
            div()
                .id("context-menu-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event, _window, cx| {
                        this.dismiss_context_menu(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _event, _window, cx| {
                        this.dismiss_context_menu(cx);
                    }),
                )
                .child(
                    div()
                        .id("context-menu")
                        .role(Role::Menu)
                        .aria_label(aria_label)
                        .absolute()
                        .left(clamped.x)
                        .top(clamped.y)
                        .w(px(CONTEXT_MENU_WIDTH))
                        .p_1()
                        .rounded_md()
                        .bg(rgb(menu_bg))
                        .border_1()
                        .border_color(rgb(menu_border))
                        .shadow_lg()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _event, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|_this, _event, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .child(items_box),
                ),
        )
    }
}

// ------------------------------------------------------- IME / text input

/// ネイティブの IME（Wayland text-input-v3 / X11 XIM）を絞り込み欄へ橋渡しする。
///
/// `gpui-pre-linux` は composition の変換中文字列を
/// [`Self::replace_and_mark_text_in_range`]、確定を
/// [`Self::replace_text_in_range`]、変換中止を [`Self::unmark_text`] として呼ぶ。
/// UTF-16 オフセットの解釈は共有の [`FilterInput`] が担当し、**確定済み文字列
/// だけ**を Dashboard に反映する。絞り込み編集中だけ
/// `accepts_text_input` が `true` になる。
impl EntityInputHandler for TaskManagerApp {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (text, actual) = self.filter_input.text_for_range(range);
        *adjusted_range = Some(actual);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.filter_input.selection(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.filter_input.marked_range()
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let outcome = self.filter_input.unmark();
        self.apply_input_outcome(outcome, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !accepts_filter_text_input(self.filter_editing, self.active_modal()) {
            return;
        }
        let outcome = self.filter_input.replace_text(range, text);
        self.apply_input_outcome(outcome, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !accepts_filter_text_input(self.filter_editing, self.active_modal()) {
            return;
        }
        let outcome = self
            .filter_input
            .replace_and_mark(range, new_text, new_selected_range);
        self.apply_input_outcome(outcome, cx);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // 変換候補ウィンドウを絞り込み欄の位置に出す。フィルタ欄は 1 行なので、
        // 行内の厳密なキャレット位置ではなく欄の矩形を返す。
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.filter_input.utf16_len())
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.filter_input.set_selection(range_utf16);
        cx.notify();
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        accepts_filter_text_input(self.filter_editing, self.active_modal())
    }

    fn text_input_configuration(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> TextInputConfiguration {
        TextInputConfiguration {
            autocorrect: false,
            suggestions: false,
            ..Default::default()
        }
    }
}

impl TaskManagerApp {
    fn sidebar(&mut self, summary: &Summary, cx: &mut Context<Self>) -> Stateful<Div> {
        let collapsed = self.sidebar_collapsed;
        let width = if collapsed {
            SIDEBAR_WIDTH_COLLAPSED
        } else {
            SIDEBAR_WIDTH_EXPANDED
        };
        let mut nav = v_flex()
            .id("sidebar-nav")
            .role(Role::Region)
            .aria_label("サイドメニュー")
            .flex_shrink_0()
            .w(px(width))
            .h_full()
            .px_2()
            .py_2()
            .gap_1()
            .bg(rgb(palette().mantle))
            .border_r_1()
            .border_color(rgb(palette().surface))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px_1()
                    .pb_2()
                    .when(!collapsed, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child("メニュー"),
                        )
                    })
                    .child(
                        div()
                            .id("sidebar-toggle")
                            .role(Role::Button)
                            .aria_label(if collapsed {
                                "サイドメニューを展開"
                            } else {
                                "サイドメニューを折りたたむ"
                            })
                            .px_2()
                            .py(px(2.0))
                            .rounded_sm()
                            .bg(rgb(palette().surface))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(on_fill_text_color(palette().text, palette().surface)))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.focus_handle.focus(window, cx);
                                this.sidebar_collapsed = !this.sidebar_collapsed;
                                cx.notify();
                            }))
                            .child(if collapsed { "»" } else { "«" }),
                    ),
            );

        for section in NavSection::ALL {
            let active = self.nav_section == section;
            let accent = section.accent();
            let row_bg = if active {
                palette().surface_hi
            } else {
                palette().mantle
            };
            let subtitle = match section {
                NavSection::Processes => {
                    format!("{} 件", format::format_count(summary.process_count))
                }
                NavSection::Performance => format!("CPU {:.0}%", summary.cpu_total),
                NavSection::Storage => {
                    format!("読 {}", format::format_rate(summary.disk_read_rate))
                }
                NavSection::Network => format!("↓ {}", format::format_rate(summary.rx_rate)),
            };
            let badge = div()
                .flex_shrink_0()
                .w(px(22.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .bg(rgb(if active { accent } else { palette().surface }))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(if active {
                    on_fill_text_color(palette().base, accent)
                } else {
                    on_fill_text_color(accent, palette().surface)
                }))
                .child(section.badge());

            let item = h_flex()
                .id(section.id())
                .role(Role::Button)
                .aria_label(section.label())
                .items_center()
                .gap_2()
                .px_2()
                .py(px(7.0))
                .rounded_md()
                .bg(rgb(row_bg))
                .border_1()
                .border_color(rgb(if active { accent } else { palette().mantle }))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(palette().surface)))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.nav_section = section;
                    cx.notify();
                }))
                .child(badge)
                .when(!collapsed, |this| {
                    this.child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(rgb(on_fill_text_color(
                                        if active {
                                            palette().text
                                        } else {
                                            palette().subtext
                                        },
                                        row_bg,
                                    )))
                                    .truncate()
                                    .child(section.label()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                                    .truncate()
                                    .child(subtitle),
                            ),
                    )
                });
            nav = nav.child(item);
        }

        nav
    }

    fn performance_view(&mut self, summary: &Summary) -> Stateful<Div> {
        let disk_read_hist: Vec<f32> = self.disk_read_history.iter().copied().collect();
        let disk_write_hist: Vec<f32> = self.disk_write_history.iter().copied().collect();
        let disk_max_rate = disk_read_hist
            .iter()
            .chain(disk_write_hist.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let net_max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let frequency = summary
            .frequency_mhz
            .map(|mhz| format!(" / {:.2} GHz", mhz as f32 / 1_000.0))
            .unwrap_or_default();

        let (app_totals, bg_totals) = self.compute_group_totals();
        let is_pie = self.chart_style == ChartStyle::Pie;

        let cpu_body = if is_pie {
            let idle = (100.0 - summary.cpu_total).max(0.0);
            let slices = vec![
                PieSlice {
                    label: "アプリ".into(),
                    value_text: format::format_cpu_percent(app_totals.cpu_percent).into(),
                    value: app_totals.cpu_percent,
                    color: palette().blue,
                },
                PieSlice {
                    label: "バック".into(),
                    value_text: format::format_cpu_percent(bg_totals.cpu_percent).into(),
                    value: bg_totals.cpu_percent,
                    color: palette().mauve,
                },
                PieSlice {
                    label: "アイドル".into(),
                    value_text: format::format_percent(idle).into(),
                    value: idle,
                    color: palette().surface_hi,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_percent(summary.cpu_total),
                    usage_color(summary.cpu_total),
                ))
                .child(kv(
                    "コア / 周波数",
                    format!("{} コア{}", summary.cores.len(), frequency),
                ))
                .child(kv(
                    "Load Average",
                    format::format_load_average(summary.load),
                ))
        } else {
            let core_bars =
                h_flex()
                    .gap_1()
                    .items_end()
                    .h(px(32.0))
                    .children(summary.cores.iter().map(|&pct| {
                        let h = (pct.clamp(0.0, 100.0) / 100.0) * 32.0;
                        div()
                            .flex_1()
                            .h(px(h.max(2.0)))
                            .rounded_sm()
                            .bg(rgb(usage_color(pct)))
                    }));
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(on_fill_text_color(
                            usage_color(summary.cpu_total),
                            palette().mantle,
                        )))
                        .child(format::format_percent(summary.cpu_total)),
                )
                .child(sparkline(&summary.cpu_history, 100.0, palette().blue, 56.0))
                .child(core_bars)
                .child(kv(
                    "コア / 周波数",
                    format!("{} コア{}", summary.cores.len(), frequency),
                ))
                .child(kv(
                    "Load Average",
                    format::format_load_average(summary.load),
                ))
        };

        let mem_body = if is_pie {
            let free = summary.mem_total.saturating_sub(summary.mem_used);
            let slices = vec![
                PieSlice {
                    label: "アプリ".into(),
                    value_text: format::format_bytes(app_totals.memory_bytes).into(),
                    value: app_totals.memory_bytes as f32,
                    color: palette().mauve,
                },
                PieSlice {
                    label: "バック".into(),
                    value_text: format::format_bytes(bg_totals.memory_bytes).into(),
                    value: bg_totals.memory_bytes as f32,
                    color: palette().blue,
                },
                PieSlice {
                    label: "空き".into(),
                    value_text: format::format_bytes(free).into(),
                    value: free as f32,
                    color: palette().surface_hi,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_percent(summary.mem_percent),
                    usage_color(summary.mem_percent),
                ))
                .child(kv(
                    "使用量",
                    format::format_used_of_total(summary.mem_used, summary.mem_total),
                ))
                .child(kv(
                    "スワップ",
                    format!(
                        "{} ({})",
                        format::format_used_of_total(summary.swap_used, summary.swap_total),
                        format::format_percent(summary.swap_percent)
                    ),
                ))
        } else {
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(on_fill_text_color(
                            usage_color(summary.mem_percent),
                            palette().mantle,
                        )))
                        .child(format::format_percent(summary.mem_percent)),
                )
                .child(sparkline(
                    &summary.mem_history,
                    100.0,
                    palette().mauve,
                    56.0,
                ))
                .child(metric_bar(
                    summary.mem_percent,
                    usage_color(summary.mem_percent),
                ))
                .child(kv(
                    "使用量",
                    format::format_used_of_total(summary.mem_used, summary.mem_total),
                ))
                .child(kv(
                    "スワップ",
                    format!(
                        "{} ({})",
                        format::format_used_of_total(summary.swap_used, summary.swap_total),
                        format::format_percent(summary.swap_percent)
                    ),
                ))
        };

        let storage_io_body = if is_pie {
            let total_io = summary
                .disk_read_rate
                .saturating_add(summary.disk_write_rate);
            let slices = vec![
                PieSlice {
                    label: "読込".into(),
                    value_text: format::format_rate(summary.disk_read_rate).into(),
                    value: summary.disk_read_rate as f32,
                    color: palette().green,
                },
                PieSlice {
                    label: "書込".into(),
                    value_text: format::format_rate(summary.disk_write_rate).into(),
                    value: summary.disk_write_rate as f32,
                    color: palette().yellow,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_rate(total_io),
                    palette().green,
                ))
                .child(kv(
                    "スケール上限",
                    format::format_rate(disk_max_rate as u64),
                ))
        } else {
            v_flex()
                .gap_2()
                .child(kv("読込速度", format::format_rate(summary.disk_read_rate)))
                .child(sparkline(
                    &disk_read_hist,
                    disk_max_rate,
                    palette().green,
                    36.0,
                ))
                .child(kv("書込速度", format::format_rate(summary.disk_write_rate)))
                .child(sparkline(
                    &disk_write_hist,
                    disk_max_rate,
                    palette().yellow,
                    36.0,
                ))
                .child(kv(
                    "スケール上限",
                    format::format_rate(disk_max_rate as u64),
                ))
        };

        let network_io_body = if is_pie {
            let total_net = summary.rx_rate.saturating_add(summary.tx_rate);
            let slices = vec![
                PieSlice {
                    label: "受信".into(),
                    value_text: format::format_rate(summary.rx_rate).into(),
                    value: summary.rx_rate as f32,
                    color: palette().teal,
                },
                PieSlice {
                    label: "送信".into(),
                    value_text: format::format_rate(summary.tx_rate).into(),
                    value: summary.tx_rate as f32,
                    color: palette().peach,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_rate(total_net),
                    palette().teal,
                ))
                .child(kv("スケール上限", format::format_rate(net_max_rate as u64)))
        } else {
            v_flex()
                .gap_2()
                .child(kv("受信速度", format::format_rate(summary.rx_rate)))
                .child(sparkline(
                    &summary.rx_history,
                    net_max_rate,
                    palette().teal,
                    36.0,
                ))
                .child(kv("送信速度", format::format_rate(summary.tx_rate)))
                .child(sparkline(
                    &summary.tx_history,
                    net_max_rate,
                    palette().peach,
                    36.0,
                ))
                .child(kv("スケール上限", format::format_rate(net_max_rate as u64)))
        };

        v_flex()
            .id("performance-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .child(section_title("パフォーマンス概要"))
            .child(
                h_flex()
                    .gap_3()
                    .items_stretch()
                    .child(card("CPU", palette().blue, cpu_body).flex_1().min_w_0())
                    .child(card("メモリ", palette().mauve, mem_body).flex_1().min_w_0()),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_stretch()
                    .child(
                        card("ストレージ I/O", palette().green, storage_io_body)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(
                        card("ネットワーク I/O", palette().teal, network_io_body)
                            .flex_1()
                            .min_w_0(),
                    ),
            )
    }

    fn storage_view(&mut self, summary: &Summary) -> Stateful<Div> {
        let disk_read_hist: Vec<f32> = self.disk_read_history.iter().copied().collect();
        let disk_write_hist: Vec<f32> = self.disk_write_history.iter().copied().collect();
        let max_rate = disk_read_hist
            .iter()
            .chain(disk_write_hist.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let total_io = summary
            .disk_read_rate
            .saturating_add(summary.disk_write_rate);
        let is_pie = self.chart_style == ChartStyle::Pie;

        let summary_body = if is_pie {
            let slices = vec![
                PieSlice {
                    label: "読込".into(),
                    value_text: format::format_rate(summary.disk_read_rate).into(),
                    value: summary.disk_read_rate as f32,
                    color: palette().green,
                },
                PieSlice {
                    label: "書込".into(),
                    value_text: format::format_rate(summary.disk_write_rate).into(),
                    value: summary.disk_write_rate as f32,
                    color: palette().yellow,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    92.0,
                    format::format_rate(total_io),
                    palette().green,
                ))
                .child(kv(
                    "マウント数",
                    format!("{} ボリューム", summary.disks.len()),
                ))
        } else {
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_4()
                        .child(kv("合計 読込", format::format_rate(summary.disk_read_rate)))
                        .child(kv(
                            "合計 書込",
                            format::format_rate(summary.disk_write_rate),
                        ))
                        .child(kv("合計 I/O", format::format_rate(total_io))),
                )
                .child(sparkline(&disk_read_hist, max_rate, palette().green, 34.0))
                .child(sparkline(
                    &disk_write_hist,
                    max_rate,
                    palette().yellow,
                    34.0,
                ))
                .child(kv("スケール上限", format::format_rate(max_rate as u64)))
        };

        let mut container = v_flex()
            .id("storage-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .child(section_title("ストレージ"))
            .child(card("ストレージ I/O 速度", palette().green, summary_body))
            .child(section_title("ボリューム一覧"));

        if summary.disks.is_empty() {
            container = container.child(
                div()
                    .text_sm()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                    .child("検出されたストレージボリュームはありません。"),
            );
        } else {
            for disk in &summary.disks {
                let body = if is_pie {
                    let free_pct = (100.0 - disk.percent).max(0.0);
                    let slices = vec![
                        PieSlice {
                            label: "使用中".into(),
                            value_text: format::format_bytes(disk.used_bytes).into(),
                            value: disk.percent,
                            color: usage_color(disk.percent),
                        },
                        PieSlice {
                            label: "空き".into(),
                            value_text: format::format_bytes(disk.available_bytes).into(),
                            value: free_pct,
                            color: palette().surface_hi,
                        },
                    ];
                    v_flex()
                        .gap_2()
                        .child(pie_chart_with_legend(
                            &slices,
                            72.0,
                            format!("{:.0}%", disk.percent),
                            usage_color(disk.percent),
                        ))
                        .child(kv(
                            "読込 / 書込",
                            format!(
                                "読 {} · 書 {}",
                                format::format_rate(disk.read_rate),
                                format::format_rate(disk.write_rate)
                            ),
                        ))
                } else {
                    v_flex()
                        .gap_2()
                        .child(metric_bar(disk.percent, usage_color(disk.percent)))
                        .child(kv(
                            "使用容量",
                            format!(
                                "{} ({:.1}%)",
                                format::format_used_of_total(disk.used_bytes, disk.total_bytes),
                                disk.percent
                            ),
                        ))
                        .child(kv("空き容量", format::format_bytes(disk.available_bytes)))
                        .child(kv(
                            "読込 / 書込",
                            format!(
                                "読 {} · 書 {}",
                                format::format_rate(disk.read_rate),
                                format::format_rate(disk.write_rate)
                            ),
                        ))
                };
                container = container.child(card(&disk.mount, usage_color(disk.percent), body));
            }
        }
        container
    }

    fn network_view(&mut self, summary: &Summary) -> Stateful<Div> {
        let max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let total_net = summary.rx_rate.saturating_add(summary.tx_rate);
        let is_pie = self.chart_style == ChartStyle::Pie;

        let summary_body = if is_pie {
            let slices = vec![
                PieSlice {
                    label: "受信".into(),
                    value_text: format::format_rate(summary.rx_rate).into(),
                    value: summary.rx_rate as f32,
                    color: palette().teal,
                },
                PieSlice {
                    label: "送信".into(),
                    value_text: format::format_rate(summary.tx_rate).into(),
                    value: summary.tx_rate as f32,
                    color: palette().peach,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    92.0,
                    format::format_rate(total_net),
                    palette().teal,
                ))
                .child(kv("スケール上限", format::format_rate(max_rate as u64)))
        } else {
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_4()
                        .child(kv("受信速度", format::format_rate(summary.rx_rate)))
                        .child(kv("送信速度", format::format_rate(summary.tx_rate)))
                        .child(kv("合計", format::format_rate(total_net))),
                )
                .child(sparkline(
                    &summary.rx_history,
                    max_rate,
                    palette().teal,
                    34.0,
                ))
                .child(sparkline(
                    &summary.tx_history,
                    max_rate,
                    palette().peach,
                    34.0,
                ))
                .child(kv("スケール上限", format::format_rate(max_rate as u64)))
        };

        let interfaces: Vec<(String, u64, u64)> = self
            .dashboard
            .snapshot()
            .map(|s| {
                s.network
                    .interfaces
                    .iter()
                    .map(|iface| {
                        (
                            iface.name.clone(),
                            iface.received_bytes,
                            iface.transmitted_bytes,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut container = v_flex()
            .id("network-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .child(section_title("ネットワーク"))
            .child(card("スループット", palette().teal, summary_body))
            .child(section_title("インターフェース一覧"));

        if interfaces.is_empty() {
            container = container.child(
                div()
                    .text_sm()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                    .child("検出されたネットワークインターフェースはありません。"),
            );
        } else {
            for (name, rx_total, tx_total) in interfaces {
                let body = v_flex()
                    .gap_1()
                    .child(kv("累積受信", format::format_bytes(rx_total)))
                    .child(kv("累積送信", format::format_bytes(tx_total)));
                container = container.child(card(&name, palette().teal, body));
            }
        }
        container
    }
}

impl Render for TaskManagerApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar_width = if self.sidebar_collapsed {
            SIDEBAR_WIDTH_COLLAPSED
        } else {
            SIDEBAR_WIDTH_EXPANDED
        };
        let content_width = (f32::from(window.viewport_size().width) - sidebar_width).max(0.0);
        let layout = responsive_layout(content_width);
        let summary = self.summary();
        let top = self.top_bar(&summary, cx);
        let sidebar = self.sidebar(&summary, cx);
        let body = match self.nav_section {
            NavSection::Processes => {
                let tabs = self.tab_bar(cx);
                let overview = self.overview(&summary, layout);
                let toolbar = self.toolbar(&summary, layout, cx);
                let main = self.main_area(layout, cx);
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(tabs)
                    .child(overview)
                    .child(toolbar)
                    .child(main)
            }
            NavSection::Performance => v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(self.performance_view(&summary)),
            NavSection::Storage => v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(self.storage_view(&summary)),
            NavSection::Network => v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(self.network_view(&summary)),
        };
        let status = self.status_bar(&summary);
        let context_menu = self.context_menu_overlay(window, cx);
        let modal = match self.active_modal() {
            Some(ActiveModal::ConfirmKill) => self.kill_dialog(cx),
            Some(ActiveModal::Settings) => self.settings_overlay(cx),
            Some(ActiveModal::Help) => self.help_overlay(cx),
            None => None,
        };

        div()
            .id("task-manager-root")
            .role(Role::Main)
            .aria_label("GPUI Task Manager")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(palette().base))
            .text_color(rgb(palette().text))
            .child(top)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(sidebar)
                    .child(body),
            )
            .child(status)
            .children(context_menu)
            .children(modal)
    }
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

/// Replaces local identifiers with generic values for public screenshots.
///
/// The rules are shared with the agent's `--redact` snapshot endpoint so the
/// native UI and the JSON evidence hide the same set of identifiers.
fn redact_text(text: &str, hostname: &str) -> String {
    let (home, user) = cached_redaction_env();
    let ids = tm_core::redact::RedactionIdentifiers {
        home,
        user,
        hostname,
    };
    tm_core::redact::redact_text(text, &ids)
}

fn display_for_dashboard(dashboard: &Dashboard, redact: bool, value: &str) -> String {
    if redact {
        let hostname = dashboard
            .snapshot()
            .and_then(|snapshot| snapshot.hostname.as_deref())
            .unwrap_or("");
        redact_text(value, hostname)
    } else {
        value.to_string()
    }
}

fn total_disk_io_rates(disks: &[tm_core::DiskUsageSnapshot]) -> (u64, u64) {
    let mut seen_devices = std::collections::HashSet::new();
    disks.iter().fold((0u64, 0u64), |(r, w), disk| {
        if let Some(dev) = disk.device_name.as_deref() {
            if !seen_devices.insert(dev) {
                return (r, w);
            }
        }
        (
            r.saturating_add(disk.read_bytes_per_sec),
            w.saturating_add(disk.written_bytes_per_sec),
        )
    })
}

fn push_bounded(buf: &mut VecDeque<f32>, value: f32, cap: usize) {
    if buf.len() >= cap {
        buf.pop_front();
    }
    buf.push_back(value);
}

fn build_summary(dashboard: &Dashboard, redact: bool) -> Summary {
    let snapshot = dashboard.snapshot();
    let (disk_read_rate, disk_write_rate) = snapshot
        .map(|s| total_disk_io_rates(&s.disks))
        .unwrap_or((0, 0));
    let cpu_history = dashboard.history().cpu_percent.iter().copied().collect();
    let mem_history = dashboard.history().memory_percent.iter().copied().collect();
    let rx_history = dashboard
        .history()
        .network_rx_rate
        .iter()
        .map(|&value| value as f32)
        .collect();
    let tx_history = dashboard
        .history()
        .network_tx_rate
        .iter()
        .map(|&value| value as f32)
        .collect();
    Summary {
        cpu_total: snapshot.map(|s| s.cpu.total_percent).unwrap_or(0.0),
        cores: snapshot
            .map(|s| s.cpu.per_core_percent.clone())
            .unwrap_or_default(),
        load: snapshot.map(|s| s.cpu.load_average).unwrap_or([0.0; 3]),
        uptime_secs: snapshot.map(|s| s.cpu.uptime_secs).unwrap_or(0),
        frequency_mhz: snapshot.and_then(|s| s.cpu.frequency_mhz),
        mem_used: snapshot.map(|s| s.memory.used_bytes).unwrap_or(0),
        mem_total: snapshot.map(|s| s.memory.total_bytes).unwrap_or(0),
        mem_percent: snapshot.map(|s| s.memory.used_percent()).unwrap_or(0.0),
        swap_used: snapshot.map(|s| s.memory.swap_used_bytes).unwrap_or(0),
        swap_total: snapshot.map(|s| s.memory.swap_total_bytes).unwrap_or(0),
        swap_percent: snapshot
            .map(|s| s.memory.swap_used_percent())
            .unwrap_or(0.0),
        rx_rate: dashboard.network_rates().0,
        tx_rate: dashboard.network_rates().1,
        disk_read_rate,
        disk_write_rate,
        process_count: snapshot.map(|s| s.process_count()).unwrap_or(0),
        visible_count: dashboard.visible_count(),
        hostname: snapshot
            .and_then(|s| s.hostname.as_deref())
            .map(|host| display_for_dashboard(dashboard, redact, host))
            .unwrap_or_else(|| "—".to_string()),
        kernel: snapshot
            .and_then(|s| s.kernel_version.clone())
            .unwrap_or_else(|| "—".to_string()),
        sampled_at: snapshot.map(|s| s.sampled_at),
        paused: dashboard.paused(),
        interval_ms: dashboard.interval().as_millis() as u64,
        disks: snapshot
            .map(|s| {
                s.disks
                    .iter()
                    .map(|disk| DiskRow {
                        mount: display_for_dashboard(dashboard, redact, &disk.mount_point),
                        percent: disk.used_percent(),
                        used_bytes: disk.used_bytes,
                        total_bytes: disk.total_bytes,
                        available_bytes: disk.available_bytes,
                        read_rate: disk.read_bytes_per_sec,
                        write_rate: disk.written_bytes_per_sec,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        cpu_history,
        mem_history,
        rx_history,
        tx_history,
    }
}

fn cached_summary(
    cache: &mut Option<SummaryCache>,
    dashboard: &Dashboard,
    redact: bool,
) -> Arc<Summary> {
    let key = (dashboard.summary_generation(), redact);
    if let Some(entry) = cache.as_ref() {
        if entry.key == key {
            return Arc::clone(&entry.summary);
        }
    }
    let summary = Arc::new(build_summary(dashboard, redact));
    *cache = Some(SummaryCache {
        key,
        summary: Arc::clone(&summary),
    });
    summary
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Resolved intent for one keystroke in the native shell.
///
/// A pure resolver keeps the native/Web keyboard contract testable without a
/// GPUI window and guarantees that navigation cannot fire while text is being
/// edited: the dispatcher below only executes what this function returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAction {
    /// Esc while editing the filter: clear it and leave edit mode.
    CancelFilter,
    /// Enter while editing the filter: leave edit mode (IME commits itself).
    CommitFilter,
    /// Backspace while editing the filter (native platform does not handle it).
    BackspaceFilter,
    /// Ctrl/Cmd+F: focus the filter entry.
    BeginFilter,
    /// Ctrl/Cmd+K: request termination of the selected process.
    RequestTerminate,
    /// Arrow / Page / Home / End: move the selection by this many rows.
    SelectRelative(i32),
    /// Left arrow: collapse the selected tree node when expanded.
    CollapseTreeNode,
    /// Right arrow: expand the selected tree node when collapsed.
    ExpandTreeNode,
    TogglePaused,
    ToggleDetails,
    Refresh,
    ShowSettings,
    ShowHelp,
    ClearFilter,
    /// Tab: cycle keyboard focus forward across major regions.
    FocusNextRegion,
    /// Shift+Tab: cycle keyboard focus backward across major regions.
    FocusPrevRegion,
    NewTab,
    CloseTab,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ContextMenuTarget {
    Tab {
        index: usize,
    },
    Process {
        key: ProcessKey,
        pid: u32,
        name: String,
        command: String,
    },
}

#[derive(Clone, Debug)]
struct ContextMenuState {
    target: ContextMenuTarget,
    position: Point<Pixels>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabContextAction {
    Duplicate,
    Close,
    CloseOthers,
    CloseRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessContextAction {
    ShowDetails,
    CopyPid,
    CopyName,
    CopyCommand,
    Terminate,
    ForceKill,
}

/// Clamps a floating context menu position so it stays inside the viewport.
fn clamp_menu_position(
    pos: Point<Pixels>,
    viewport: Size<Pixels>,
    menu_width: f32,
    menu_height: f32,
) -> Point<Pixels> {
    let max_x =
        (f32::from(viewport.width) - menu_width - CONTEXT_MENU_MARGIN).max(CONTEXT_MENU_MARGIN);
    let max_y =
        (f32::from(viewport.height) - menu_height - CONTEXT_MENU_MARGIN).max(CONTEXT_MENU_MARGIN);
    let x = f32::from(pos.x).clamp(CONTEXT_MENU_MARGIN, max_x);
    let y = f32::from(pos.y).clamp(CONTEXT_MENU_MARGIN, max_y);
    point(px(x), px(y))
}

/// Single active modal overlay for the native shell.
///
/// Unifying overlays into one enum guarantees that visual layering and keyboard
/// dispatch always agree, and `ConfirmKill` strictly outranks `Help`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveModal {
    ConfirmKill,
    Settings,
    Help,
}

fn resolve_active_modal(
    has_pending_kill: bool,
    settings_open: bool,
    help_open: bool,
) -> Option<ActiveModal> {
    if has_pending_kill {
        Some(ActiveModal::ConfirmKill)
    } else if settings_open {
        Some(ActiveModal::Settings)
    } else if help_open {
        Some(ActiveModal::Help)
    } else {
        None
    }
}

/// Only accept IME / text input into the filter box when filter editing is
/// active and no modal overlay is currently blocking the main view.
fn accepts_filter_text_input(filter_editing: bool, active_modal: Option<ActiveModal>) -> bool {
    filter_editing && active_modal.is_none()
}

/// Top-level keyboard focus regions cycled with `Tab` / `Shift+Tab`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusRegion {
    Filter,
    Table,
    Details,
}

impl FocusRegion {
    fn step(self, reverse: bool, details_visible: bool) -> Self {
        if !details_visible {
            return match self {
                Self::Filter => Self::Table,
                Self::Table | Self::Details => Self::Filter,
            };
        }
        match (self, reverse) {
            (Self::Filter, false) => Self::Table,
            (Self::Table, false) => Self::Details,
            (Self::Details, false) => Self::Filter,
            (Self::Filter, true) => Self::Details,
            (Self::Table, true) => Self::Filter,
            (Self::Details, true) => Self::Table,
        }
    }
}

/// Resolves a key press to a shell action without touching GPUI state.
///
/// `editing_text` mirrors `TaskManagerApp::filter_editing`, which is `true` for
/// the whole IME session (including uncommitted composition). While it is set,
/// only the three text-editing keys are resolved: arrows, Page keys, Home/End
/// and shell shortcuts must reach the input method / browser instead, matching
/// the Web shell's rule that navigation never steals text input.
///
/// `composing` mirrors `FilterInput::is_composing`: while a conversion is in
/// flight *no* key resolves here — Enter commits the candidate, Esc cancels
/// it, Backspace edits the marked range and arrows move within it, all inside
/// the input method. Resolving any of them in the shell (and stopping
/// propagation) would commit or discard the composition behind the IME's back.
fn key_action(
    key: &str,
    modifiers: Modifiers,
    editing_text: bool,
    composing: bool,
) -> Option<KeyAction> {
    if composing {
        return None;
    }
    // Tab / Shift+Tab cycles focus across major regions in both normal and
    // filter-editing modes (unless another modifier is held or IME is composing).
    if key == "tab"
        && !modifiers.control
        && !modifiers.platform
        && !modifiers.alt
        && !modifiers.function
    {
        return Some(if modifiers.shift {
            KeyAction::FocusPrevRegion
        } else {
            KeyAction::FocusNextRegion
        });
    }
    if editing_text {
        // Let the platform handle word deletion and other modified editing keys.
        if modifiers.control || modifiers.platform || modifiers.alt || modifiers.function {
            return None;
        }
        return match key {
            "escape" => Some(KeyAction::CancelFilter),
            "enter" => Some(KeyAction::CommitFilter),
            "backspace" => Some(KeyAction::BackspaceFilter),
            _ => None,
        };
    }

    // Shift/Alt/Fn combinations can be IME candidate or text-selection gestures;
    // never treat them as shell shortcuts. Ctrl (Linux/Windows) and Cmd (macOS)
    // are equivalent, so the same shortcut works cross-shell (R3-A03).
    if modifiers.alt || modifiers.shift || modifiers.function {
        return None;
    }
    let primary = modifiers.control || modifiers.platform;
    match (primary, key) {
        (true, "f") => Some(KeyAction::BeginFilter),
        (true, "k") => Some(KeyAction::RequestTerminate),
        (true, ",") => Some(KeyAction::ShowSettings),
        (true, "t") => Some(KeyAction::NewTab),
        (true, "w") => Some(KeyAction::CloseTab),
        (false, "up") => Some(KeyAction::SelectRelative(-1)),
        (false, "down") => Some(KeyAction::SelectRelative(1)),
        (false, "left") => Some(KeyAction::CollapseTreeNode),
        (false, "right") => Some(KeyAction::ExpandTreeNode),
        (false, "pageup") => Some(KeyAction::SelectRelative(-10)),
        (false, "pagedown") => Some(KeyAction::SelectRelative(10)),
        (false, "home") => Some(KeyAction::SelectRelative(-1_000_000)),
        (false, "end") => Some(KeyAction::SelectRelative(1_000_000)),
        (false, "space") => Some(KeyAction::TogglePaused),
        (false, "f2") => Some(KeyAction::ToggleDetails),
        (false, "f5") => Some(KeyAction::Refresh),
        (false, "f1") => Some(KeyAction::ShowHelp),
        (false, "escape") => Some(KeyAction::ClearFilter),
        _ => None,
    }
}

/// Maps a key press while the confirmation dialog is open to a safe action.
///
/// A single Enter always cancels; confirming a signal requires Ctrl/Cmd+Enter or
/// an explicit click on the confirm button. This is the safety-critical part of
/// the dialog: an accidental Enter must never terminate a process.
/// Safe keyboard actions available while the Settings modal is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsModalAction {
    Cancel,
    Commit,
}

/// Resolves key presses inside the Settings modal: Esc or Ctrl/Cmd+, cancels
/// (restoring the snapshot), and Ctrl/Cmd+Enter commits.
fn settings_modal_action(key: &str, modifiers: Modifiers) -> Option<SettingsModalAction> {
    if modifiers.alt || modifiers.shift || modifiers.function {
        return None;
    }
    let primary = modifiers.control || modifiers.platform;
    match (primary, key) {
        (false, "escape") | (true, ",") => Some(SettingsModalAction::Cancel),
        (true, "enter") => Some(SettingsModalAction::Commit),
        _ => None,
    }
}

/// Finalizes a settings modal commit based on the persistence outcome.
///
/// Returns `true` when the modal closes (save succeeded). On error, retains
/// `snapshot` so Cancel/Esc can still roll back cleanly and records the
/// redacted error notice for display inside the modal.
fn finish_settings_commit(
    snapshot: &mut Option<SettingsSnapshot>,
    error: &mut Option<&'static str>,
    save_result: Result<(), &'static str>,
) -> bool {
    match save_result {
        Ok(()) => {
            *snapshot = None;
            *error = None;
            true
        }
        Err(notice) => {
            *error = Some(notice);
            false
        }
    }
}

fn dialog_command(key: &str, modifiers: Modifiers) -> Option<Command> {
    match key {
        "escape" => Some(Command::CancelKill),
        "enter" if modifiers.control || modifiers.platform => Some(Command::ConfirmKill),
        "enter" => Some(Command::CancelKill),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    // Explicit imports: the crate-root `use gpui_kit::*` re-exports a `test`
    // attribute macro that would shadow the built-in `#[test]` if `super::*`
    // were imported here.
    use super::{
        accepts_filter_text_input, cached_redaction_env, cached_summary, cgroup_group_text,
        clamp_menu_position, dialog_command, finish_settings_commit, init_native_visibility,
        key_action, power_summary_text, redact_text, resolve_active_modal, resolve_redaction_env,
        responsive_layout, settings_modal_action, signal_enabled, startup_window_visibility,
        ActiveModal, BackendInit, ChartStyle, FocusRegion, GroupTotals, KeyAction,
        SettingsModalAction, SettingsSnapshot, SummaryCache, CONTEXT_MENU_MARGIN, DETAILS_WIDTH,
        FILTER_BOX_WIDTH, MIN_DETAILS_WIDTH, NARROW_FILTER_BOX_WIDTH, NARROW_LAYOUT_WIDTH,
        OVERVIEW_CARD_HEIGHT,
    };
    use gpui_kit::{point, px, size, Modifiers};
    use std::sync::Arc;
    use std::time::Duration;
    use tm_core::demo::DemoProbe;
    use tm_core::{PlatformInfo, Signal, SystemProbe, WindowVisibility};
    use tm_viewmodel::{Command, Dashboard, DEFAULT_REFRESH_INTERVAL};

    fn plain() -> Modifiers {
        Modifiers::default()
    }

    fn ctrl() -> Modifiers {
        Modifiers {
            control: true,
            ..Modifiers::default()
        }
    }

    fn cmd() -> Modifiers {
        Modifiers {
            platform: true,
            ..Modifiers::default()
        }
    }

    #[test]
    fn enter_cancels_the_confirmation_dialog() {
        assert_eq!(dialog_command("enter", plain()), Some(Command::CancelKill));
    }

    #[test]
    fn ctrl_enter_confirms_the_confirmation_dialog() {
        assert_eq!(dialog_command("enter", ctrl()), Some(Command::ConfirmKill));
    }

    #[test]
    fn cmd_enter_confirms_the_confirmation_dialog() {
        assert_eq!(dialog_command("enter", cmd()), Some(Command::ConfirmKill));
    }

    #[test]
    fn escape_cancels_the_confirmation_dialog() {
        assert_eq!(dialog_command("escape", plain()), Some(Command::CancelKill));
    }

    #[test]
    fn other_keys_are_ignored_while_the_dialog_is_open() {
        assert_eq!(dialog_command("down", plain()), None);
        assert_eq!(dialog_command("space", plain()), None);
        assert_eq!(dialog_command("enter", ctrl()), Some(Command::ConfirmKill));
        assert_eq!(dialog_command("enter", cmd()), Some(Command::ConfirmKill));
    }

    #[test]
    fn left_and_right_arrows_map_to_tree_collapse_and_expand() {
        assert_eq!(
            key_action("left", plain(), false, false),
            Some(KeyAction::CollapseTreeNode)
        );
        assert_eq!(
            key_action("right", plain(), false, false),
            Some(KeyAction::ExpandTreeNode)
        );
        assert_eq!(key_action("left", plain(), true, false), None);
        assert_eq!(key_action("right", plain(), true, false), None);
        assert_eq!(key_action("left", plain(), false, true), None);
        assert_eq!(key_action("right", plain(), false, true), None);
    }

    #[test]
    fn ctrl_and_cmd_start_filter_editing() {
        assert_eq!(
            key_action("f", ctrl(), false, false),
            Some(KeyAction::BeginFilter)
        );
        assert_eq!(
            key_action("f", cmd(), false, false),
            Some(KeyAction::BeginFilter)
        );
    }

    #[test]
    fn ctrl_and_cmd_request_termination() {
        assert_eq!(
            key_action("k", ctrl(), false, false),
            Some(KeyAction::RequestTerminate)
        );
        assert_eq!(
            key_action("k", cmd(), false, false),
            Some(KeyAction::RequestTerminate)
        );
    }

    #[test]
    fn plain_keys_resolve_to_navigation_and_shell_commands() {
        let expected = [
            ("up", KeyAction::SelectRelative(-1)),
            ("down", KeyAction::SelectRelative(1)),
            ("pageup", KeyAction::SelectRelative(-10)),
            ("pagedown", KeyAction::SelectRelative(10)),
            ("home", KeyAction::SelectRelative(-1_000_000)),
            ("end", KeyAction::SelectRelative(1_000_000)),
            ("space", KeyAction::TogglePaused),
            ("f2", KeyAction::ToggleDetails),
            ("f5", KeyAction::Refresh),
            ("f1", KeyAction::ShowHelp),
            ("escape", KeyAction::ClearFilter),
        ];
        for (key, action) in expected {
            assert_eq!(
                key_action(key, plain(), false, false),
                Some(action),
                "{key}"
            );
        }
    }

    #[test]
    fn navigation_never_fires_while_filter_text_is_being_edited() {
        // R3-A02: arrows, page keys and Home/End are IME candidate / caret keys.
        for key in [
            "up", "down", "pageup", "pagedown", "home", "end", "space", "f1", "f2", "f5",
        ] {
            assert_eq!(
                key_action(key, plain(), true, false),
                None,
                "{key} must not navigate during text input"
            );
        }
    }

    #[test]
    fn shell_shortcuts_never_fire_while_filter_text_is_being_edited() {
        for modifiers in [ctrl(), cmd()] {
            for key in ["f", "k", "up", "f2", "f5"] {
                assert_eq!(
                    key_action(key, modifiers, true, false),
                    None,
                    "shortcut must not fire during text input: {key}"
                );
            }
        }
    }

    #[test]
    fn editing_keys_still_work_while_filter_text_is_being_edited() {
        assert_eq!(
            key_action("escape", plain(), true, false),
            Some(KeyAction::CancelFilter)
        );
        assert_eq!(
            key_action("enter", plain(), true, false),
            Some(KeyAction::CommitFilter)
        );
        assert_eq!(
            key_action("backspace", plain(), true, false),
            Some(KeyAction::BackspaceFilter)
        );
        // Text keystrokes stay with the platform IME / browser input mirror.
        assert_eq!(key_action("a", plain(), true, false), None);
        assert_eq!(key_action("あ", plain(), true, false), None);
    }

    #[test]
    fn modified_editing_keys_are_left_to_the_platform() {
        for modifiers in [ctrl(), cmd()] {
            assert_eq!(key_action("backspace", modifiers, true, false), None);
        }
    }

    #[test]
    fn composing_keys_are_left_to_the_input_method() {
        // During an uncommitted conversion every editing/navigation key must
        // resolve to nothing so the platform IME receives it: Enter commits
        // the candidate, Esc cancels it, Backspace edits the marked range
        // and arrows move the candidate selection.
        for key in [
            "escape",
            "enter",
            "backspace",
            "up",
            "down",
            "pageup",
            "pagedown",
            "home",
            "end",
            "space",
            "f1",
            "f2",
            "f5",
            "f",
            "k",
            "a",
        ] {
            for editing in [true, false] {
                assert_eq!(
                    key_action(key, plain(), editing, true),
                    None,
                    "{key} must reach the IME while composing (editing={editing})"
                );
            }
        }
        for modifiers in [ctrl(), cmd()] {
            for key in ["escape", "enter", "backspace", "f", "k"] {
                assert_eq!(key_action(key, modifiers, true, true), None, "{key}");
            }
        }
        // Once the composition commits, the ordinary editing keys resolve
        // again: the guard is scoped to the marked range, not to edit mode.
        assert_eq!(
            key_action("enter", plain(), true, false),
            Some(KeyAction::CommitFilter)
        );
        assert_eq!(
            key_action("escape", plain(), true, false),
            Some(KeyAction::CancelFilter)
        );
        assert_eq!(
            key_action("backspace", plain(), true, false),
            Some(KeyAction::BackspaceFilter)
        );
    }

    #[test]
    fn only_selection_commands_scroll_the_selected_row_into_view() {
        use tm_viewmodel::FilterPresetId;

        for command in [
            Command::Select(None),
            Command::SelectRelative(-1),
            Command::SelectRelative(1),
            Command::ApplyFilterPreset(FilterPresetId::All),
            Command::SetFilterText("firefox".to_string()),
            Command::ClearFilter,
        ] {
            assert!(
                super::TaskManagerApp::should_scroll_to_selected(&command),
                "{command:?} must scroll to the selection"
            );
        }
        // The sampling tick (and every presentation-only command) must never
        // steal the scroll position from a user who scrolled away to read.
        for command in [
            Command::Tick,
            Command::SetPaused(true),
            Command::ToggleDetails,
            Command::SetDetailsVisible(false),
            Command::ToggleTreeView,
            Command::SetTreeView(true),
            Command::SetInterval(Duration::from_millis(1_000)),
            Command::SetWindowVisibility(WindowVisibility::Hidden),
            Command::CancelKill,
        ] {
            assert!(
                !super::TaskManagerApp::should_scroll_to_selected(&command),
                "{command:?} must not steal the scroll position"
            );
        }
    }

    #[test]
    fn shift_alt_and_function_keys_are_not_shortcuts() {
        for modifiers in [
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            Modifiers {
                function: true,
                ..Modifiers::default()
            },
        ] {
            for key in ["f", "k", "up", "f2"] {
                assert_eq!(key_action(key, modifiers, false, false), None, "{key}");
            }
        }
    }

    #[test]
    fn windows_signal_buttons_disable_only_stop_and_continue() {
        // R2X-P2: the gate is per signal, not per section. Terminate/Kill keep
        // working on Windows while SIGSTOP/SIGCONT are disabled.
        let platform = PlatformInfo::native("Windows 11 Pro");
        assert!(signal_enabled(&platform, false, Signal::Terminate));
        assert!(signal_enabled(&platform, false, Signal::Kill));
        assert!(!signal_enabled(&platform, false, Signal::Stop));
        assert!(!signal_enabled(&platform, false, Signal::Continue));
    }

    #[test]
    fn linux_signal_buttons_all_enabled_when_unprotected() {
        let platform = PlatformInfo::native("Linux");
        for signal in [
            Signal::Terminate,
            Signal::Kill,
            Signal::Stop,
            Signal::Continue,
        ] {
            assert!(signal_enabled(&platform, false, signal), "{signal:?}");
        }
    }

    #[test]
    fn protected_process_disables_every_signal() {
        let platform = PlatformInfo::native("Linux");
        for signal in [
            Signal::Terminate,
            Signal::Kill,
            Signal::Stop,
            Signal::Continue,
        ] {
            assert!(!signal_enabled(&platform, true, signal), "{signal:?}");
        }
    }

    #[test]
    fn read_only_backend_disables_every_signal() {
        for platform in [
            PlatformInfo::native_read_only("Linux (エージェント経由)"),
            PlatformInfo::demo(),
        ] {
            for signal in [
                Signal::Terminate,
                Signal::Kill,
                Signal::Stop,
                Signal::Continue,
            ] {
                assert!(!signal_enabled(&platform, false, signal), "{signal:?}");
            }
        }
    }

    #[test]
    fn explicit_demo_stays_demo_without_creating_a_native_probe() {
        // R3-S02B: `--demo` remains the explicit opt-in and must not depend on
        // native probe availability, matching the `main.rs` preflight.
        let called = std::cell::Cell::new(false);
        let init = BackendInit::resolve(true, || {
            called.set(true);
            Ok::<_, tm_core::ProbeError>(())
        });
        assert_eq!(init, BackendInit::Demo);
        assert!(init.is_demo());
        assert_eq!(init.startup_status(), None);
        assert!(!called.get(), "demo mode must not create a native probe");
    }

    #[test]
    fn native_probe_success_starts_live_without_error_status() {
        let init = BackendInit::resolve(false, || Ok::<_, tm_core::ProbeError>(()));
        assert_eq!(init, BackendInit::Native(()));
        assert!(!init.is_demo());
        assert_eq!(init.startup_status(), None);
    }

    #[test]
    fn probe_failure_is_an_explicit_error_not_an_implicit_demo() {
        // R3-S02B: app::new() must not substitute demo data when the native
        // probe fails. The failure becomes a persistent status using the same
        // shared message as the GUI preflight and `--export`.
        let error = tm_core::ProbeError::Io("初期化失敗".to_string());
        let expected = tm_core::demo::probe_failure_message(&error);
        let init = BackendInit::resolve(false, || Err::<(), _>(error));
        assert_eq!(init, BackendInit::Failed(expected.clone()));
        assert!(
            !init.is_demo(),
            "a failed probe must show neither demo data nor a DEMO badge"
        );
        assert_eq!(init.startup_status(), Some(expected.as_str()));
        assert!(expected.contains("初期化失敗"), "{expected}");
    }

    #[test]
    fn probe_failure_status_uses_the_shared_preflight_wording() {
        // The status text must be byte-for-byte the message `main.rs` prints
        // on the preflight path, for every classified probe error.
        for error in [
            tm_core::ProbeError::Io("I/O 失敗".to_string()),
            tm_core::ProbeError::Permission("権限不足".to_string()),
            tm_core::ProbeError::Unsupported("未対応".to_string()),
        ] {
            let expected = tm_core::demo::probe_failure_message(&error);
            let init = BackendInit::resolve(false, || Err::<(), _>(error));
            assert_eq!(init.startup_status(), Some(expected.as_str()));
            assert!(!init.is_demo());
        }
    }

    #[test]
    fn power_and_cgroup_display_text_is_read_only_and_bounded() {
        assert_eq!(power_summary_text(None), "電源 —");
        let demo = tm_core::demo::demo_snapshot(0);
        let text = power_summary_text(Some(&demo));
        assert!(text.contains("AC 電源"), "{text}");
        assert!(text.contains("通常"), "{text}");
        assert!(text.contains("cgroup 2 グループ"), "{text}");
        assert!(!text.contains('\n'), "{text}");
        assert_eq!(
            cgroup_group_text("demo.slice/system.service", 3),
            "demo.slice/system.service — 3 件"
        );
    }

    #[test]
    fn native_timer_floor_follows_the_snapshot_power_plan() {
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        // No snapshot yet: startup cadence is unchanged.
        assert_eq!(dashboard.effective_interval(), DEFAULT_REFRESH_INTERVAL);
        dashboard.ingest(tm_core::demo::demo_snapshot(0));
        assert_eq!(dashboard.effective_interval(), DEFAULT_REFRESH_INTERVAL);

        let mut battery = tm_core::demo::demo_snapshot(1);
        battery.power = tm_core::PowerSnapshot {
            source: tm_core::PowerSource::Battery,
            batteries: vec![tm_core::BatterySnapshot {
                name: "BAT0".into(),
                capacity_percent: Some(80),
                state: tm_core::BatteryState::Discharging,
            }],
        };
        battery.sampling =
            tm_core::recommended_sampling_plan(&battery.power, tm_core::WindowVisibility::Visible);
        dashboard.ingest(battery);
        assert_eq!(
            dashboard.effective_interval(),
            Duration::from_millis(tm_core::BATTERY_INTERVAL_MS)
        );
    }

    #[test]
    fn startup_visibility_default_is_applied_to_the_concrete_probe() {
        let mut probe = tm_platform::NativeProbe::new().expect("native probe");
        // Start from the opposite value so the assertion proves the setter is
        // called rather than merely observing the constructor's default.
        probe.set_window_visibility(WindowVisibility::Hidden);
        init_native_visibility(&mut probe);
        assert_eq!(startup_window_visibility(), WindowVisibility::Visible);
        assert_eq!(probe.window_visibility(), startup_window_visibility());
    }

    #[test]
    fn startup_visibility_command_is_effect_free_and_aligns_the_dashboard() {
        let command = Command::SetWindowVisibility(startup_window_visibility());
        assert!(command.is_effect_free());
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        dashboard.set_window_visibility(WindowVisibility::Hidden);
        assert!(dashboard.apply(command).is_empty());
        assert_eq!(dashboard.window_visibility(), WindowVisibility::Visible);
    }

    /// Guards the original defect: the new APIs existed but the shell never
    /// called them. Defining the helpers is not enough; `new` must use them.
    #[test]
    fn startup_wiring_reaches_the_new_viewmodel_and_probe_apis() {
        let source = include_str!("app.rs");
        let new_fn = source
            .split("pub fn new(cx: &mut Context<Self>, demo: bool, redact: bool) -> Self {")
            .nth(1)
            .expect("TaskManagerApp::new must exist")
            .split("pub fn focus_handle(&self) -> &FocusHandle {")
            .next()
            .expect("new() slice must end");
        assert!(new_fn.contains("init_native_visibility(&mut probe);"));
        assert!(
            new_fn.contains("probe.window_visibility_handle()"),
            "new() must capture the lock-free visibility handle before boxing"
        );
        assert!(new_fn.contains("Command::SetWindowVisibility(startup_window_visibility())"));
    }

    /// I4-R3B: startup wiring is covered by
    /// `startup_wiring_reaches_the_new_viewmodel_and_probe_apis`; this test
    /// covers the runtime helper invoked by the GPUI visibility observer.
    #[test]
    fn visibility_change_updates_probe_then_dashboard() {
        let source = include_str!("app.rs");
        let helper = source
            .split("pub fn apply_window_visibility(")
            .nth(1)
            .expect("apply_window_visibility must exist")
            .split("fn debug_save_settings_once")
            .next()
            .expect("helper slice must end");
        let probe_needle = concat!("handle.", "set_window_visibility(visibility)");
        let command_needle = concat!("Command::Set", "WindowVisibility(visibility)");
        let probe = helper.find(probe_needle).expect("probe setter");
        let command = helper.find(command_needle).expect("dashboard command");
        let notify = helper.find("cx.notify()").expect("repaint");
        assert!(
            probe < command && command < notify,
            "probe -> dashboard -> notify: {helper}"
        );
        // The UI thread must never take the probe mutex for a visibility
        // change: the update is a single atomic store through the handle.
        assert!(
            !helper.contains(".lock()"),
            "apply_window_visibility must stay lock-free: {helper}"
        );

        // The command is effect-free, so the same value reaches the dashboard
        // with no sampling side effect.
        let command = Command::SetWindowVisibility(WindowVisibility::Hidden);
        assert!(command.is_effect_free());
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        dashboard.set_window_visibility(WindowVisibility::Visible);
        assert!(dashboard.apply(command).is_empty());
        assert_eq!(dashboard.window_visibility(), WindowVisibility::Hidden);
    }

    #[test]
    fn summary_cache_reuses_arc_until_generation_advances() {
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        let mut probe = DemoProbe::new();
        dashboard.ingest(probe.sample().expect("demo snapshot 1"));

        let mut cache: Option<SummaryCache> = None;
        let first = cached_summary(&mut cache, &dashboard, false);
        let second = cached_summary(&mut cache, &dashboard, false);
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged generation must reuse the cached Summary allocation"
        );

        // Selection and details toggles must not invalidate the Summary cache.
        dashboard.apply(Command::SelectRelative(1));
        dashboard.apply(Command::ToggleDetails);
        let third = cached_summary(&mut cache, &dashboard, false);
        assert!(Arc::ptr_eq(&first, &third));

        // Changing interval invalidates the cache and reflects the new interval.
        dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
        let fourth = cached_summary(&mut cache, &dashboard, false);
        assert!(!Arc::ptr_eq(&first, &fourth));
        assert_eq!(fourth.interval_ms, 2_000);

        // A new snapshot invalidates the cache again.
        dashboard.ingest(probe.sample().expect("demo snapshot 2"));
        let fifth = cached_summary(&mut cache, &dashboard, false);
        assert!(!Arc::ptr_eq(&fourth, &fifth));
    }

    #[test]
    fn cached_redaction_env_returns_stable_reference_and_masks_hostname() {
        let first = cached_redaction_env();
        let second = cached_redaction_env();
        assert!(std::ptr::eq(first, second));
        assert_eq!(redact_text("workstation-01", "workstation-01"), "host");
    }

    #[test]
    fn responsive_layout_uses_260px_cards_and_adapts_for_narrow_viewports() {
        assert_eq!(OVERVIEW_CARD_HEIGHT, 260.0);

        let wide = responsive_layout(1440.0);
        assert_eq!(wide.overview_columns, 4);
        assert_eq!(wide.filter_box_width, FILTER_BOX_WIDTH);
        assert_eq!(wide.details_width, DETAILS_WIDTH);

        let zero = responsive_layout(0.0);
        assert_eq!(zero.overview_columns, 4);

        let narrow = responsive_layout(800.0);
        assert_eq!(narrow.overview_columns, 2);
        assert_eq!(narrow.filter_box_width, NARROW_FILTER_BOX_WIDTH);
        assert!(narrow.details_width >= MIN_DETAILS_WIDTH);
        assert!(narrow.details_width < DETAILS_WIDTH);
    }

    #[test]
    fn summary_cache_invalidates_when_redact_flips() {
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        let mut snapshot = DemoProbe::new().sample().expect("demo snapshot");
        snapshot.hostname = Some("workstation-01".to_string());
        dashboard.ingest(snapshot);

        let mut cache: Option<SummaryCache> = None;
        let unredacted = cached_summary(&mut cache, &dashboard, false);
        assert_eq!(unredacted.hostname, "workstation-01");

        // Flipping `redact` at the same summary_generation must miss the cache.
        let redacted = cached_summary(&mut cache, &dashboard, true);
        assert!(
            !Arc::ptr_eq(&unredacted, &redacted),
            "toggling redact must invalidate the Summary cache"
        );
        assert_eq!(redacted.hostname, "host");

        // Calling again with `redact = true` reuses the cached allocation.
        let redacted_again = cached_summary(&mut cache, &dashboard, true);
        assert!(Arc::ptr_eq(&redacted, &redacted_again));

        // Flipping back to `redact = false` invalidates again.
        let restored = cached_summary(&mut cache, &dashboard, false);
        assert!(!Arc::ptr_eq(&redacted, &restored));
        assert_eq!(restored.hostname, "workstation-01");
    }

    #[test]
    fn redaction_env_falls_back_from_user_to_logname_and_empty() {
        let primary = resolve_redaction_env(|key| match key {
            "HOME" => Some("/home/alice".to_string()),
            "USER" => Some("alice".to_string()),
            "LOGNAME" => Some("fallback".to_string()),
            _ => None,
        });
        assert_eq!(primary, ("/home/alice".to_string(), "alice".to_string()));

        let logname_missing_user = resolve_redaction_env(|key| match key {
            "HOME" => Some("/home/bob".to_string()),
            "LOGNAME" => Some("bob".to_string()),
            _ => None,
        });
        assert_eq!(
            logname_missing_user,
            ("/home/bob".to_string(), "bob".to_string())
        );

        let logname_empty_user = resolve_redaction_env(|key| match key {
            "HOME" => Some("/home/bob".to_string()),
            "USER" => Some(String::new()),
            "LOGNAME" => Some("bob".to_string()),
            _ => None,
        });
        assert_eq!(
            logname_empty_user,
            ("/home/bob".to_string(), "bob".to_string())
        );

        let empty = resolve_redaction_env(|_| None);
        assert_eq!(empty, (String::new(), String::new()));
    }

    #[test]
    fn responsive_layout_boundary_at_960px() {
        assert_eq!(NARROW_LAYOUT_WIDTH, 960.0);

        let just_below = responsive_layout(959.0);
        assert_eq!(just_below.overview_columns, 2);
        assert_eq!(just_below.filter_box_width, NARROW_FILTER_BOX_WIDTH);
        assert_eq!(
            just_below.details_width,
            (959.0_f32 * 0.34).clamp(MIN_DETAILS_WIDTH, DETAILS_WIDTH)
        );

        let at_boundary = responsive_layout(960.0);
        assert_eq!(at_boundary.overview_columns, 4);
        assert_eq!(at_boundary.filter_box_width, FILTER_BOX_WIDTH);
        assert_eq!(at_boundary.details_width, DETAILS_WIDTH);

        let negative = responsive_layout(-1.0);
        assert_eq!(negative.overview_columns, 4);
        assert_eq!(negative.filter_box_width, FILTER_BOX_WIDTH);
        assert_eq!(negative.details_width, DETAILS_WIDTH);

        let very_narrow = responsive_layout(400.0);
        assert_eq!(very_narrow.overview_columns, 2);
        assert_eq!(very_narrow.details_width, MIN_DETAILS_WIDTH);
    }

    #[test]
    fn focus_region_cycles_forward_and_backward() {
        assert_eq!(FocusRegion::Filter.step(false, true), FocusRegion::Table);
        assert_eq!(FocusRegion::Table.step(false, true), FocusRegion::Details);
        assert_eq!(FocusRegion::Details.step(false, true), FocusRegion::Filter);

        assert_eq!(FocusRegion::Filter.step(true, true), FocusRegion::Details);
        assert_eq!(FocusRegion::Details.step(true, true), FocusRegion::Table);
        assert_eq!(FocusRegion::Table.step(true, true), FocusRegion::Filter);

        // Details hidden: cycle strictly between Filter and Table.
        assert_eq!(FocusRegion::Filter.step(false, false), FocusRegion::Table);
        assert_eq!(FocusRegion::Table.step(false, false), FocusRegion::Filter);
        assert_eq!(FocusRegion::Details.step(false, false), FocusRegion::Filter);
        assert_eq!(FocusRegion::Table.step(true, false), FocusRegion::Filter);
    }

    #[test]
    fn tab_and_shift_tab_resolve_unless_composing_or_modified() {
        let plain = Modifiers::default();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };

        assert_eq!(
            key_action("tab", plain, false, false),
            Some(KeyAction::FocusNextRegion)
        );
        assert_eq!(
            key_action("tab", shift, false, false),
            Some(KeyAction::FocusPrevRegion)
        );
        assert_eq!(
            key_action("tab", plain, true, false),
            Some(KeyAction::FocusNextRegion)
        );
        assert_eq!(
            key_action("tab", shift, true, false),
            Some(KeyAction::FocusPrevRegion)
        );
        assert_eq!(key_action("tab", plain, true, true), None);
        assert_eq!(key_action("tab", ctrl, false, false), None);
    }

    #[::core::prelude::v1::test]
    fn active_modal_prioritizes_confirm_kill_over_settings_and_help() {
        assert_eq!(resolve_active_modal(false, false, false), None);
        assert_eq!(
            resolve_active_modal(false, false, true),
            Some(ActiveModal::Help)
        );
        assert_eq!(
            resolve_active_modal(false, true, false),
            Some(ActiveModal::Settings)
        );
        assert_eq!(
            resolve_active_modal(false, true, true),
            Some(ActiveModal::Settings)
        );
        assert_eq!(
            resolve_active_modal(true, false, false),
            Some(ActiveModal::ConfirmKill)
        );
        // Even if multiple flags were somehow set, ConfirmKill strictly wins
        // so visual stacking and key routing never disagree.
        assert_eq!(
            resolve_active_modal(true, true, true),
            Some(ActiveModal::ConfirmKill)
        );
    }

    #[::core::prelude::v1::test]
    fn ctrl_or_cmd_comma_opens_settings_only_outside_text_editing() {
        assert_eq!(
            key_action(",", ctrl(), false, false),
            Some(KeyAction::ShowSettings)
        );
        assert_eq!(
            key_action(",", cmd(), false, false),
            Some(KeyAction::ShowSettings)
        );
        assert_eq!(key_action(",", plain(), false, false), None);
        assert_eq!(key_action(",", ctrl(), true, false), None);
        assert_eq!(key_action(",", ctrl(), false, true), None);
    }

    #[::core::prelude::v1::test]
    fn settings_snapshot_captures_restores_and_resets_defaults() {
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        let _ = dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
        let _ = dashboard.apply(Command::SetDetailsVisible(false));
        let _ = dashboard.apply(Command::SetTreeView(true));

        let snapshot = SettingsSnapshot::capture(
            &dashboard,
            tm_viewmodel::Theme::Nord,
            false,
            false,
            ChartStyle::Pie,
        );
        assert_eq!(snapshot.theme, tm_viewmodel::Theme::Nord);
        assert!(!snapshot.show_app_icons);
        assert!(!snapshot.group_by_type);
        assert_eq!(snapshot.chart_style, ChartStyle::Pie);
        assert_eq!(snapshot.interval, Duration::from_millis(2_000));
        assert!(!snapshot.details_visible);
        assert!(snapshot.tree_view);

        // Preview factory defaults on the dashboard.
        let defaults = SettingsSnapshot::defaults();
        let default_theme = defaults.apply_to_dashboard(&mut dashboard);
        assert_eq!(default_theme, tm_viewmodel::Theme::Dark);
        assert_eq!(dashboard.interval(), Duration::from_millis(1_000));
        assert!(dashboard.details_visible());
        assert!(!dashboard.tree_view());
        assert!(defaults.show_app_icons);
        assert!(defaults.group_by_type);
        assert_eq!(defaults.chart_style, ChartStyle::Bar);

        let mut totals = GroupTotals::default();
        totals.add_process(12.5, 1024, Some(4));
        totals.add_process(f32::NAN, 2048, None);
        assert_eq!(totals.count, 2);
        assert!((totals.cpu_percent - 12.5).abs() < 1e-4);
        assert_eq!(totals.memory_bytes, 3072);
        assert_eq!(totals.threads, 4);

        // Cancel restores the exact pre-modal snapshot.
        let restored_theme = snapshot.apply_to_dashboard(&mut dashboard);
        assert_eq!(restored_theme, tm_viewmodel::Theme::Nord);
        assert_eq!(dashboard.interval(), Duration::from_millis(2_000));
        assert!(!dashboard.details_visible());
        assert!(dashboard.tree_view());
    }

    #[::core::prelude::v1::test]
    fn finish_settings_commit_preserves_snapshot_on_save_error() {
        let original = SettingsSnapshot::defaults();
        let mut snapshot = Some(original);
        let mut error = None;

        // Failed save keeps modal open (snapshot intact) and sets redacted notice.
        let closed = finish_settings_commit(
            &mut snapshot,
            &mut error,
            Err(crate::settings::NOTICE_SAVE_FAILED),
        );
        assert!(!closed);
        assert_eq!(snapshot, Some(original));
        assert_eq!(error, Some(crate::settings::NOTICE_SAVE_FAILED));

        // Subsequent successful save closes modal and clears error.
        let closed = finish_settings_commit(&mut snapshot, &mut error, Ok(()));
        assert!(closed);
        assert_eq!(snapshot, None);
        assert_eq!(error, None);
    }

    #[::core::prelude::v1::test]
    fn settings_modal_action_handles_cancel_and_commit_safely() {
        assert_eq!(
            settings_modal_action("escape", plain()),
            Some(SettingsModalAction::Cancel)
        );
        assert_eq!(
            settings_modal_action(",", ctrl()),
            Some(SettingsModalAction::Cancel)
        );
        assert_eq!(
            settings_modal_action(",", cmd()),
            Some(SettingsModalAction::Cancel)
        );
        assert_eq!(
            settings_modal_action("enter", ctrl()),
            Some(SettingsModalAction::Commit)
        );
        assert_eq!(
            settings_modal_action("enter", cmd()),
            Some(SettingsModalAction::Commit)
        );
        // Plain Enter and unrelated keys never silently commit.
        assert_eq!(settings_modal_action("enter", plain()), None);
        assert_eq!(settings_modal_action("tab", plain()), None);
    }

    #[::core::prelude::v1::test]
    fn render_and_key_dispatch_share_single_active_modal() {
        let source = include_str!("app.rs");
        let on_key_down = source
            .split("fn on_key_down(")
            .nth(1)
            .expect("on_key_down must exist")
            .split("/// Returns a display string")
            .next()
            .expect("on_key_down slice must terminate");
        assert!(
            on_key_down.contains("match self.active_modal()"),
            "on_key_down must dispatch modals through self.active_modal()"
        );
        let render = source
            .split("impl Render for TaskManagerApp {")
            .nth(1)
            .expect("Render impl must exist")
            .split("/// Whether a signal button must be interactive")
            .next()
            .expect("Render slice must terminate");
        assert!(
            render.contains("match self.active_modal()"),
            "render must select at most one modal through self.active_modal()"
        );
        assert!(
            !render.contains(".children(dialog)") && !render.contains(".children(help)"),
            "render must not stack parallel dialog and help overlays"
        );
    }

    #[::core::prelude::v1::test]
    fn filter_text_input_is_blocked_while_any_modal_is_active() {
        assert!(!accepts_filter_text_input(false, None));
        assert!(accepts_filter_text_input(true, None));
        assert!(!accepts_filter_text_input(
            true,
            Some(ActiveModal::Settings)
        ));
        assert!(!accepts_filter_text_input(
            false,
            Some(ActiveModal::Settings)
        ));
        assert!(!accepts_filter_text_input(true, Some(ActiveModal::Help)));
        assert!(!accepts_filter_text_input(
            true,
            Some(ActiveModal::ConfirmKill)
        ));
        assert!(!accepts_filter_text_input(false, Some(ActiveModal::Help)));
        assert!(!accepts_filter_text_input(
            false,
            Some(ActiveModal::ConfirmKill)
        ));
    }

    #[::core::prelude::v1::test]
    fn accesskit_roles_and_ime_modal_guard_are_wired() {
        let app_prod = include_str!("app.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("app.rs must have production code before #[cfg(test)]");
        let ui_prod = include_str!("ui.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("ui.rs must have production code");

        for role in [
            "Role::Main",
            "Role::Banner",
            "Role::Toolbar",
            "Role::SearchInput",
            "Role::Region",
            "Role::Status",
            "Role::AlertDialog",
            "Role::Dialog",
        ] {
            assert!(
                app_prod.contains(role),
                "app.rs production code must wire AccessKit {role}"
            );
        }
        assert!(
            ui_prod.contains("Role::Button"),
            "ui.rs action_button must wire AccessKit Role::Button"
        );

        let on_key_down = app_prod
            .split("fn on_key_down(")
            .nth(1)
            .expect("on_key_down must exist")
            .split("let Some(action) = key_action(")
            .next()
            .expect("modal dispatch slice must precede key_action");
        assert!(
            on_key_down.matches("cx.stop_propagation()").count() >= 2,
            "both modal branches in on_key_down must call cx.stop_propagation() to block platform key_char leak"
        );

        let toolbar = app_prod
            .split("fn toolbar(")
            .nth(1)
            .expect("toolbar must exist")
            .split("fn main_area(")
            .next()
            .expect("toolbar slice must terminate");
        assert!(
            toolbar.contains("accepts_filter_text_input(")
                && toolbar.contains("window.handle_input("),
            "toolbar must gate window.handle_input registration on accepts_filter_text_input"
        );

        let input_handler = app_prod
            .split("impl EntityInputHandler for TaskManagerApp {")
            .nth(1)
            .expect("EntityInputHandler impl must exist")
            .split("impl Render for TaskManagerApp {")
            .next()
            .expect("EntityInputHandler slice must terminate");
        assert!(
            input_handler
                .matches("accepts_filter_text_input(self.filter_editing, self.active_modal())")
                .count()
                >= 3,
            "EntityInputHandler must guard accepts_text_input, replace_text_in_range, and replace_and_mark_text_in_range"
        );
    }

    #[test]
    fn status_uses_pill_only_for_active_or_abnormal_states() {
        use crate::app::status_uses_pill;
        use tm_core::ProcessStatus;

        assert!(status_uses_pill(ProcessStatus::Running));
        assert!(status_uses_pill(ProcessStatus::Stopped));
        assert!(status_uses_pill(ProcessStatus::Zombie));
        assert!(status_uses_pill(ProcessStatus::Tracing));
        assert!(!status_uses_pill(ProcessStatus::Sleeping));
        assert!(!status_uses_pill(ProcessStatus::Idle));
        assert!(!status_uses_pill(ProcessStatus::Unknown));
    }

    #[test]
    fn clamp_menu_position_keeps_menu_inside_viewport() {
        let viewport = size(px(800.0), px(600.0));
        let clamped = clamp_menu_position(point(px(760.0), px(580.0)), viewport, 216.0, 180.0);
        assert_eq!(f32::from(clamped.x), 800.0 - 216.0 - CONTEXT_MENU_MARGIN);
        assert_eq!(f32::from(clamped.y), 600.0 - 180.0 - CONTEXT_MENU_MARGIN);

        let top_left = clamp_menu_position(point(px(-20.0), px(0.0)), viewport, 216.0, 180.0);
        assert_eq!(f32::from(top_left.x), CONTEXT_MENU_MARGIN);
        assert_eq!(f32::from(top_left.y), CONTEXT_MENU_MARGIN);
    }

    #[test]
    fn ctrl_and_cmd_t_and_w_map_to_tab_actions() {
        assert_eq!(
            key_action("t", ctrl(), false, false),
            Some(KeyAction::NewTab)
        );
        assert_eq!(
            key_action("t", cmd(), false, false),
            Some(KeyAction::NewTab)
        );
        assert_eq!(
            key_action("w", ctrl(), false, false),
            Some(KeyAction::CloseTab)
        );
        assert_eq!(
            key_action("w", cmd(), false, false),
            Some(KeyAction::CloseTab)
        );
        assert_eq!(key_action("t", ctrl(), true, false), None);
        assert_eq!(key_action("w", ctrl(), true, false), None);
    }

    #[test]
    fn numeric_columns_are_right_aligned() {
        use crate::app::is_numeric_column;
        use tm_core::SortKey;

        assert!(is_numeric_column(SortKey::Cpu));
        assert!(is_numeric_column(SortKey::Memory));
        assert!(is_numeric_column(SortKey::Pid));
        assert!(is_numeric_column(SortKey::Threads));
        assert!(!is_numeric_column(SortKey::Name));
        assert!(!is_numeric_column(SortKey::User));
        assert!(!is_numeric_column(SortKey::Status));
        assert!(!is_numeric_column(SortKey::VirtualMemory));
    }

    #[test]
    fn total_disk_io_rates_deduplicates_shared_block_devices() {
        use crate::app::total_disk_io_rates;
        use tm_core::DiskUsageSnapshot;

        let mk = |mount: &str, r: u64, w: u64, dev: Option<&str>| DiskUsageSnapshot {
            mount_point: mount.to_string(),
            total_bytes: 1_000,
            available_bytes: 500,
            used_bytes: 500,
            read_bytes_per_sec: r,
            written_bytes_per_sec: w,
            device_name: dev.map(ToOwned::to_owned),
        };

        let disks = vec![
            mk("/", 100, 20, Some("nvme0n1p2")),
            mk("/home", 100, 20, Some("nvme0n1p2")),
            mk("/data", 40, 10, Some("nvme0n1p3")),
            mk("/tmp", 5, 1, None),
            mk("/var/tmp", 3, 2, None),
        ];
        assert_eq!(total_disk_io_rates(&disks), (148, 33));
    }
}
