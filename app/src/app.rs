//! Native GPUI shell: window, overview cards, process table and details panel.
//!
//! The shell is intentionally thin. All presentation decisions that can be
//! tested live in `tm-viewmodel`; this file only renders [`Dashboard`] state and
//! forwards user intentions as [`Command`] values. The `SystemProbe` is kept
//! behind an `Arc<Mutex<...>>` and is only touched from the GPUI background
//! executor, so the UI thread never blocks on `/proc` reads.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::accesskit::{Live, Node, SortDirection as AccessKitSortDirection};
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use tm_core::demo::DemoProbe;
use tm_core::format;
use tm_core::{
    PlatformInfo, ProcessKey, ProcessSnapshot, ProcessStatus, Signal, SortDirection, SortKey,
    SortSpec, SystemProbe, Timestamp,
};
use tm_viewmodel::{
    AppGroupRow, AppRowKind, Command, Dashboard, EditOutcome, Effect, FilterInput,
    DEFAULT_REFRESH_INTERVAL, OTHERS_APP_GROUP_KEY,
};

use crate::settings::Settings;
use crate::theme::*;
use crate::ui::{accessible_metric_bar, action_button, card, kv, pill, section_title, sparkline};

const COL_CPU: f32 = 76.0;
const COL_MEMORY: f32 = 96.0;
const COL_SWAP: f32 = 96.0;
const COL_VIRTUAL_MEMORY: f32 = 112.0;
/// 読み込み／書き込みのレート列幅 (C2-NATIVEIO)。
const COL_READ: f32 = 88.0;
const COL_WRITE: f32 = 88.0;
const COL_PID: f32 = 64.0;
const COL_USER: f32 = 104.0;
const COL_STATUS: f32 = 78.0;
const COL_THREADS: f32 = 64.0;
const DETAILS_WIDTH: f32 = 320.0;
/// Upper bound for a local `.desktop` `Name=` value shown in the native table.
///
/// The value comes from a user-writable file, so a long string must never be
/// able to stretch a virtualised row or flood an accessibility name.
const MAX_APP_DISPLAY_NAME_CHARS: usize = 48;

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

/// Visible table columns in render order: label, sort key and fixed width.
///
/// The four aggregate-only columns (PID / ユーザー / 状態 / スレッド) show
/// nothing but "—" on a grouped row, so they are hidden by default. The
/// settings overlay can re-enable them for the flat process table. スワップ and
/// 仮想メモリ are real group aggregates (saturating sums of member swap/VM
/// bytes), so they are shown by default alongside 名前 / CPU / メモリ — in that
/// order, with スワップ between RSS and virtual memory (C2-NATIVESWAP). 読み込み
/// and 書き込み follow 仮想メモリ: they render sampled B/s rates and are
/// deliberately display-only (`None` sort key), because a sampled rate is not a
/// stable sort key (C2-NATIVEIO). The header, each row and the table's
/// `aria_column_count` all read this one layout, so they cannot drift apart.
fn table_columns(verbose: bool) -> Vec<(&'static str, Option<SortKey>, Option<f32>)> {
    let mut columns = vec![
        ("名前", Some(SortKey::Name), None),
        ("CPU", Some(SortKey::Cpu), Some(COL_CPU)),
        ("メモリ", Some(SortKey::Memory), Some(COL_MEMORY)),
        ("スワップ", Some(SortKey::Swap), Some(COL_SWAP)),
        (
            "仮想メモリ",
            Some(SortKey::VirtualMemory),
            Some(COL_VIRTUAL_MEMORY),
        ),
        ("読み込み", None, Some(COL_READ)),
        ("書き込み", None, Some(COL_WRITE)),
    ];
    if verbose {
        columns.extend([
            ("PID", Some(SortKey::Pid), Some(COL_PID)),
            ("ユーザー", Some(SortKey::User), Some(COL_USER)),
            ("状態", Some(SortKey::Status), Some(COL_STATUS)),
            ("スレッド", Some(SortKey::Threads), Some(COL_THREADS)),
        ]);
    }
    columns
}

/// Returns a safe, shared lookup key for icon *and* display-name resolution.
///
/// Group rows carry the already-redacted app key; individual process rows use
/// `tm_core::model::app_group_key`. The synthetic Others row has a reserved
/// NUL-prefixed key, which is rejected here so it can never reach a `.desktop`
/// search (and never borrows an unrelated application's icon/name).
fn app_lookup_key(raw: &str) -> Option<String> {
    let key = raw.trim();
    if key.is_empty() || key.len() > 128 || key.chars().any(|char| char.is_control()) {
        return None;
    }
    Some(key.to_string())
}

/// Number of rows the native virtual list must render (C2-NATIVESECTIONS).
///
/// Section headings exist only in `app_group_display_rows()`; they are never in
/// `visible`, so the list length cannot come from `visible_count()` while a
/// classification is injected. Flat/tree views keep the original count.
fn display_row_count(dashboard: &Dashboard) -> usize {
    if dashboard.app_group_view() {
        dashboard.app_group_display_rows().len()
    } else {
        dashboard.visible_count()
    }
}

/// Maps a `visible` / `app_group_rows()` position to its display-row position.
///
/// Headings are display-only and are skipped, so a selected process keeps its
/// original `visible` index while the virtual list renders two extra rows
/// above it. Returns the unchanged index outside the grouped view.
fn row_to_display_index(dashboard: &Dashboard, row_index: usize) -> usize {
    if !dashboard.app_group_view() {
        return row_index;
    }
    let mut real = 0;
    for (position, row) in dashboard.app_group_display_rows().iter().enumerate() {
        if row.kind == AppRowKind::SectionHeader {
            continue;
        }
        if real == row_index {
            return position;
        }
        real += 1;
    }
    row_index
}

/// Display-row index to keep on screen when rows are added while the user is
/// scrolled to the bottom (C1-TOTALS, Others reachability).
///
/// The Others bucket is the last top-level aggregate row. Expanding it reveals
/// depth-1 rows after it, so targeting the bucket itself — not the literal last
/// child — keeps it visible and clickable. `None` leaves the existing
/// selection-following `ScrollStrategy::Nearest` path untouched. Pure so the
/// contract can be tested without a GPUI window.
fn bottom_pinned_row_index(rows: &[AppGroupRow], was_at_bottom: bool) -> Option<usize> {
    if !was_at_bottom {
        return None;
    }
    rows.iter()
        .rposition(|row| row.key == OTHERS_APP_GROUP_KEY && row.depth == 0)
        .or_else(|| rows.len().checked_sub(1))
}

/// Whether a display row may receive keyboard focus / activation (C2).
///
/// A section heading is presentation-only: it has no process identity and must
/// never be selectable, even if a stale focus handle exists for its position.
fn is_focusable_display_row(dashboard: &Dashboard, display_index: usize) -> bool {
    !dashboard.app_group_view()
        || dashboard
            .app_group_display_rows()
            .get(display_index)
            .is_none_or(|row| row.kind != AppRowKind::SectionHeader)
}

/// Sanitises the arbitrary `Name=` text of a local `.desktop` entry.
///
/// Control characters are neutralised (so a crafted entry cannot forge extra
/// lines in a screenshot or an AccessKit name), whitespace is collapsed and
/// the result is capped at [`MAX_APP_DISPLAY_NAME_CHARS`]. `None` makes the
/// caller fall back to the existing redacted group label.
fn sanitize_app_display_name(raw: &str) -> Option<String> {
    let collapsed: String = raw
        .chars()
        // Replace rather than drop: "Name=Google\nChrome" must not become
        // "GoogleChrome" in an accessible name.
        .map(|char| if char.is_control() { ' ' } else { char })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name: String = collapsed.chars().take(MAX_APP_DISPLAY_NAME_CHARS).collect();
    (!name.is_empty()).then_some(name)
}

/// Filesystem adapter for `tm_core::icon::AppIconResolver`.
///
/// The resolver in `tm-core` is deliberately I/O-free (it keeps the native
/// shell wasm-portable), so the real `std::fs` observation lives here. Every
/// path originates from a validated group key or an XDG root, never from raw
/// process arguments.
struct NativeIconFs;

impl tm_core::icon::IconFs for NativeIconFs {
    fn list_dir(&self, dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            // Callers use this for both `.desktop` files and icon theme
            // directories, so keep regular files *and* directories. Following
            // `path().is_file()`/`is_dir()` also covers symlinked entries,
            // which `DirEntry::file_type()` would not.
            .filter(|entry| entry.path().is_file() || entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn is_file(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

/// The pre-existing status indicator, reused when no app icon is available.
fn status_dot(color: u32) -> Div {
    div().w(px(6.0)).h(px(6.0)).rounded_full().bg(rgb(color))
}

/// Values rendered by one row of the process table (R1-APPDRAW, R1-OTHERS).
///
/// A group or Others row takes its totals from the view model's `AppGroupRow`.
/// Columns that have no aggregate (command, PID, user, status, threads) carry
/// fixed text, so an aggregate row never shows one representative process's
/// identity as if it described the whole row.
#[derive(Clone, Debug, PartialEq)]
struct ProcessRowView {
    key: ProcessKey,
    /// Set for Group and Others rows; the shell passes it to `ToggleAppGroup`.
    group_key: Option<String>,
    /// Shared icon/display-name lookup key for Group *and* Process rows.
    /// Never set for the synthetic Others row, and never used for activation.
    icon_key: Option<String>,
    name: String,
    command: String,
    cpu_percent: f32,
    memory_bytes: u64,
    /// Group swap total, or the individual process swap reading (C2-NATIVESWAP).
    swap_bytes: u64,
    /// Group VM total, or the individual process VM reading.
    virtual_memory_bytes: u64,
    /// Sampled read rate in bytes per second; display-only, never sorted (C2-NATIVEIO).
    read_rate: u64,
    /// Sampled write rate in bytes per second; display-only, never sorted (C2-NATIVEIO).
    write_rate: u64,
    pid: String,
    user: String,
    status: ProcessStatus,
    status_text: String,
    threads: String,
    selected: bool,
    depth: usize,
    has_children: bool,
    is_group: bool,
    /// True only for the synthetic "その他 N アプリ" summary row. It is a
    /// group row for activation purposes but has no app icon of its own.
    is_others: bool,
    /// True for the display-only 「アプリ」 / 「バックグラウンド プロセス」
    /// headings. They carry no process/group identity and are never clickable
    /// or selectable (C2-NATIVESECTIONS).
    is_section_header: bool,
    /// Multi-process group counts (and the Others expand hint) are emphasised
    /// so one-process rows stay visually distinct (R1-OTHERS).
    command_emphasis: bool,
    process_count: usize,
}

/// Normalises a multi-process group's summed CPU to a 0–100 percentage of the
/// machine's logical cores (C1-CPUNORM).
///
/// The view model intentionally stores the raw sum of member CPU percentages
/// (e.g. 471.1% on a 12-core machine), so the wire/export contract is untouched.
/// Only the two shells divide by `core_count()` before rendering an aggregate
/// row; individual process rows and the overview card stay as-is.
///
/// A `core_count` of 0 (no per-core data) passes the raw total through without
/// division or clamping, so no core data never distorts the figure. Non-finite
/// or negative totals become 0, and divided values above 100 are clamped.
fn normalised_group_cpu(total: f32, core_count: usize) -> f32 {
    if !total.is_finite() || total < 0.0 {
        return 0.0;
    }
    if core_count == 0 {
        return total;
    }
    (total / core_count as f32).min(100.0)
}

/// Resolves a visible row's display values without touching GPUI (R1-APPDRAW).
///
/// `group` is supplied only in the default grouped view, for a row whose
/// view-model kind is [`AppRowKind::Group`], [`AppRowKind::Others`] or the
/// display-only [`AppRowKind::SectionHeader`]. Flat/tree rows deliberately keep
/// their original `ProcessSnapshot` values, so their
/// command/PID/user/status/threads rendering is unchanged.
///
/// Both aggregate kinds are activated with `ToggleAppGroup`, but the Others
/// row is labelled from its app count (not the reserved `"others"` key) and
/// advertises its expand affordance in the command column.
///
/// `core_count` is the machine's logical core count used by
/// [`normalised_group_cpu`] to scale aggregate CPU rows to 0–100. Individual
/// rows ignore it. `io_rates` carries the view-model's (read, write) B/s rates
/// for an individual process row; group rows use the `AppGroupRow` aggregates
/// instead (C1-IODATA, C2-NATIVEIO).
fn process_row_values(
    group: Option<&AppGroupRow>,
    process: &ProcessSnapshot,
    core_count: usize,
    selected: bool,
    depth: usize,
    has_children: bool,
    io_rates: (u64, u64),
) -> ProcessRowView {
    match group {
        // A heading reuses an in-range snapshot index only so the row stays
        // structurally valid. Neither the app key nor the representative
        // process may leak into any cell: the heading shows its fixed label and
        // the section totals, and it is never an activation target
        // (C2-NATIVESECTIONS, C1-TOTALS). The totals are raw view-model sums;
        // only ordinary multi-process Group rows scale CPU by the core count.
        Some(group) if group.kind == AppRowKind::SectionHeader => ProcessRowView {
            key: group.process_key,
            group_key: None,
            icon_key: None,
            name: group.label.clone(),
            command: String::new(),
            // Section totals are raw view-model sums; scale by logical cores
            // exactly like the group rows so the column never reads >100%.
            cpu_percent: normalised_group_cpu(group.cpu_percent, core_count),
            memory_bytes: group.memory_bytes,
            swap_bytes: group.swap_bytes,
            virtual_memory_bytes: group.virtual_memory_bytes,
            read_rate: group.read_rate,
            write_rate: group.write_rate,
            pid: "—".to_string(),
            user: "—".to_string(),
            status: ProcessStatus::Unknown,
            status_text: "—".to_string(),
            threads: "—".to_string(),
            selected: false,
            depth: 0,
            has_children: false,
            is_group: false,
            is_others: false,
            is_section_header: true,
            command_emphasis: false,
            process_count: group.process_count,
        },
        Some(group) if group.kind == AppRowKind::Group => ProcessRowView {
            key: group.process_key,
            group_key: Some(group.key.clone()),
            icon_key: app_lookup_key(&group.key),
            name: group.label.clone(),
            command: format!("{} プロセス", group.process_count),
            cpu_percent: normalised_group_cpu(group.cpu_percent, core_count),
            memory_bytes: group.memory_bytes,
            swap_bytes: group.swap_bytes,
            virtual_memory_bytes: group.virtual_memory_bytes,
            read_rate: group.read_rate,
            write_rate: group.write_rate,
            pid: "—".to_string(),
            user: "—".to_string(),
            status: ProcessStatus::Unknown,
            status_text: "—".to_string(),
            threads: "—".to_string(),
            selected,
            depth,
            has_children,
            is_group: true,
            is_others: false,
            is_section_header: false,
            // A single-process group reads like a normal row; only a real
            // multi-process count is highlighted (R1-OTHERS).
            command_emphasis: group.process_count > 1,
            process_count: group.process_count,
        },
        Some(group) if group.kind == AppRowKind::Others => ProcessRowView {
            key: group.process_key,
            group_key: Some(group.key.clone()),
            // The reserved NUL key is kept for expansion only: it has no app
            // identity, so neither icon nor display-name lookup may use it.
            icon_key: None,
            // The view-model label is the reserved "others" key; the visible
            // and accessible text is derived from the aggregated app count.
            name: format!("その他 {} アプリ", group.process_count),
            command: "クリックで展開".to_string(),
            cpu_percent: normalised_group_cpu(group.cpu_percent, core_count),
            memory_bytes: group.memory_bytes,
            swap_bytes: group.swap_bytes,
            virtual_memory_bytes: group.virtual_memory_bytes,
            read_rate: group.read_rate,
            write_rate: group.write_rate,
            pid: "—".to_string(),
            user: "—".to_string(),
            status: ProcessStatus::Unknown,
            status_text: "—".to_string(),
            threads: "—".to_string(),
            selected,
            depth,
            // Others is always expandable when it is present; force the
            // affordance even if a caller supplies has_children = false.
            has_children: true,
            is_group: true,
            is_others: true,
            is_section_header: false,
            command_emphasis: true,
            process_count: group.process_count,
        },
        _ => ProcessRowView {
            key: process.key,
            group_key: None,
            // Individual rows still get the app icon: the same key derivation
            // as the grouped view, without changing Select/ToggleTreeNode.
            icon_key: app_lookup_key(tm_core::model::app_group_key(process)),
            name: process.name.clone(),
            command: process.command.clone(),
            cpu_percent: process.cpu_percent,
            memory_bytes: process.memory_bytes,
            swap_bytes: process.swap_bytes,
            virtual_memory_bytes: process.virtual_memory_bytes,
            read_rate: io_rates.0,
            write_rate: io_rates.1,
            pid: process.key.pid.to_string(),
            user: process.user.clone().unwrap_or_else(|| "—".to_string()),
            status: process.status,
            status_text: process.status.label().to_string(),
            threads: process
                .threads
                .map(|threads| threads.to_string())
                .unwrap_or_else(|| "—".to_string()),
            selected,
            depth,
            has_children,
            is_group: false,
            is_others: false,
            is_section_header: false,
            command_emphasis: false,
            process_count: 1,
        },
    }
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

/// Pure outcome of re-resolving the backend after a failed native probe (R3-S02B).
///
/// This maps [`BackendInit::resolve`] onto the state update a retry performs:
/// [`ProbeRetry::Recovered`] installs a freshly built native probe, clears the
/// persistent startup failure and lets `request_sample` resume on the next tick;
/// [`ProbeRetry::StillFailed`] leaves the failure status visible and sampling
/// suppressed. No synthetic/demo fallback is ever produced here.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ProbeRetry<P> {
    /// A new native probe is available; install it and resume sampling.
    Recovered(P),
    /// The probe is still unavailable; keep the persistent failure status.
    StillFailed(String),
}

/// Re-runs the startup backend resolution for a retry.
///
/// It deliberately calls [`BackendInit::resolve`] with the same arguments as
/// startup, so the policy and the failure wording stay identical to `main.rs`.
fn resolve_probe_retry<P>(
    demo: bool,
    native: impl FnOnce() -> Result<P, tm_core::ProbeError>,
) -> ProbeRetry<P> {
    match BackendInit::resolve(demo, native) {
        BackendInit::Native(probe) => ProbeRetry::Recovered(probe),
        BackendInit::Failed(message) => ProbeRetry::StillFailed(message),
        // Retry is only reachable after a failed native probe, so `demo` is
        // false here. If that invariant is ever broken, stay conservative:
        // report "still unavailable" instead of installing synthetic data.
        BackendInit::Demo => ProbeRetry::StillFailed(tm_core::demo::probe_failure_message(
            &tm_core::ProbeError::Unsupported("demo requires no probe retry".to_string()),
        )),
    }
}

/// Applies the status half of a probe retry, with the persistent-notice guard.
///
/// A recovery only clears a status that is still the matching startup failure;
/// any unrelated notice (for example a settings warning) is preserved. A still
/// failing probe re-publishes the shared message as a persistent error. Kept
/// free of GPUI state so the guard is directly testable (R3-S02B).
fn apply_retry_status<P>(dashboard: &mut Dashboard, outcome: &ProbeRetry<P>, failure: &str) {
    match outcome {
        ProbeRetry::Recovered(_) => {
            if dashboard
                .status()
                .is_some_and(|status| status.persistent && status.text == failure)
            {
                dashboard.clear_status();
            }
        }
        ProbeRetry::StillFailed(message) => dashboard.set_persistent_status(message.clone()),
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
    process_count: usize,
    visible_count: usize,
    hostname: String,
    kernel: String,
    sampled_at: Option<Timestamp>,
    paused: bool,
    interval_ms: u64,
    disks: Vec<DiskRow>,
    /// R1-GPUDATA: only the first enumerated GPU feeds the overview card.
    /// Telemetry stays optional so an unavailable reading renders as "—",
    /// never as a fabricated zero.
    gpu_name: String,
    gpu_usage: Option<f32>,
    gpu_used: Option<u64>,
    gpu_total: Option<u64>,
    cpu_history: Vec<f32>,
    mem_history: Vec<f32>,
    rx_history: Vec<f32>,
    tx_history: Vec<f32>,
}

struct DiskRow {
    mount: String,
    percent: f32,
}

/// Left-hand navigation section of the native window.
///
/// This is shell-local presentation state: it never enters the view model or
/// the wire/export contracts. Switching a data section reuses the existing
/// `SetAppGrouping` / `SetTreeView` commands; 概要 intentionally shows only the
/// overview cards and hides the table and details panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavSection {
    /// Overview cards only (CPU / メモリ / ネットワーク / システム).
    Overview,
    /// Application-grouped process table (the startup default).
    Applications,
    /// Flat individual-process table.
    Processes,
}

impl NavSection {
    fn label(self) -> &'static str {
        match self {
            Self::Overview => "概要",
            Self::Applications => "アプリケーション",
            Self::Processes => "プロセス",
        }
    }
}

/// Native application state.
pub struct TaskManagerApp {
    dashboard: Dashboard,
    probe: SharedProbe,
    sampling_in_flight: bool,
    filter_editing: bool,
    /// 絞り込み欄の編集状態（IME の未確定文字列を含む）。
    ///
    /// 確定済み文字列だけを `dashboard` に反映する。IME からの UTF-16 編集は
    /// すべて [`EntityInputHandler`] 経由でここを通る。
    filter_input: FilterInput,
    show_help: bool,
    /// 表示設定モーダルの開閉状態。ヘルプ・確認ダイアログと排他にする。
    show_settings: bool,
    /// Selected left-navigation section; drives which panes are rendered.
    nav_section: NavSection,
    /// Stable focus handles for the three left-navigation buttons.
    nav_focus: [FocusHandle; 3],
    /// Re-show PID / ユーザー / 状態 / スレッド from the settings overlay.
    /// GUI flag only: no new persisted schema field or view-model command.
    verbose_columns: bool,
    /// Overview gauges are drawn as bars (false, default) or donuts (true).
    /// Shell-local GUI flag only: no persisted schema, wire or DOM-proof field.
    use_donut_charts: bool,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    /// 列見出し（11 列 = 既定7列 + verbose4列）のフォーカスハンドル。Tab で辿り、
    /// Enter/Space で既存の `on_click`（`Command::SetSortKey`）を発火させる
    /// （WCAG 2.1.1）。フレームをまたいで同じハンドルを使うため `render` 内では生成しない。
    sort_header_focus: [FocusHandle; 11],
    /// 表示行のフォーカスハンドル（visible index 対応）。Enter/Space で行の
    /// `on_click`（Group 行は `ToggleAppGroup`、他は `Select`）を発火させる。
    /// 行は仮想リストで再利用されるため index をキーにハンドルを保持する。
    row_focus: Vec<FocusHandle>,
    /// 確認ダイアログの安全側ボタン（キャンセル）のフォーカス先。
    dialog_cancel_focus: FocusHandle,
    /// 確認ダイアログの実行ボタンのフォーカス先。
    dialog_confirm_focus: FocusHandle,
    /// ヘルプの「閉じる」ボタンのフォーカス先。
    help_close_focus: FocusHandle,
    /// 設定モーダルの「閉じる」ボタンのフォーカス先。
    settings_close_focus: FocusHandle,
    /// グループ行の装飾用ネイティブアプリアイコン。解決結果はキー単位でキャッシュされ、
    /// 毎フレームの描画では `HashMap` 参照だけを行う（a11y ラベルには影響しない）。
    icon_resolver: tm_core::icon::AppIconResolver,
    /// 前フレームのオーバーレイ状態。表示/非表示の遷移でフォーカスを移送・復帰する。
    last_overlay: OverlayKind,
    /// オーバーレイ表示前にフォーカスされていた要素（閉じたら復帰する）。
    focus_before_overlay: Option<FocusHandle>,
    demo_mode: bool,
    redact: bool,
    /// The native probe could not be created: no synthetic data is substituted,
    /// the persistent startup error stays visible and sampling is suppressed so
    /// a transient "probe is not available" message cannot replace it (R3-S02B).
    probe_unavailable: bool,
    /// Bandwidth proxy for the network card, in Mbps. The very first accepted
    /// sample is deliberately 0; later samples derive it from the serialised
    /// snapshot size divided by the probe wall time (C2-NATIVEIO). This is NOT a
    /// measurement of the host's physical link speed.
    probe_proxy_mbps: Option<f64>,
}

/// Surfaces a failed settings save on the status bar.
///
/// Success deliberately leaves the current status untouched: a startup or
/// action notice must not be erased by an unrelated save (C2-SETTINGS). The
/// message is a fixed, redacted constant, so no path or I/O detail leaks into
/// the UI. Factored out of the shell so the policy is directly testable.
///
/// The failure is persistent (not cleared by the next successful sample),
/// matching the web shell's `SettingsNotice::save_failed()` (EB-SAVE).
fn report_save_result(dashboard: &mut Dashboard, result: Result<(), std::io::Error>) {
    if let Err(error) = result {
        eprintln!("gpui-task-manager: 設定を保存できません: {error}");
        dashboard.set_persistent_status(crate::settings::NOTICE_SAVE_FAILED);
    }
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
        let probe: Option<Box<dyn SystemProbe>> = match backend {
            BackendInit::Demo => Some(Box::new(DemoProbe::new())),
            BackendInit::Native(probe) => Some(Box::new(probe)),
            BackendInit::Failed(_) => None,
        };
        let mut dashboard = Dashboard::new(platform, DEFAULT_REFRESH_INTERVAL);
        // Startup has no snapshot yet, so classification starts empty: the
        // grouped list keeps its legacy order until the first sample arrives.
        // `sync_app_keys` then injects the real set on every ingest (C2).
        dashboard.set_app_keys(BTreeSet::new());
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
            // Launch into the application-grouped table regardless of a
            // previously persisted tree_view. The user chose grouped-by-app
            // as the default view (R1-GROUP); tree remains reachable via the
            // toggle without being restored at startup.
            Command::SetAppGrouping(true),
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
        // XDG roots are read once at startup; the resolver keeps them fixed and
        // caches per-group lookups so virtualised rows do not rescan every frame.
        let home = std::env::var("HOME").ok();
        let data_home = std::env::var("XDG_DATA_HOME").ok();
        let data_dirs = std::env::var("XDG_DATA_DIRS").ok();
        let icon_resolver = tm_core::icon::AppIconResolver::new(
            tm_core::icon::icon_search_env(
                home.as_deref(),
                data_home.as_deref(),
                data_dirs.as_deref(),
                &[],
            ),
            crate::app::NativeIconFs,
        );
        Self {
            dashboard,
            icon_resolver,
            probe: Arc::new(Mutex::new(probe)),
            sampling_in_flight: false,
            filter_editing: false,
            filter_input: FilterInput::new(),
            show_help: false,
            show_settings: false,
            // Keep the existing startup view (grouped application table).
            nav_section: NavSection::Applications,
            nav_focus: std::array::from_fn(|_| cx.focus_handle()),
            verbose_columns: false,
            use_donut_charts: false,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            sort_header_focus: std::array::from_fn(|_| cx.focus_handle()),
            row_focus: Vec::new(),
            dialog_cancel_focus: cx.focus_handle(),
            dialog_confirm_focus: cx.focus_handle(),
            help_close_focus: cx.focus_handle(),
            settings_close_focus: cx.focus_handle(),
            last_overlay: OverlayKind::None,
            focus_before_overlay: None,
            demo_mode,
            redact,
            probe_unavailable: had_startup_error,
            probe_proxy_mbps: None,
        }
    }

    /// Focus handle used by the window and by keyboard shortcuts.
    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// Tab / Shift+Tab cycling inside the confirmation dialog.
    ///
    /// This GPUI backend (gpui-pre 0.3) has no built-in modal focus scope and no
    /// default Tab keybinding, so a framework-level trap is not available. With
    /// exactly two buttons, toggling between these two handles keeps focus in
    /// the dialog. If more focusable controls are added to the dialog, the
    /// `DialogButton` order above must be extended as well.
    fn cycle_dialog_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = if window
            .focused(cx)
            .map(|handle| handle == self.dialog_confirm_focus)
            .unwrap_or(false)
        {
            DialogButton::Confirm
        } else {
            DialogButton::Cancel
        };
        let next = match current.next() {
            DialogButton::Cancel => &self.dialog_cancel_focus,
            DialogButton::Confirm => &self.dialog_confirm_focus,
        };
        next.focus(window, cx);
        cx.stop_propagation();
    }

    /// Starts the sampling loop and requests the first sample.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.start_timer(cx);
        self.handle_command(Command::Tick, cx);
        self.spawn_ime_debug_hook(cx);
        self.debug_save_settings_once();
    }

    /// Leaf-only label for the opt-in settings debug hook.
    ///
    /// The absolute config path contains the home directory and account name;
    /// emitting it would bypass `--redact` when a user shares debug stderr.
    fn config_file_label(path: Option<std::path::PathBuf>) -> String {
        path.and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "<unknown>".to_string())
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
            Ok(()) => {
                // Opt-in debug hook: emit only the leaf file name, never the
                // absolute path (which would disclose the home/account name).
                let config_leaf = Self::config_file_label(crate::settings::config_path());
                eprintln!(
                    "TM_DEBUG_SETTINGS: saved interval_ms={} key={:?} direction={:?} details={} file={}",
                    settings.interval_ms,
                    settings.sort.key,
                    settings.sort.direction,
                    settings.details_visible,
                    config_leaf
                );
            }
            Err(error) => eprintln!("TM_DEBUG_SETTINGS: save failed: {error}"),
        }
    }

    /// Classifies every group key of the current snapshot as an app or not and
    /// injects the resulting set into the view model (C2-NATIVESECTIONS).
    ///
    /// The native shell can call the resolver synchronously, so no async bridge
    /// is needed: a `.desktop` display name means "アプリ", everything else
    /// (including the reserved Others key) stays in the background section.
    /// The resolver itself never crosses into `tm-viewmodel`, which stays
    /// I/O-free and wasm-portable. Only validated keys are resolved, so a
    /// crafted group key cannot reach the filesystem adapter.
    fn sync_app_keys(&mut self) {
        let keys: Vec<String> = self
            .dashboard
            .snapshot()
            .map(|snapshot| {
                tm_core::model::group_by_app(&snapshot.processes)
                    .into_iter()
                    .map(|group| group.key)
                    .collect()
            })
            .unwrap_or_default();
        let mut app_keys = BTreeSet::new();
        for key in keys {
            if let Some(key) = app_lookup_key(&key) {
                if self.icon_resolver.resolve_display_name(&key).is_some() {
                    app_keys.insert(key);
                }
            }
        }
        self.dashboard.set_app_keys(app_keys);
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
            // Wall time of the probe call, used only for the clearly-labelled
            // "プローブ取得の代理" bandwidth proxy on the network card
            // (C2-NATIVEIO). It is not a physical link-speed measurement.
            let started = Instant::now();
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
            let elapsed_secs = started.elapsed().as_secs_f64().max(1e-9);
            let proxy_mbps = match &result {
                Ok(snapshot) => match serde_json::to_vec(snapshot) {
                    Ok(bytes) => (bytes.len() as f64) * 8.0 / elapsed_secs / 1_000_000.0,
                    // Serialisation is only a proxy source; a failure must not
                    // manufacture a nonzero figure.
                    Err(_) => 0.0,
                },
                Err(_) => 0.0,
            };
            if this
                .update(cx, |this, cx| {
                    this.sampling_in_flight = false;
                    match result {
                        Ok(snapshot) => {
                            // The first accepted sample has no baseline, so the
                            // proxy deliberately reads 0; later samples show
                            // the serialised-bytes / probe-time figure.
                            this.probe_proxy_mbps = Some(if this.probe_proxy_mbps.is_none() {
                                0.0
                            } else {
                                proxy_mbps
                            });
                            // Capture the scroll anchor *before* ingest: once
                            // rows are added the viewport is no longer at the
                            // end, so the old answer would be lost (C1-TOTALS).
                            let was_at_bottom =
                                this.scroll_handle.is_scrolled_to_end() == Some(true);
                            let before = this.dashboard.selected_key();
                            this.dashboard.ingest(snapshot);
                            // Re-classify on every sample: a newly installed
                            // .desktop entry or a new app key must move its
                            // group into the 「アプリ」 section (C2).
                            this.sync_app_keys();
                            // If ingest had to move the selection (e.g. the
                            // previously selected process disappeared), keep
                            // it on screen. Do not scroll on every sample.
                            if this.dashboard.selected_key() != before {
                                if let Some(position) = this.dashboard.selected_visible_index() {
                                    let position = row_to_display_index(&this.dashboard, position);
                                    this.scroll_handle
                                        .scroll_to_item(position, ScrollStrategy::Nearest);
                                }
                            } else if this.dashboard.app_group_view() {
                                // Selection-following keeps priority; otherwise
                                // a bottom-anchored user stays anchored so the
                                // trailing Others row cannot be pushed away by
                                // a longer sample (C1-TOTALS).
                                let rows = this.dashboard.app_group_display_rows();
                                if let Some(index) = bottom_pinned_row_index(&rows, was_at_bottom) {
                                    this.scroll_handle
                                        .scroll_to_item(index, ScrollStrategy::Bottom);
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

    /// Re-attempts the native probe after a startup failure (R3-S02B).
    ///
    /// The retry reuses the startup resolution path through
    /// [`resolve_probe_retry`]. On success the recovered probe replaces the
    /// empty `SharedProbe`, the matching persistent failure status is cleared
    /// and sampling resumes on the next tick. A still-failing probe keeps the
    /// failure visible and sampling suppressed, so no synthetic data and no
    /// transient "probe is not available" message can leak into the UI.
    fn retry_probe(&mut self, cx: &mut Context<Self>) {
        if !self.probe_unavailable {
            return;
        }
        let Some(failure) = self.dashboard.status().map(|status| status.text.clone()) else {
            // No startup failure to recover from; nothing to retry.
            return;
        };
        let outcome = resolve_probe_retry(self.demo_mode, tm_platform::NativeProbe::new);
        apply_retry_status(&mut self.dashboard, &outcome, &failure);
        if let ProbeRetry::Recovered(probe) = outcome {
            *self
                .probe
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(probe));
            self.probe_unavailable = false;
            // `request_sample` still honours `paused`; the guard is unchanged.
            self.request_sample(cx);
        }
        cx.notify();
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

    fn handle_command(&mut self, command: Command, cx: &mut Context<Self>) {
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
        let effects = self.dashboard.apply(command);
        self.execute_effects(effects, cx);
        if let Some(position) = self.dashboard.selected_visible_index() {
            // `selected_visible_index` is a real (non-heading) row position;
            // the virtual list renders headings too (C2).
            let position = row_to_display_index(&self.dashboard, position);
            self.scroll_handle
                .scroll_to_item(position, ScrollStrategy::Nearest);
        }
        if persist {
            self.save_settings();
        }
        cx.notify();
    }

    /// Persists the current presentation preferences.
    fn save_settings(&mut self) {
        let settings = Settings {
            version: crate::settings::CURRENT_VERSION,
            interval_ms: self.dashboard.interval().as_millis() as u64,
            sort: self.dashboard.sort_spec(),
            details_visible: self.dashboard.details_visible(),
            tree_view: self.dashboard.tree_view(),
            theme: crate::theme::theme(),
        };
        report_save_result(&mut self.dashboard, crate::settings::save(&settings));
    }

    /// Applies a left-navigation choice.
    ///
    /// The two data sections reuse the existing view-model commands, so the
    /// dashboard stays the single source of truth for grouping/tree state and
    /// no new wire or settings field is introduced. 概要 only changes which
    /// panes are rendered; it leaves the underlying table state intact.
    fn select_nav_section(&mut self, section: NavSection, cx: &mut Context<Self>) {
        self.nav_section = section;
        match section {
            NavSection::Overview => {}
            NavSection::Applications => {
                self.handle_command(Command::SetAppGrouping(true), cx);
            }
            NavSection::Processes => {
                self.handle_command(Command::SetTreeView(false), cx);
                self.handle_command(Command::SetAppGrouping(false), cx);
            }
        }
        cx.notify();
    }

    /// Vertical left navigation, placed before the content column in `render`.
    fn left_nav(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let sections = [
            NavSection::Overview,
            NavSection::Applications,
            NavSection::Processes,
        ];
        let mut buttons = Vec::new();
        for (index, section) in sections.into_iter().enumerate() {
            let active = self.nav_section == section;
            let focus = self.nav_focus[index].clone();
            buttons.push(
                div()
                    .id(("nav-section", index))
                    .role(Role::Button)
                    .aria_label(section.label())
                    .aria_selected(active)
                    .track_focus(&focus)
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .bg(rgb(if active {
                        palette().surface
                    } else {
                        palette().base
                    }))
                    .text_color(rgb(if active {
                        palette().blue
                    } else {
                        palette().subtext
                    }))
                    .hover(|style| {
                        style
                            .bg(rgb(palette().surface))
                            .text_color(rgb(palette().text))
                    })
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        focus.focus(window, cx);
                        this.select_nav_section(section, cx);
                    }))
                    .child(section.label()),
            );
        }
        v_flex()
            .id("left-nav")
            .role(Role::Navigation)
            .aria_label("表示セクション")
            .w(px(140.0))
            .min_h_0()
            .gap_1()
            .p_2()
            .bg(rgb(palette().mantle))
            .border_r_1()
            .border_color(rgb(palette().surface))
            .children(buttons)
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
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 絞り込み編集を終了する。確定文字列は Dashboard に残したままにする。
    fn end_filter_editing(&mut self, cx: &mut Context<Self>) {
        self.filter_editing = false;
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

        // Confirmation dialog first: its key contract is deliberately narrow and
        // safety-critical (a bare Enter always cancels). Keep this path ahead of
        // text editing so an Enter pressed with the dialog open never edits the
        // filter instead.
        if self.dashboard.pending_kill().is_some() {
            // Tab / Shift+Tab keep keyboard focus inside the modal by cycling
            // between キャンセル and 実行 (see `cycle_dialog_focus`).
            if key == "tab" {
                self.cycle_dialog_focus(window, cx);
                return;
            }
            if let Some(command) = dialog_command(&key, modifiers) {
                self.handle_command(command, cx);
            }
            return;
        }

        // WCAG 2.1.1: a focused column header owns Enter/Space for sorting.
        // GPUI's focusable Div fires the existing on_click (SetSortKey) on the
        // key-up, so this handler only keeps the key away from Space=pause and
        // from filter editing; propagation is stopped on key-down to suppress
        // platform defaults without cancelling that built-in activation.
        if is_sort_key_activation(&key, modifiers, self.filter_editing)
            && self
                .sort_header_focus
                .iter()
                .any(|handle| handle.is_focused(window))
        {
            cx.stop_propagation();
            return;
        }

        // Settings sits between the confirmation dialog and help in the key
        // priority chain. It uses the same narrow contract as help: Esc closes
        // it, Tab re-focuses the single 「閉じる」 control, and no other key
        // leaks through to the table underneath.
        if self.show_settings {
            let unmodified = !modifiers.control
                && !modifiers.platform
                && !modifiers.alt
                && !modifiers.shift
                && !modifiers.function;
            if key == "tab" {
                self.settings_close_focus.focus(window, cx);
                cx.stop_propagation();
                return;
            }
            if unmodified && key == "escape" {
                self.show_settings = false;
                cx.notify();
            }
            return;
        }

        // Help overlay keeps its original priority over filter editing: a bare
        // Esc/F1 always closes it. Modified keys are ignored here as well, so
        // the overlay cannot be dismissed by an IME/shortcut gesture.
        if self.show_help {
            let unmodified = !modifiers.control
                && !modifiers.platform
                && !modifiers.alt
                && !modifiers.shift
                && !modifiers.function;
            // Tab / Shift+Tab re-focus the single "閉じる" control so keyboard
            // focus cannot leave the help overlay.
            if key == "tab" {
                self.help_close_focus.focus(window, cx);
                cx.stop_propagation();
                return;
            }
            if unmodified && (key == "escape" || key == "f1") {
                self.show_help = false;
                cx.notify();
            }
            return;
        }

        // A focused process row owns Enter/Space for its existing `on_click`
        // (ToggleAppGroup on a group row, Select otherwise), exactly like a
        // focused column header. Consume the key here so the global Space=pause
        // and filter-edit paths never fire underneath row activation.
        if is_row_activation(&key, modifiers, self.filter_editing)
            && self
                .row_focus
                .iter()
                .take(display_row_count(&self.dashboard))
                .enumerate()
                .any(|(index, handle)| {
                    is_focusable_display_row(&self.dashboard, index) && handle.is_focused(window)
                })
        {
            cx.stop_propagation();
            return;
        }

        // Single resolution point for every other keystroke. `key_action`
        // suppresses navigation and shell shortcuts while the filter is being
        // edited (IME candidate selection included), which is the native half
        // of the cross-shell keyboard contract.
        let Some(action) = key_action(&key, modifiers, self.filter_editing) else {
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
                // Arrow navigation keeps the selected row and the keyboard
                // focus in sync when a row was focused, so a following Enter or
                // Space activates the row the user just moved to.
                let row_focused = self
                    .row_focus
                    .iter()
                    .take(display_row_count(&self.dashboard))
                    .enumerate()
                    .any(|(index, handle)| {
                        is_focusable_display_row(&self.dashboard, index)
                            && handle.is_focused(window)
                    });
                self.handle_command(Command::SelectRelative(delta), cx);
                if row_focused {
                    if let Some(index) = self.dashboard.selected_visible_index() {
                        // `select_relative` only picks real rows in the view
                        // model; still skip headings in the UI's own list (C2).
                        let index = row_to_display_index(&self.dashboard, index);
                        if is_focusable_display_row(&self.dashboard, index) {
                            if let Some(handle) = self.row_focus.get(index) {
                                handle.focus(window, cx);
                            }
                        }
                    }
                }
            }
            KeyAction::TogglePaused => {
                let paused = !self.dashboard.paused();
                self.handle_command(Command::SetPaused(paused), cx);
            }
            KeyAction::ToggleDetails => self.handle_command(Command::ToggleDetails, cx),
            KeyAction::Refresh => self.handle_command(Command::Tick, cx),
            KeyAction::ShowHelp => {
                // ヘルプと設定は排他（dialog は常に 1 つ以下）。
                self.show_settings = false;
                self.show_help = true;
                cx.notify();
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
        if self.redact {
            let hostname = self
                .dashboard
                .snapshot()
                .and_then(|snapshot| snapshot.hostname.clone())
                .unwrap_or_default();
            redact_text(value, &hostname)
        } else {
            value.to_string()
        }
    }

    fn summary(&self) -> Summary {
        let snapshot = self.dashboard.snapshot();
        let cpu_history = self
            .dashboard
            .history()
            .cpu_percent
            .iter()
            .copied()
            .collect();
        let mem_history = self
            .dashboard
            .history()
            .memory_percent
            .iter()
            .copied()
            .collect();
        let rx_history = self
            .dashboard
            .history()
            .network_rx_rate
            .iter()
            .map(|&value| value as f32)
            .collect();
        let tx_history = self
            .dashboard
            .history()
            .network_tx_rate
            .iter()
            .map(|&value| value as f32)
            .collect();
        let gpu = snapshot.and_then(|s| s.gpus.first());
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
            rx_rate: self.dashboard.network_rates().0,
            tx_rate: self.dashboard.network_rates().1,
            process_count: snapshot.map(|s| s.process_count()).unwrap_or(0),
            visible_count: self.dashboard.visible_count(),
            hostname: snapshot
                .and_then(|s| s.hostname.clone())
                .map(|host| self.display(&host))
                .unwrap_or_else(|| "—".to_string()),
            kernel: snapshot
                .and_then(|s| s.kernel_version.clone())
                .map(|kernel| self.display(&kernel))
                .unwrap_or_else(|| "—".to_string()),
            sampled_at: snapshot.map(|s| s.sampled_at),
            paused: self.dashboard.paused(),
            interval_ms: self.dashboard.interval().as_millis() as u64,
            disks: snapshot
                .map(|s| {
                    s.disks
                        .iter()
                        .take(2)
                        .map(|disk| DiskRow {
                            mount: self.display(&disk.mount_point),
                            percent: disk.used_percent(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            gpu_name: gpu
                .map(|g| g.name.clone())
                .unwrap_or_else(|| "—".to_string()),
            gpu_usage: gpu.and_then(|g| g.usage_percent),
            gpu_used: gpu.and_then(|g| g.memory_used_bytes),
            gpu_total: gpu.and_then(|g| g.memory_total_bytes),
            cpu_history,
            mem_history,
            rx_history,
            tx_history,
        }
    }

    fn top_bar(&mut self, cx: &mut Context<Self>) -> Div {
        let summary = self.summary();
        let paused = summary.paused;
        let pause_label = if paused { "再開" } else { "一時停止" };
        let pause_color = if paused {
            palette().green
        } else {
            palette().blue
        };
        h_flex()
            .items_center()
            .justify_between()
            .px_4()
            .py_2()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(palette().text))
                            .child("GPUI Task Manager"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().muted))
                            .child(format!("{} · {}", summary.hostname, summary.kernel)),
                    )
                    .when(self.demo_mode, |this| {
                        this.child(pill("デモデータ", palette().base, palette().yellow))
                    }),
            )
            .child(
                h_flex()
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
                        "show-help",
                        "ヘルプ",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.show_settings = false;
                            this.show_help = true;
                            cx.notify();
                        }),
                    ))
                    .child(action_button(
                        "toggle-theme",
                        if crate::theme::theme() == tm_viewmodel::Theme::Dark {
                            "ライト"
                        } else {
                            "ダーク"
                        },
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            let new_theme = match crate::theme::theme() {
                                tm_viewmodel::Theme::Dark => tm_viewmodel::Theme::Light,
                                tm_viewmodel::Theme::Light => tm_viewmodel::Theme::Dark,
                            };
                            crate::theme::set_theme(new_theme);
                            this.save_settings();
                            cx.notify();
                        }),
                    ))
                    .child(action_button(
                        "show-settings",
                        "設定",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            // ヘルプと排他（dialog は常に 1 つ以下）。
                            this.show_help = false;
                            this.show_settings = true;
                            cx.notify();
                        }),
                    )),
            )
    }

    fn overview(&self) -> Div {
        let summary = self.summary();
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
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(usage_color(summary.cpu_total)))
                                .child(format::format_percent(summary.cpu_total)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().muted))
                                .child(format!("{} コア{}", summary.cores.len(), frequency)),
                        ),
                )
                .child(sparkline(&summary.cpu_history, 100.0, palette().blue, 34.0))
                // 棒（既定）ではコア別バー、円選択時は CPU 全体のドーナツ。
                // どちらも a11y 名と ProgressIndicator ロールは不変。
                .when(!self.use_donut_charts, |this| {
                    this.child(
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
                })
                .when(self.use_donut_charts, |this| {
                    this.child(accessible_metric_donut(
                        "cpu-usage-bar",
                        summary.cpu_total,
                        usage_color(summary.cpu_total),
                        a11y_usage_label("CPU 使用率", summary.cpu_total),
                    ))
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child(format!(
                            "負荷 {}",
                            format::format_load_average(summary.load)
                        )),
                ),
        )
        .h(px(200.0))
        .flex_1()
        .min_w_0()
        // The big number is colour-coded; name the gauge in AccessKit so AT-SPI
        // exposes a reader-meaningful group with the same severity in text.
        .id("overview-cpu")
        .role(Role::Group)
        .aria_label(a11y_usage_label("CPU 使用率", summary.cpu_total));

        let memory_card = card(
            "メモリ",
            palette().mauve,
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
                                .text_color(rgb(usage_color(summary.mem_percent)))
                                .child(format::format_percent(summary.mem_percent)),
                        )
                        .child(
                            v_flex()
                                .items_end()
                                .child(div().text_xs().text_color(rgb(palette().muted)).child(
                                    format::format_used_of_total(
                                        summary.mem_used,
                                        summary.mem_total,
                                    ),
                                ))
                                // Synthetic values are fixed at 16 GiB; make
                                // that explicit next to the number so it is
                                // never mistaken for a 64 GB machine's RAM.
                                .when(self.demo_mode, |this| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(palette().yellow))
                                            .child("※ デモ用の固定値"),
                                    )
                                }),
                        ),
                )
                .when(!self.use_donut_charts, |this| {
                    this.child(accessible_metric_bar(
                        "memory-usage-bar",
                        summary.mem_percent,
                        usage_color(summary.mem_percent),
                        a11y_usage_label("メモリ使用率", summary.mem_percent),
                    ))
                })
                .when(self.use_donut_charts, |this| {
                    this.child(accessible_metric_donut(
                        "memory-usage-bar",
                        summary.mem_percent,
                        usage_color(summary.mem_percent),
                        a11y_usage_label("メモリ使用率", summary.mem_percent),
                    ))
                })
                .child(
                    h_flex()
                        .justify_between()
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child("スワップ")
                        .child(format::format_used_of_total(
                            summary.swap_used,
                            summary.swap_total,
                        )),
                )
                .when(!self.use_donut_charts, |this| {
                    this.child(accessible_metric_bar(
                        "swap-usage-bar",
                        summary.swap_percent,
                        palette().peach,
                        a11y_usage_label("スワップ使用率", summary.swap_percent),
                    ))
                })
                .when(self.use_donut_charts, |this| {
                    this.child(accessible_metric_donut(
                        "swap-usage-bar",
                        summary.swap_percent,
                        palette().peach,
                        a11y_usage_label("スワップ使用率", summary.swap_percent),
                    ))
                })
                .child(sparkline(
                    &summary.mem_history,
                    100.0,
                    palette().mauve,
                    22.0,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child(format!(
                            "空き {}",
                            format::format_bytes(
                                summary.mem_total.saturating_sub(summary.mem_used)
                            )
                        )),
                ),
        )
        .h(px(200.0))
        .flex_1()
        .min_w_0()
        .id("overview-memory")
        .role(Role::Group)
        .aria_label(a11y_usage_label("メモリ使用率", summary.mem_percent));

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
                                .text_color(rgb(palette().teal))
                                .child(format::format_rate(summary.rx_rate)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().muted))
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
                                .text_color(rgb(palette().peach))
                                .child(format::format_rate(summary.tx_rate)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().muted))
                                .child("送信"),
                        ),
                )
                .child(sparkline(
                    &summary.tx_history,
                    max_rate,
                    palette().peach,
                    14.0,
                ))
                // C2-NATIVEIO: 実回線速度ではなく、シリアライズ済みスナップ
                // ショットのバイト数を probe 取得時間で割った代理値である。
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child(format!(
                            "プローブ取得の代理 {:.1} Mbps",
                            self.probe_proxy_mbps.unwrap_or(0.0)
                        )),
                ),
        )
        .h(px(200.0))
        .flex_1()
        .min_w_0()
        .id("overview-network")
        .role(Role::Group)
        .aria_label(format!(
            "ネットワーク、受信 {}、送信 {}",
            format::format_rate(summary.rx_rate),
            format::format_rate(summary.tx_rate)
        ));

        let disk_rows: Vec<Div> = summary
            .disks
            .iter()
            .enumerate()
            .map(|(index, disk)| {
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().muted))
                                    .child(disk.mount.clone()),
                            )
                            // C2-NATIVEIO: 使用率を大きく太字で表示。バーと
                            // AccessKit の role/aria は従来どおり維持する。
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(usage_color(disk.percent)))
                                    .child(format!("{:.0}%", disk.percent)),
                            ),
                    )
                    .child(accessible_metric_bar(
                        ("disk-usage-bar", index),
                        disk.percent,
                        usage_color(disk.percent),
                        a11y_usage_label(&format!("ディスク {} 使用率", disk.mount), disk.percent),
                    ))
            })
            .collect();

        let mut system_body = v_flex()
            .gap_2()
            .child(kv("ホスト", summary.hostname.clone()))
            .child(kv("稼働時間", format::format_duration(summary.uptime_secs)))
            .child(kv("プロセス", format::format_count(summary.process_count)))
            .children(disk_rows);
        let components = self
            .dashboard
            .snapshot()
            .map(|s| s.components.as_slice())
            .unwrap_or(&[]);
        if components.is_empty() {
            system_body = system_body.child(kv("温度", "センサーなし".to_string()));
        } else {
            for (index, component) in components.iter().take(3).enumerate() {
                let label = if component.label.is_empty() {
                    "センサー".to_string()
                } else {
                    self.display(&component.label)
                };
                let value = match (
                    component.temperature_c,
                    component.max_c,
                    component.critical_c,
                ) {
                    (Some(t), Some(max), Some(crit)) => {
                        format!("{t:.0}°C (上限 {max:.0}°C / 危険しきい値 {crit:.0}°C)")
                    }
                    (Some(t), Some(max), None) => format!("{t:.0}°C (max {max:.0}°C)"),
                    (Some(t), None, Some(crit)) => format!("{t:.0}°C (危険しきい値 {crit:.0}°C)"),
                    (Some(t), None, None) => format!("{t:.0}°C"),
                    _ => "—".to_string(),
                };
                // The temperature state is otherwise colour-only; expose the
                // value and 正常/注意/危険/不明 wording in the AccessKit name.
                let aria_label = a11y_temperature_label(
                    &label,
                    &value,
                    component.temperature_c,
                    component.max_c,
                    component.critical_c,
                );
                system_body = system_body.child(
                    kv(&label, value)
                        .id(("temperature-gauge", index))
                        .role(Role::Group)
                        .aria_label(aria_label),
                );
            }
        }

        let system_card = card("システム", palette().green, system_body)
            .h(px(200.0))
            .flex_1()
            .min_w_0()
            .id("overview-system")
            .role(Role::Group)
            .aria_label(format!(
                "システム概要、ホスト {}、プロセス {} 件",
                self.display(&summary.hostname),
                summary.process_count
            ));

        // R1-GPUDATA: the first enumerated GPU gets its own card. All driver
        // readings are optional, so a missing value renders as "—" and the
        // progress indicator reports an unknown state instead of a fake zero.
        let gpu_percent = summary.gpu_usage.unwrap_or(0.0);
        let gpu_usage_label = gpu_usage_a11y_label(summary.gpu_usage);
        let gpu_usage_value = gpu_usage_text(summary.gpu_usage);
        let gpu_vram = gpu_vram_text(summary.gpu_used, summary.gpu_total);
        let gpu_card = card(
            "GPU",
            palette().yellow,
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
                                .text_color(rgb(usage_color(gpu_percent)))
                                .child(gpu_usage_value),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().muted))
                                .child(summary.gpu_name.clone()),
                        ),
                )
                // A driver that reports no usage gets no gauge at all: a
                // ProgressIndicator pinned to 0% would invent a measurement
                // that the "—" headline explicitly disclaims.
                .when(summary.gpu_usage.is_some(), |this| {
                    this.child(accessible_metric_bar(
                        "gpu-usage-bar",
                        gpu_percent,
                        usage_color(gpu_percent),
                        gpu_usage_label.clone(),
                    ))
                })
                .child(
                    h_flex()
                        .justify_between()
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child("VRAM")
                        .child(gpu_vram),
                ),
        )
        .h(px(200.0))
        .flex_1()
        .min_w_0()
        .id("overview-gpu")
        .role(Role::Group)
        .aria_label(gpu_usage_label);

        // No fixed OVERVIEW_HEIGHT exists: every card is flex_1 + min_w_0, so
        // the five cards share the row and shrink together on narrow windows.
        h_flex().gap_3().px_4().py_3().items_start().children(vec![
            cpu_card,
            memory_card,
            network_card,
            system_card,
            gpu_card,
        ])
    }

    fn toolbar(&mut self, cx: &mut Context<Self>) -> Div {
        let summary = self.summary();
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
                        .text_color(rgb(palette().blue))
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

        // Mirror the browser shell's text-input semantics in AccessKit. The
        // `aria_value` is the *display* (possibly 伏せ字化済み) text, never the
        // raw filter input, so a screen reader cannot announce an identifier
        // that the redacted UI deliberately hides.
        let filter_aria_value = self.display(self.dashboard.filter_text());
        let filter_a11y_hint = a11y_filter_hint(composing_active, editing);
        let filter_box = div()
            .id("filter-box")
            .role(Role::TextInput)
            .aria_label(a11y_filter_label())
            .aria_placeholder("名前・コマンド・ユーザー・PID")
            .aria_value(filter_aria_value)
            .aria_description(filter_a11y_hint)
            .relative()
            .flex()
            .items_center()
            .gap_2()
            .w(px(300.0))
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
                    .text_color(rgb(palette().muted))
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
                        palette().dim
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
                        .text_color(rgb(palette().blue))
                        .child(if composing_active { "変換中" } else { "▌" }),
                )
                .child(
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
            });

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
                    .text_color(rgb(palette().muted))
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
                        palette().blue
                    } else {
                        palette().muted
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
                    .text_color(rgb(palette().muted))
                    .child(format!(
                        "表示 {} / 全 {} 件",
                        summary.visible_count, summary.process_count
                    )),
            )
    }

    fn table_header(&mut self, cx: &mut Context<Self>) -> Stateful<Div> {
        let sort = self.dashboard.sort_spec();
        // Header, rows and the table's aria_column_count all come from this
        // single layout so hidden columns stay consistent across all three.
        let columns = table_columns(self.verbose_columns);
        let mut headers = Vec::new();
        for (index, (label, sort_key, width)) in columns.iter().enumerate() {
            let active = *sort_key == Some(sort.key);
            let text = sort_header_text(label, active, sort.direction);
            let header_focus = self.sort_header_focus[index].clone();
            // 読み込み／書き込みはサンプル依存のレート列なのでソート不可
            // (C2-NATIVEIO)。見出しは残すが SetSortKey を発火させない。
            let sort_click = sort_key.map(|key| {
                let focus = header_focus.clone();
                cx.listener(move |this, _event, window, cx| {
                    // マウスでもキーボードでもソート後に見出しへフォーカスを
                    // 保ち、続けて Enter/Space を押してもソートできるようにする。
                    focus.focus(window, cx);
                    this.handle_command(Command::SetSortKey(key), cx);
                })
            });
            // AccessKit role/name for the column header. The browser shell
            // exposes the same `ColumnHeader` role; a bare ↑/↓ arrow carries no
            // text, so the direction is spelled out in Japanese in aria_label.
            let mut cell = div()
                .id(("header", index))
                .role(Role::ColumnHeader)
                .aria_label(sort_header_label(label, active, sort.direction))
                // Mouse clicks keep the old path; track_focus adds Tab access
                // and lets GPUI activate the same on_click on Enter/Space.
                .track_focus(&header_focus)
                // Native equivalent of the browser mirror's `aria-sort`.
                .a11y_synthetic_children(move |builder| {
                    match a11y_sort_accesskit(active, sort.direction) {
                        Some(direction) => builder.parent_node().set_sort_direction(direction),
                        None => builder.parent_node().clear_sort_direction(),
                    }
                })
                .flex()
                .items_center()
                .text_xs()
                .text_color(rgb(if active {
                    palette().blue
                } else {
                    palette().muted
                }))
                .hover(|style| style.text_color(rgb(palette().text)));
            if let Some(listener) = sort_click {
                cell = cell
                    .cursor_pointer()
                    .aria_keyshortcuts("Enter, Space")
                    .on_click(listener);
            }
            cell = match width {
                Some(width) => cell.w(px(*width)),
                None => cell.flex_1().min_w(px(200.0)),
            };
            headers.push(cell.child(text));
        }
        h_flex()
            .id("table-header")
            .role(Role::RowGroup)
            .aria_label("プロセス一覧の列見出し")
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

    fn process_list(&mut self, cx: &mut Context<Self>) -> Div {
        // Headings are rendered inside this list but never enter `visible`, so
        // the item count must come from the display rows in grouped view (C2).
        let count = display_row_count(&self.dashboard);
        let list = uniform_list(
            "process-list",
            count,
            cx.processor(
                move |this: &mut Self, range: std::ops::Range<usize>, _window, cx| {
                    range
                        .filter_map(|index| this.process_row(index, cx))
                        .collect::<Vec<_>>()
                },
            ),
        )
        .h_full()
        .track_scroll(&self.scroll_handle);

        let overlay = if self.probe_unavailable {
            // Reuse the shared failure message from the status bar so the error
            // is explicit and the wording stays aligned with `main.rs`, and
            // offer an in-place retry that re-runs the startup probe path.
            let message = self
                .dashboard
                .status()
                .map(|status| self.display(&status.text));
            Some(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .children(
                        message
                            .map(|text| div().text_sm().text_color(rgb(palette().red)).child(text)),
                    )
                    .child(action_button(
                        "retry-probe",
                        "再試行",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.retry_probe(cx);
                        }),
                    )),
            )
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
        let (view, expanded) = {
            let snapshot = self.dashboard.snapshot()?;
            let grouped = self.dashboard.app_group_view();
            // Headings live only in `app_group_display_rows()` and never enter
            // `visible`. Counting real rows before this display position recovers
            // the `app_group_rows()` / `visible` index (C2-NATIVESECTIONS).
            let display_rows = if grouped {
                self.dashboard.app_group_display_rows()
            } else {
                Vec::new()
            };
            let display_row = display_rows.get(index).cloned();
            let is_section_header = display_row
                .as_ref()
                .is_some_and(|row| row.kind == AppRowKind::SectionHeader);
            let real_before = if grouped {
                display_rows
                    .iter()
                    .take(index)
                    .filter(|row| row.kind != AppRowKind::SectionHeader)
                    .count()
            } else {
                index
            };
            let row_index = self
                .dashboard
                .visible_indices()
                .get(real_before)
                .copied()
                .or_else(|| display_row.as_ref().map(|row| row.index))?;
            let depth = self
                .dashboard
                .visible_depths()
                .get(real_before)
                .copied()
                .or_else(|| display_row.as_ref().map(|row| row.depth))
                .unwrap_or(0);
            let has_children = self
                .dashboard
                .visible_has_children()
                .get(real_before)
                .copied()
                .or_else(|| display_row.as_ref().map(|row| row.has_children))
                .unwrap_or(false);
            let process = snapshot.processes.get(row_index)?;
            // Group, Others and display-only SectionHeader rows take their
            // values from the view model; expanded Process rows keep the
            // original `ProcessSnapshot` values (R1-APPDRAW, R1-OTHERS, C2).
            let group = display_row.as_ref().filter(|row| {
                matches!(
                    row.kind,
                    AppRowKind::Group | AppRowKind::Others | AppRowKind::SectionHeader
                )
            });
            let selected = if is_section_header {
                false
            } else if group.is_some() {
                self.dashboard.selected_app_group_row_index() == Some(real_before)
            } else {
                self.dashboard.selected_key() == Some(process.key)
            };
            // A heading is never expandable and never a selection target.
            let expanded = if is_section_header {
                false
            } else {
                group
                    .map(|row| row.expanded)
                    .unwrap_or_else(|| !self.dashboard.is_collapsed(process.key))
            };
            let core_count = snapshot.cpu.core_count();
            // 個別プロセス行のレートはビューモデルが公開する累積カウンタ差分
            // (C1-IODATA) を使う。グループ行は `process_row_values` 内で
            // ビューモデルの合計レートを使う (C2-NATIVEIO)。
            let io_rates = self.dashboard.process_snapshot_io_rates(process);
            (
                process_row_values(
                    group,
                    process,
                    core_count,
                    selected,
                    depth,
                    has_children,
                    io_rates,
                ),
                expanded,
            )
        };

        // Stable per-index focus handle: GPUI synthesises the `on_click` below
        // on Enter/Space while this row is focused (WCAG 2.1.1), the same path
        // already used by the sortable column headers.
        while self.row_focus.len() <= index {
            self.row_focus.push(cx.focus_handle());
        }
        let row_focus = self.row_focus[index].clone();

        let tree_view = self.dashboard.tree_view();
        let group_view = self.dashboard.app_group_view();
        let key = view.key;
        let group_key = view.group_key.clone();
        let icon_key = view.icon_key.clone();
        let has_children = view.has_children;
        let depth = view.depth;
        let selected = view.selected;
        let status = view.status;
        let status_text = view.status_text.clone();
        let threads = view.threads.clone();
        let cpu = view.cpu_percent;
        let memory = view.memory_bytes;
        let swap_bytes = view.swap_bytes;
        let virtual_memory = view.virtual_memory_bytes;
        let read_rate = view.read_rate;
        let write_rate = view.write_rate;
        let pid = view.pid.clone();
        let process_count = view.process_count;
        let is_group = view.is_group;
        let is_others = view.is_others;
        let is_section_header = view.is_section_header;
        let command_emphasis = view.command_emphasis;
        let collapsed = !expanded;
        // Group rows show the app's native icon when a .desktop entry resolves;
        // individual process rows now share that same lookup key, so both row
        // kinds get the icon. An unresolved row keeps the status dot. The
        // Others summary is not an application, so it never gets an app icon.
        // The icon is decorative: `aria_label` below carries the shown name.
        let app_icon = if is_others {
            None
        } else {
            icon_key
                .as_deref()
                .and_then(|key| self.icon_resolver.resolve(key))
        };
        // Human-readable `Name=` from the same .desktop entry. Resolution is
        // cached per key, then sanitised and scrubbed through `display()` so a
        // local file cannot inject control characters or bypass --redact.
        // A group with no match keeps its existing redacted label; process
        // rows deliberately keep their own name.
        let resolved_name = if is_others || !is_group {
            None
        } else {
            icon_key
                .as_deref()
                .and_then(|key| self.icon_resolver.resolve_display_name(key))
                .and_then(|raw| sanitize_app_display_name(&raw))
        };
        let dot_color = status_color(status);
        // All process users collapse to "user" under --redact, matching the
        // agent snapshot (not just the login account) — R41 audit. Group rows
        // already carry the fixed "—" and are left untouched.
        let user = if self.redact && view.user != "—" {
            "user".to_string()
        } else {
            self.display(&view.user)
        };
        let command = self.display(&view.command);
        // Display-only override: the view-model label (and therefore the
        // export/wire contract) is untouched. The same `name` feeds the
        // visible cell and the AccessKit row name below.
        let name = if is_section_header {
            // The heading label is a fixed view-model constant; no .desktop
            // name and no representative process text may replace it (C2).
            self.display(&view.name)
        } else {
            match (is_group, resolved_name.as_deref()) {
                (true, Some(resolved)) => self.display(resolved),
                _ => self.display(&view.name),
            }
        };
        let marker = if (is_group && has_children) || is_others {
            if expanded {
                "▾ "
            } else {
                "▸ "
            }
        } else if tree_view && has_children {
            if collapsed {
                "▸ "
            } else {
                "▾ "
            }
        } else if (tree_view || group_view) && depth > 0 {
            "  "
        } else {
            ""
        };
        let display_name = if depth == 0 {
            format!("{marker}{name}")
        } else {
            format!("{}{}{}", "  ".repeat(depth.saturating_sub(1)), marker, name)
        };
        // A heading's accessible name reads its visible heading text plus the
        // section totals shown in the same row; no process identity, status or
        // selection state is announced (C2, C1-TOTALS).
        let aria_label = if is_section_header {
            a11y_section_header_label(
                &name,
                cpu,
                memory,
                swap_bytes,
                virtual_memory,
                process_count,
            )
        } else if is_group {
            a11y_group_row_label(
                &name,
                cpu,
                memory,
                swap_bytes,
                virtual_memory,
                process_count,
                selected,
                is_others,
            )
        } else {
            a11y_row_label(
                &name,
                status,
                cpu,
                memory,
                swap_bytes,
                virtual_memory,
                key.pid,
                selected,
            )
        };

        let mut row = div()
            .id(("row", index))
            // Mirror the browser shell's row semantics: role/name plus the
            // selected state and 1-based row index, so a screen reader can
            // describe the row without relying on the colour-only status
            // dot. `name` is the already-displayed (possibly redacted) value.
            // Section headings are Role::RowHeader with a fixed accessible name
            // and no selection/activation semantics at all (C2-NATIVESECTIONS).
            .role(if is_section_header {
                Role::RowHeader
            } else {
                Role::Row
            })
            .aria_label(aria_label)
            .when(!is_section_header, |this| {
                this.aria_selected(selected)
                    .aria_row_index(index + 1)
                    // Group rows advertise the same expansion state as tree
                    // nodes; both use `has_children` from the visible arrays.
                    .when(has_children || is_others, |this| {
                        this.aria_expanded(expanded)
                    })
                    .track_focus(&row_focus)
                    .aria_keyshortcuts("Enter, Space")
            })
            .flex()
            .items_center()
            .w_full()
            .h(px(ROW_HEIGHT))
            .px_3()
            .gap_2()
            .when(is_section_header, |this| {
                this.bg(rgb(palette().mantle))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(palette().text))
            })
            .when(!is_section_header, |this| {
                this.cursor_pointer()
                    .when(selected, |this| this.bg(rgb(palette().surface)))
                    .when(!selected, |this| {
                        this.hover(|style| style.bg(rgb(palette().mantle)))
                    })
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        row_focus.focus(window, cx);
                        if let Some(group_key) = group_key.clone() {
                            // A group has no process identity of its own:
                            // activation toggles the expansion set.
                            this.handle_command(Command::ToggleAppGroup(group_key), cx);
                        } else if tree_view && has_children {
                            this.handle_command(Command::Select(Some(key)), cx);
                            this.handle_command(Command::ToggleTreeNode(key), cx);
                        } else {
                            this.handle_command(Command::Select(Some(key)), cx);
                        }
                    }))
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.0))
                    .flex()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    // A heading has no icon and no status dot: neither may
                    // imply a process or an app identity (C2).
                    .when(!is_section_header, |this| {
                        this.child(if let Some(path) = app_icon {
                            // `img(PathBuf)` loads via GPUI's global image cache;
                            // if the PNG still fails to decode, fall back to the
                            // same status dot instead of an empty hole.
                            img(path)
                                .w(px(16.0))
                                .h(px(16.0))
                                .with_fallback(move || status_dot(dot_color).into_any_element())
                                .into_any_element()
                        } else {
                            status_dot(dot_color).into_any_element()
                        })
                    })
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(if selected || is_section_header {
                                palette().text
                            } else {
                                palette().subtext
                            }))
                            .max_w(px(200.0))
                            .truncate()
                            .child(display_name),
                    )
                    .child(
                        div()
                            .text_xs()
                            // A real multi-process count (and the Others
                            // expand hint) uses a bold accent colour so
                            // it stands out; single-process rows keep the
                            // muted default (R1-OTHERS).
                            .text_color(rgb(if command_emphasis {
                                palette().blue
                            } else {
                                palette().dim
                            }))
                            .when(command_emphasis, |this| this.font_weight(FontWeight::BOLD))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(command),
                    ),
            )
            .child(
                div()
                    .w(px(COL_CPU))
                    .text_sm()
                    // `f32::min(NaN, 100.0)` returns 100.0 (red) while the
                    // label shows 0.0%; usage_color already handles NaN.
                    .text_color(rgb(if is_section_header {
                        palette().muted
                    } else {
                        usage_color(cpu)
                    }))
                    // C1-TOTALS: a heading shows its section total in every
                    // metric column, never a dash. The view value is already
                    // the classified section's sum for a heading row.
                    .child(format::format_cpu_percent(cpu)),
            )
            .child(
                div()
                    .w(px(COL_MEMORY))
                    .text_sm()
                    .text_color(rgb(palette().subtext))
                    .child(format::format_bytes(memory)),
            )
            .child(
                div()
                    .w(px(COL_SWAP))
                    .text_sm()
                    .text_color(rgb(palette().subtext))
                    .child(format::format_bytes(swap_bytes)),
            )
            .child(
                div()
                    .w(px(COL_VIRTUAL_MEMORY))
                    .text_sm()
                    .text_color(rgb(palette().subtext))
                    .child(format::format_bytes(virtual_memory)),
            )
            .child(
                div()
                    .w(px(COL_READ))
                    .text_sm()
                    .text_color(rgb(palette().subtext))
                    .child(format::format_rate(read_rate)),
            )
            .child(
                div()
                    .w(px(COL_WRITE))
                    .text_sm()
                    .text_color(rgb(palette().subtext))
                    .child(format::format_rate(write_rate)),
            );
        // Aggregate rows have no PID/user/status/threads, so those columns are
        // dash-only noise by default. The settings overlay restores them for
        // users who want the flat process details.
        if self.verbose_columns {
            row = row
                .child(
                    div()
                        .w(px(COL_PID))
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child(pid),
                )
                .child(
                    div()
                        .w(px(COL_USER))
                        .text_xs()
                        .text_color(rgb(palette().subtext))
                        .truncate()
                        .child(user),
                )
                .child(div().w(px(COL_STATUS)).child(pill(
                    status_text,
                    status_color(status),
                    palette().surface,
                )))
                .child(
                    div()
                        .w(px(COL_THREADS))
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child(threads),
                );
        }
        Some(row.into_any_element())
    }

    fn details_panel(&mut self, cx: &mut Context<Self>) -> Div {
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
                                    .text_color(rgb(palette().muted))
                                    .child(format!("PID {}", process.key.pid)),
                            ),
                    )
                    .child(kv(
                        "ユーザー",
                        // Match the agent's redact_snapshot: every process user
                        // becomes "user", not just the login account (R41).
                        if self.redact && process.user.is_some() {
                            "user".to_string()
                        } else {
                            process.user.clone().unwrap_or_else(|| "—".to_string())
                        },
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
                            .text_color(rgb(palette().muted))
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
                                    .text_color(rgb(palette().yellow))
                                    .child("この OS では一時停止 / 再開は利用できません"),
                            )
                        },
                    )
                    .when(!supports_control, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().yellow))
                                .child("この環境は読み取り専用です（デモ / ブラウザ）"),
                        )
                    })
                    .when(protected, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().yellow))
                                .child("PID 1 と自分自身は保護されています"),
                        )
                    });
            }
            None => {
                content = content.child(
                    div()
                        .text_sm()
                        .text_color(rgb(palette().muted))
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
                    .text_color(rgb(palette().muted))
                    .child("cgroup 情報なし"),
            );
        } else {
            for group in groups {
                content = content.child(div().text_xs().text_color(rgb(palette().text)).child(
                    cgroup_group_text(&self.display(&group.label), group.members.len()),
                ));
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
                    .text_color(rgb(palette().muted))
                    .child("センサーなし"),
            );
        } else {
            for (index, component) in components.iter().enumerate() {
                let mut value = component
                    .temperature_c
                    .map(|t| format!("{t:.0}°C"))
                    .unwrap_or_else(|| "—".to_string());
                if let Some(max) = component.max_c {
                    value.push_str(&format!(" / max {max:.0}°C"));
                }
                if let Some(critical) = component.critical_c {
                    value.push_str(&format!(" / 危険しきい値 {critical:.0}°C"));
                }
                let label = if component.label.is_empty() {
                    "センサー".to_string()
                } else {
                    self.display(&component.label)
                };
                // Mirror the overview temperature gauges: the detail row also
                // carries the textual state so AT-SPI never has to infer it
                // from the colour of the number.
                let aria_label = a11y_temperature_label(
                    &label,
                    &value,
                    component.temperature_c,
                    component.max_c,
                    component.critical_c,
                );
                content = content.child(
                    kv(label, value)
                        .id(("details-temperature", index))
                        .role(Role::Group)
                        .aria_label(aria_label),
                );
            }
        }
        v_flex()
            .w(px(DETAILS_WIDTH))
            .h_full()
            .bg(rgb(palette().mantle))
            .border_1()
            .border_color(rgb(palette().surface))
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

    fn main_area(&mut self, cx: &mut Context<Self>) -> Div {
        let header = self.table_header(cx);
        let list = self.process_list(cx);
        let details = if self.dashboard.details_visible() {
            Some(self.details_panel(cx))
        } else {
            None
        };
        h_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_start()
            .child(
                // The table node must wrap both the header and the rows so the
                // `RowGroup` / `Row` children are exposed in the right order.
                // Native has 8 columns (no separate コマンド column like Web).
                v_flex()
                    .id("process-table")
                    .role(Role::Table)
                    .aria_label("プロセス一覧")
                    .aria_row_count(self.dashboard.visible_count())
                    .aria_column_count(table_columns(self.verbose_columns).len())
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .child(header)
                    .child(list),
            )
            .children(details)
    }

    fn status_bar(&self) -> Stateful<Div> {
        let summary = self.summary();
        let platform = self.dashboard.platform_info().label();
        let status = self.dashboard.status().cloned();
        // AccessKit exposes this text to assistive technology, so announce the
        // same redacted display string as the visible bar (Z1-A11Y). Only the
        // error tone is derived from the original StatusMessage flag.
        let status_text = status.as_ref().map(|status| self.display(&status.text));
        let live_text = a11y_live_text(
            status_text
                .as_deref()
                .zip(status.as_ref().map(|status| status.is_error)),
        );
        let announcement = live_text.clone();
        let left = h_flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(rgb(palette().muted))
            .child(platform)
            .child(div().text_color(rgb(palette().dim)).child("|"))
            .child(if summary.paused {
                "一時停止中".to_string()
            } else {
                format!("更新間隔 {} ms", summary.interval_ms)
            })
            .child(div().text_color(rgb(palette().dim)).child("|"))
            .child(match summary.sampled_at {
                Some(sampled_at) => format!("最終更新 {}", format_clock(sampled_at.as_secs())),
                None => "最終更新 —".to_string(),
            })
            .child(div().text_color(rgb(palette().dim)).child("|"))
            .child(power_summary_text(self.dashboard.snapshot()));
        let right = match status {
            Some(status) => div()
                .text_xs()
                .text_color(rgb(if status.is_error {
                    palette().red
                } else {
                    palette().green
                }))
                .truncate()
                // Status text may carry probe/control errors with local paths
                // or identifiers; redact it like every other display string.
                .child(self.display(&status.text))
                .into_any_element(),
            None if self.filter_editing => div()
                .text_xs()
                .text_color(rgb(palette().blue))
                .child("日本語 IME 入力可（変換中は青+下線）· Enter で終了 · Esc で解除")
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(rgb(palette().dim))
                .child("↑↓ 選択 · Space 表示の一時停止 · Ctrl+F 検索 · Ctrl+K 終了 · F1 ヘルプ")
                .into_any_element(),
        };
        h_flex()
            .id("status-bar")
            .role(Role::Status)
            .aria_label("ステータス")
            .aria_value(live_text)
            // The native window already exposes a real AccessKit tree (unlike
            // the browser canvas), so no DOM mirror is needed. The synthetic
            // child is only a polite live region for status changes. Native has
            // no live-agent snapshot cache, hence no `stale` state to announce;
            // a failed probe is a persistent StatusMessage instead.
            .a11y_synthetic_children(move |builder| {
                let mut node = Node::new(Role::Status);
                node.set_live(Live::Polite);
                node.set_label(announcement);
                builder.push_child(builder.synthetic_node_id("status-live"), node);
            })
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .h(px(26.0))
            .bg(rgb(palette().mantle))
            .border_t_1()
            .border_color(rgb(palette().surface))
            .child(left)
            .child(right)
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
        // Match the table/detail paths: every process user becomes "user"
        // under --redact (not just the login account) — R41 follow-up.
        let user = if self.redact && pending.user.is_some() {
            "user".to_string()
        } else {
            self.display(pending.user.as_deref().unwrap_or("—"))
        };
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
                                .text_color(rgb(palette().muted))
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
                                .text_color(rgb(palette().muted))
                                .child(
                                    format!(
                                        "{} Enter でキャンセル、Ctrl+Enter または「実行」ボタンで確定します。",
                                        pending.confirmation_note
                                    ),
                                ),
                        )
                        .when(terminate_is_forceful, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().yellow))
                                    .child("この OS では「終了」も強制終了 (taskkill /F) として実行されます。"),
                            )
                        })
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    action_button(
                                        "kill-cancel",
                                        "キャンセル",
                                        palette().surface_hi,
                                        true,
                                        cx.listener(|this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(Command::CancelKill, cx);
                                        }),
                                    )
                                    .track_focus(&self.dialog_cancel_focus),
                                )
                                .child(
                                    action_button(
                                        "kill-confirm",
                                        label,
                                        color,
                                        true,
                                        cx.listener(|this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(Command::ConfirmKill, cx);
                                        }),
                                    )
                                    .track_focus(&self.dialog_confirm_focus),
                                ),
                        ),
                ),
        )
    }

    fn help_overlay(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        // ヘルプ・設定・確認ダイアログは同時に 1 つだけ表示する。
        if !self.show_help || self.show_settings || self.dashboard.pending_kill().is_some() {
            return None;
        }
        let shortcuts = help_shortcuts();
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
                // Without a role the modal is just a generic container in the
                // real AccessKit tree, so AT-SPI never sees a dialog. The
                // 「閉じる」 button inside already goes through `action_button`,
                // which now supplies Role::Button and its Japanese name.
                .role(Role::Dialog)
                .aria_label("キーボード操作")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                .occlude()
                .on_click(cx.listener(|_this, _event, _window, _cx| {}))
                .child(
                    v_flex()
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
                                .child(
                                    action_button(
                                        "help-close",
                                        "閉じる",
                                        palette().surface_hi,
                                        true,
                                        cx.listener(|this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.show_help = false;
                                            cx.notify();
                                        }),
                                    )
                                    .track_focus(&self.help_close_focus),
                                ),
                        )
                        .children(rows),
                ),
        )
    }

    /// 表示設定モーダル。テキスト入力を作らず、既存の `Command` とボタンだけ
    /// で更新間隔・ソート・テーマ・詳細パネル・グループ/ツリー表示を変更できる。
    /// 表示設定コマンドは `handle_command` の persist ゲートを通るので変更が
    /// その場で保存され、テーマだけはグローバル状態のため明示的に保存する。
    fn settings_overlay(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        // ヘルプ・確認ダイアログと排他（dialog は常に 1 つ以下）。
        if !self.show_settings || self.show_help || self.dashboard.pending_kill().is_some() {
            return None;
        }
        let interval = self.dashboard.interval();
        let sort = self.dashboard.sort_spec();
        let details_visible = self.dashboard.details_visible();
        let tree_view = self.dashboard.tree_view();
        let grouped = self.dashboard.app_group_view();

        // ラベル + ボタンの 1 行。ラベルは装飾テキストで、操作はすべてボタン。
        fn row(label: &'static str, buttons: Vec<Stateful<Div>>) -> Div {
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(104.0))
                        .text_xs()
                        .text_color(rgb(palette().muted))
                        .child(label),
                )
                .children(buttons)
        }

        let mut interval_buttons = Vec::new();
        for (millis, label) in [
            (500u64, "0.5s"),
            (1_000, "1s"),
            (2_000, "2s"),
            (5_000, "5s"),
        ] {
            let active = interval == Duration::from_millis(millis);
            interval_buttons.push(action_button(
                format!("settings-interval-{millis}"),
                label,
                if active {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(move |this, _event, _window, cx| {
                    this.handle_command(Command::SetInterval(Duration::from_millis(millis)), cx);
                }),
            ));
        }

        let mut sort_buttons = Vec::new();
        for (key, label, id) in [
            (SortKey::Cpu, "CPU", "cpu"),
            (SortKey::Memory, "メモリ", "memory"),
            (SortKey::Swap, "スワップ", "swap"),
            (SortKey::VirtualMemory, "仮想メモリ", "virtual-memory"),
            (SortKey::Name, "名前", "name"),
            (SortKey::Pid, "PID", "pid"),
            (SortKey::User, "ユーザー", "user"),
            (SortKey::Status, "状態", "status"),
            (SortKey::Threads, "スレッド", "threads"),
        ] {
            let active = sort.key == key;
            sort_buttons.push(action_button(
                format!("settings-sort-{id}"),
                label,
                if active {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(move |this, _event, _window, cx| {
                    this.handle_command(Command::SetSortSpec(SortSpec::new(key)), cx);
                }),
            ));
        }
        let direction = sort.direction;
        let direction_button = action_button(
            "settings-sort-direction",
            if direction == SortDirection::Descending {
                "降順 ↓"
            } else {
                "昇順 ↑"
            },
            palette().surface_hi,
            true,
            cx.listener(move |this, _event, _window, cx| {
                this.handle_command(
                    Command::SetSortSpec(SortSpec {
                        key: this.dashboard.sort_spec().key,
                        direction: direction.flipped(),
                    }),
                    cx,
                );
            }),
        );

        let theme_button = action_button(
            "settings-theme",
            if crate::theme::theme() == tm_viewmodel::Theme::Dark {
                "ライト"
            } else {
                "ダーク"
            },
            palette().surface_hi,
            true,
            cx.listener(|this, _event, _window, cx| {
                let new_theme = match crate::theme::theme() {
                    tm_viewmodel::Theme::Dark => tm_viewmodel::Theme::Light,
                    tm_viewmodel::Theme::Light => tm_viewmodel::Theme::Dark,
                };
                crate::theme::set_theme(new_theme);
                this.save_settings();
                cx.notify();
            }),
        );

        // 概要カードのグラフを棒／円で切り替える。状態はシェルローカルのみ。
        let chart_buttons = vec![
            action_button(
                "settings-chart-bar",
                "棒",
                if self.use_donut_charts {
                    palette().surface_hi
                } else {
                    palette().blue
                },
                true,
                cx.listener(|this, _event, _window, cx| {
                    this.use_donut_charts = false;
                    cx.notify();
                }),
            ),
            action_button(
                "settings-chart-donut",
                "円",
                if self.use_donut_charts {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(|this, _event, _window, cx| {
                    this.use_donut_charts = true;
                    cx.notify();
                }),
            ),
        ];

        let columns_button = action_button(
            "settings-columns",
            if self.verbose_columns {
                "主要列のみ"
            } else {
                "全列を表示"
            },
            palette().surface_hi,
            true,
            cx.listener(|this, _event, _window, cx| {
                // GUI flag only: re-show PID / ユーザー / 状態 / スレッド in
                // both the header and the rows without a schema change.
                this.verbose_columns = !this.verbose_columns;
                cx.notify();
            }),
        );

        let details_button = action_button(
            "settings-details",
            if details_visible {
                "非表示にする"
            } else {
                "表示する"
            },
            palette().surface_hi,
            true,
            cx.listener(move |this, _event, _window, cx| {
                this.handle_command(Command::SetDetailsVisible(!details_visible), cx);
            }),
        );

        // グループ / ツリー / フラットは相互排他。`SetTreeView` は persist
        // ゲートに入っているが `SetAppGrouping` は一時表示状態なので対象外。
        let view_buttons = vec![
            action_button(
                "settings-view-group",
                "グループ",
                if grouped {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(|this, _event, _window, cx| {
                    this.handle_command(Command::SetAppGrouping(true), cx);
                }),
            ),
            action_button(
                "settings-view-tree",
                "ツリー",
                if tree_view {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(|this, _event, _window, cx| {
                    this.handle_command(Command::SetTreeView(true), cx);
                }),
            ),
            action_button(
                "settings-view-flat",
                "フラット",
                if !grouped && !tree_view {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(|this, _event, _window, cx| {
                    this.handle_command(Command::SetTreeView(false), cx);
                    this.handle_command(Command::SetAppGrouping(false), cx);
                }),
            ),
        ];

        Some(
            div()
                .id("settings-overlay")
                .role(Role::Dialog)
                .aria_label("設定")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                .occlude()
                .on_click(cx.listener(|_this, _event, _window, _cx| {}))
                .child(
                    v_flex()
                        .w(px(600.0))
                        .max_h(px(600.0))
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
                                .child(div().text_lg().font_weight(FontWeight::BOLD).child("設定"))
                                .child(
                                    action_button(
                                        "settings-close",
                                        "閉じる",
                                        palette().surface_hi,
                                        true,
                                        cx.listener(|this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.show_settings = false;
                                            cx.notify();
                                        }),
                                    )
                                    .track_focus(&self.settings_close_focus),
                                ),
                        )
                        .child(row("更新間隔", interval_buttons))
                        .child(row("並び順", sort_buttons))
                        .child(row("並び方向", vec![direction_button]))
                        .child(row("テーマ", vec![theme_button]))
                        .child(row("グラフ", chart_buttons))
                        .child(row("詳細パネル", vec![details_button]))
                        .child(row("列表示", vec![columns_button]))
                        .child(row("表示形式", view_buttons))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().muted))
                                .child("エージェント接続先は Web 側で設定します。"),
                        ),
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
        self.filter_editing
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

impl Render for TaskManagerApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Overlay focus is driven in one place so it applies regardless of how
        // the overlay opened (keyboard shortcut or button click). On open, the
        // safe default control receives focus; on close, the previously focused
        // element (the root handle used for row navigation) is restored.
        let overlay_now = if self.dashboard.pending_kill().is_some() {
            OverlayKind::Dialog
        } else if self.show_settings {
            // 設定はヘルプより先に評価する（両方が立った場合も設定が勝つ）。
            OverlayKind::Settings
        } else if self.show_help {
            OverlayKind::Help
        } else {
            OverlayKind::None
        };
        if overlay_now != self.last_overlay {
            match overlay_now {
                OverlayKind::None => {
                    if let Some(previous) = self.focus_before_overlay.take() {
                        previous.focus(window, cx);
                    } else {
                        self.focus_handle.focus(window, cx);
                    }
                }
                OverlayKind::Dialog => {
                    self.focus_before_overlay = Some(
                        window
                            .focused(cx)
                            .unwrap_or_else(|| self.focus_handle.clone()),
                    );
                    // 安全側（キャンセル）を初期フォーカスにする。
                    self.dialog_cancel_focus.focus(window, cx);
                }
                OverlayKind::Settings => {
                    self.focus_before_overlay = Some(
                        window
                            .focused(cx)
                            .unwrap_or_else(|| self.focus_handle.clone()),
                    );
                    self.settings_close_focus.focus(window, cx);
                }
                OverlayKind::Help => {
                    self.focus_before_overlay = Some(
                        window
                            .focused(cx)
                            .unwrap_or_else(|| self.focus_handle.clone()),
                    );
                    self.help_close_focus.focus(window, cx);
                }
            }
            self.last_overlay = overlay_now;
        }

        let nav = self.left_nav(cx);
        let top = self.top_bar(cx);
        // 概要 shows the existing cards only: the table, its toolbar and the
        // details panel are hidden. Both data sections keep the cards *and* the
        // table visible (the original layout).
        let overview_only = self.nav_section == NavSection::Overview;
        let overview = self.overview();
        let toolbar = (!overview_only).then(|| self.toolbar(cx));
        let main = (!overview_only).then(|| self.main_area(cx));
        let status = self.status_bar();
        let dialog = self.kill_dialog(cx);
        let settings = self.settings_overlay(cx);
        let help = self.help_overlay(cx);

        let content = v_flex()
            .id("main-content")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(top)
            .child(overview)
            .children(toolbar)
            .children(main)
            .child(status);

        div()
            .id("task-manager-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .relative()
            .size_full()
            .flex()
            .flex_row()
            .bg(rgb(palette().base))
            .text_color(rgb(palette().text))
            .child(nav)
            .child(content)
            .children(dialog)
            .children(settings)
            .children(help)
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
        .child(div().text_sm().text_color(rgb(color)).child(message.into()))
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

// ------------------------------------------------------------ accessibility
//
// gpui-pre 0.3 exposes AccessKit `role` / `aria_*` through
// `StatefulInteractiveElement` on both native and wasm, so the native shell
// can carry the same semantics as the browser shell. What it cannot do on its
// own is mirror the text into a DOM `aria-live` node: the native window has no
// DOM (and no DOM proof), only the real AccessKit tree. The synthetic polite
// child in `status_bar()` is the native equivalent of that announcement.

/// Japanese direction name for a sortable header (↑/↓ is a glyph, not text).
fn a11y_sort_direction(direction: SortDirection) -> &'static str {
    match direction {
        SortDirection::Ascending => "昇順",
        SortDirection::Descending => "降順",
    }
}

/// Accessible name of the filter box, matching the browser shell.
fn a11y_filter_label() -> &'static str {
    "プロセスの絞り込み"
}

/// Accessible description (hint) of the filter box, matching the browser
/// shell: announcement follows the composed / editing / idle state, and never
/// contains the filter text itself.
fn a11y_filter_hint(composing_active: bool, editing: bool) -> &'static str {
    if composing_active {
        "変換中"
    } else if editing {
        "入力可"
    } else {
        "クリックで入力"
    }
}

/// Visible text of a sortable column header.
///
/// The active header carries the direction glyph (↑ / ↓). It must change with
/// the sort direction so the two states differ on screen even before the row
/// order is compared; the arrow is drawn from `SortDirection::arrow()` in both
/// shells.
fn sort_header_text(label: &str, active: bool, direction: SortDirection) -> String {
    if active {
        format!("{label}{}", direction.arrow())
    } else {
        label.to_string()
    }
}

/// Accessible name of a sortable column header, matching the browser shell.
fn sort_header_label(label: &str, active: bool, direction: SortDirection) -> String {
    if active {
        format!(
            "{label} 列で並び替え、現在 {}",
            a11y_sort_direction(direction)
        )
    } else {
        format!("{label} 列で並び替え")
    }
}

/// AccessKit `aria-sort` counterpart of the browser DOM mirror's attribute.
///
/// The browser mirror publishes a direction only on the active column; native
/// headers clear the property so a stale sort state is never announced.
fn a11y_sort_accesskit(active: bool, direction: SortDirection) -> Option<AccessKitSortDirection> {
    if !active {
        return None;
    }
    Some(match direction {
        SortDirection::Ascending => AccessKitSortDirection::Ascending,
        SortDirection::Descending => AccessKitSortDirection::Descending,
    })
}

/// Enter/Space on a focused column header is reserved for sorting (WCAG 2.1.1).
///
/// GPUI's focusable `Div` activates its existing `on_click` (SetSortKey) on the
/// key-up; `on_key_down` must not treat that key as Space=pause or a filter key.
fn is_sort_key_activation(key: &str, modifiers: Modifiers, editing: bool) -> bool {
    !editing && !modifiers.modified() && matches!(key, "enter" | "space")
}

/// Enter/Space on a focused process row is reserved for that row's `on_click`
/// (WCAG 2.1.1). Same unmodified-key predicate as the sortable header, so a
/// focused row never triggers Space=pause or filter editing underneath it.
fn is_row_activation(key: &str, modifiers: Modifiers, editing: bool) -> bool {
    is_sort_key_activation(key, modifiers, editing)
}

/// Textual severity for a colour-coded value (no colour dependency).
///
/// Mirrors the browser shell and the 60/85 thresholds of `theme::usage_color`,
/// so an AccessKit name never contradicts the colour it describes.
fn usage_severity(percent: f32) -> &'static str {
    if percent >= 85.0 {
        "高"
    } else if percent >= 60.0 {
        "中"
    } else {
        "低"
    }
}

/// Accessible name of a colour-coded utilisation gauge, matching the browser
/// shell's `a11y_usage_label`: the displayed percentage plus the Japanese
/// severity word, so a colour-blind reader (and AT-SPI) hears the same state
/// the colour conveys.
fn a11y_usage_label(title: &str, percent: f32) -> String {
    let percent = percent.clamp(0.0, 100.0);
    format!(
        "{title} {percent:.0}%、{severity}",
        severity = usage_severity(percent)
    )
}

/// Displayed GPU utilisation; an unreported driver value stays an honest "—".
fn gpu_usage_text(usage: Option<f32>) -> String {
    usage
        .map(format::format_percent)
        .unwrap_or_else(|| "—".to_string())
}

/// Displayed VRAM pair; both halves must be present before a ratio is shown.
fn gpu_vram_text(used: Option<u64>, total: Option<u64>) -> String {
    match (used, total) {
        (Some(used), Some(total)) => format::format_used_of_total(used, total),
        _ => "—".to_string(),
    }
}

/// Accessible name of the GPU gauge, matching the other utilisation gauges.
fn gpu_usage_a11y_label(usage: Option<f32>) -> String {
    usage
        .map(|percent| a11y_usage_label("GPU 使用率", percent))
        .unwrap_or_else(|| "GPU 使用率 —、不明".to_string())
}

/// Circular alternative to [`accessible_metric_bar`], drawn with GPUI's existing
/// canvas/path primitives (no new dependency, no `unsafe`, no custom element).
///
/// The returned element deliberately keeps the **same** element id, AccessKit
/// `Role::ProgressIndicator`, numeric value and accessible name as the bar it
/// replaces. Switching chart styles therefore leaves the CDP/AX contract and
/// the DOM proof untouched: only the pixels inside the gauge change.
fn accessible_metric_donut(
    id: impl Into<ElementId>,
    percent: f32,
    color: u32,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    let percent = percent.clamp(0.0, 100.0);
    let fraction = (percent / 100.0).clamp(0.0, 1.0);
    let track_color = palette().surface;
    let diameter = px(24.0);
    div()
        .w(diameter)
        .h(diameter)
        .flex_none()
        .id(id)
        .role(Role::ProgressIndicator)
        .aria_label(label)
        .aria_numeric_value(percent as f64)
        .aria_value(format!("{percent:.0}%"))
        .child(
            canvas(
                move |_bounds, _window, _cx| (fraction, color, track_color),
                move |bounds, (fraction, color, track_color), window, _cx| {
                    let thickness = px(6.0);
                    let radius = (bounds.size.width.min(bounds.size.height) / 2.0
                        - thickness / 2.0)
                        .max(px(1.0));
                    let center = bounds.center();
                    let radii = point(radius, radius);
                    let top = center - point(px(0.0), radius);
                    let bottom = center + point(px(0.0), radius);

                    // The dim track is a full ring painted as two stroked half circles.
                    let mut track = PathBuilder::stroke(thickness);
                    track.move_to(top);
                    track.arc_to(radii, px(0.0), true, true, bottom);
                    track.arc_to(radii, px(0.0), true, true, top);
                    if let Ok(path) = track.build() {
                        window.paint_path(path, rgb(track_color));
                    }

                    if fraction <= 0.0 {
                        return;
                    }
                    // The fill starts at 12 o'clock and grows clockwise. A full
                    // ring needs two arcs because `arc_to` cannot draw a 360° span.
                    let sweep = fraction * 360.0;
                    let mut filled = PathBuilder::stroke(thickness);
                    filled.move_to(top);
                    if sweep >= 359.9 {
                        filled.arc_to(radii, px(0.0), true, true, bottom);
                        filled.arc_to(radii, px(0.0), true, true, top);
                    } else {
                        let end_angle = -std::f32::consts::FRAC_PI_2 + sweep.to_radians();
                        let (sin, cos) = end_angle.sin_cos();
                        let end = point(center.x + radius * cos, center.y + radius * sin);
                        filled.arc_to(radii, px(0.0), sweep > 180.0, true, end);
                    }
                    if let Ok(path) = filled.build() {
                        window.paint_path(path, rgb(color));
                    }
                },
            )
            .size_full(),
        )
}

/// Japanese state of a temperature reading relative to its two thresholds.
///
/// Only finite readings and strictly positive thresholds are compared: a NaN
/// from a driver or a missing/broken threshold must never be reported as an
/// optimistic "正常". Mirrors the browser shell's `temperature_severity`.
fn temperature_severity_label(
    temperature_c: Option<f32>,
    max_c: Option<f32>,
    critical_c: Option<f32>,
) -> &'static str {
    let finite = |value: Option<f32>| value.filter(|value| value.is_finite());
    let positive = |value: Option<f32>| finite(value).filter(|value| *value > 0.0);
    let Some(temperature) = finite(temperature_c) else {
        return "不明";
    };
    let max = positive(max_c);
    let critical = positive(critical_c);
    if max.is_none() && critical.is_none() {
        return "不明";
    }
    if critical.is_some_and(|critical| temperature >= critical) {
        return "危険";
    }
    if max.is_some_and(|max| temperature >= max) {
        return "注意";
    }
    "正常"
}

/// Accessible name of a temperature gauge: sensor, already-displayed value
/// (including thresholds) and the textual state (正常/注意/危険/不明).
fn a11y_temperature_label(
    sensor: &str,
    value_text: &str,
    temperature_c: Option<f32>,
    max_c: Option<f32>,
    critical_c: Option<f32>,
) -> String {
    format!(
        "{sensor} 温度 {value_text}、{state}",
        state = temperature_severity_label(temperature_c, max_c, critical_c)
    )
}

/// Accessible name of one process row, matching the browser shell.
///
/// `name` is the already-displayed (possibly 伏せ字化済み) value, so a screen
/// reader never hears an identifier that the screenshot hides.
#[allow(clippy::too_many_arguments)]
fn a11y_row_label(
    name: &str,
    status: ProcessStatus,
    cpu: f32,
    memory_bytes: u64,
    swap_bytes: u64,
    virtual_memory_bytes: u64,
    pid: u32,
    selected: bool,
) -> String {
    let suffix = if selected { "、選択中" } else { "" };
    format!(
        "プロセス {name}、状態 {status_label}、CPU {cpu_label}（{severity}）、メモリ {memory_label}、スワップ {swap_label}、仮想メモリ {virtual_memory_label}、PID {pid}{suffix}",
        status_label = status.label(),
        cpu_label = format::format_cpu_percent(cpu),
        severity = usage_severity(cpu),
        memory_label = format::format_bytes(memory_bytes),
        swap_label = format::format_bytes(swap_bytes),
        virtual_memory_label = format::format_bytes(virtual_memory_bytes),
    )
}

/// Accessible name of an application-group row (R1-APPDRAW, R1-OTHERS).
///
/// Announces the same totals and member count the visible row shows and no
/// representative process's PID/user/status, which are not meaningful for a
/// group. `name` is already redacted by the caller like `a11y_row_label`.
/// For the synthetic Others row the headline is built from `process_count`
/// instead of the reserved view-model label, so the accessible name always
/// contains the visible `その他 N アプリ` text.
#[allow(clippy::too_many_arguments)]
fn a11y_group_row_label(
    name: &str,
    cpu: f32,
    memory_bytes: u64,
    swap_bytes: u64,
    virtual_memory_bytes: u64,
    process_count: usize,
    selected: bool,
    is_others: bool,
) -> String {
    let suffix = if selected { "、選択中" } else { "" };
    let headline = if is_others {
        format!("その他 {process_count} アプリ")
    } else {
        format!("アプリ {name}")
    };
    format!(
        "{headline}、{count} プロセス、CPU 合計 {cpu_label}（{severity}）、メモリ合計 {memory_label}、スワップ合計 {swap_label}、仮想メモリ合計 {virtual_memory_label}{suffix}",
        count = process_count,
        cpu_label = format::format_cpu_percent(cpu),
        severity = usage_severity(cpu),
        memory_label = format::format_bytes(memory_bytes),
        swap_label = format::format_bytes(swap_bytes),
        virtual_memory_label = format::format_bytes(virtual_memory_bytes),
    )
}

/// Accessible name of a display-only section heading (C1-TOTALS).
///
/// Reads the same totals the visible heading cells show and the number of
/// processes they cover. No representative process identity, status or PID is
/// ever announced: a heading remains a `RowHeader`, never a selectable row.
fn a11y_section_header_label(
    name: &str,
    cpu: f32,
    memory_bytes: u64,
    swap_bytes: u64,
    virtual_memory_bytes: u64,
    process_count: usize,
) -> String {
    format!(
        "{name}、{process_count} プロセス、合計 CPU {cpu_label}、合計メモリ {memory_label}、合計スワップ {swap_label}、合計仮想メモリ {virtual_memory_label}",
        cpu_label = format::format_cpu_percent(cpu),
        memory_label = format::format_bytes(memory_bytes),
        swap_label = format::format_bytes(swap_bytes),
        virtual_memory_label = format::format_bytes(virtual_memory_bytes),
    )
}

/// Collapses whitespace and truncates for a one-line live announcement.
fn truncate_label(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let mut out: String = normalized
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

/// Text announced by the native status bar's AccessKit live node.
///
/// The browser shell also has a `stale` flag (a cached snapshot after a failed
/// poll) and mirrors the announcement into a DOM region. Native has no live
/// agent polling and no cached snapshot, so there is no freshness state to
/// announce: a failed native probe is a persistent `StatusMessage` instead.
/// If a freshness flag is added later, its user-facing wording must be the
/// Japanese `古いデータ` — never the internal `stale` / `赤退` terms.
///
/// The `text` is the already-redacted display string (Z1-A11Y); only the
/// `is_error` flag comes from the original `StatusMessage`. Callers must never
/// pass raw `StatusMessage::text` here, or a probe/control error could leak a
/// local path or host name through the native accessibility tree.
fn a11y_live_text(status: Option<(&str, bool)>) -> String {
    let Some((text, is_error)) = status else {
        return "ステータス: 変更なし".to_string();
    };
    let prefix = if is_error && !text.contains("エラー") {
        "エラー: "
    } else {
        ""
    };
    format!("{prefix}{}", truncate_label(text, 160))
}

/// Replaces local identifiers with generic values for public screenshots.
///
/// The rules are shared with the agent's `--redact` snapshot endpoint so the
/// native UI and the JSON evidence hide the same set of identifiers.
fn redact_text(text: &str, hostname: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default();
    let ids = tm_core::redact::RedactionIdentifiers {
        home: &home,
        user: &user,
        hostname,
    };
    tm_core::redact::redact_text(text, &ids)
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
    TogglePaused,
    ToggleDetails,
    Refresh,
    ShowHelp,
    ClearFilter,
}

/// Resolves a key press to a shell action without touching GPUI state.
///
/// `editing_text` mirrors `TaskManagerApp::filter_editing`, which is `true` for
/// the whole IME session (including uncommitted composition). While it is set,
/// only the three text-editing keys are resolved: arrows, Page keys, Home/End
/// and shell shortcuts must reach the input method / browser instead, matching
/// the Web shell's rule that navigation never steals text input.
fn key_action(key: &str, modifiers: Modifiers, editing_text: bool) -> Option<KeyAction> {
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
        (false, "up") => Some(KeyAction::SelectRelative(-1)),
        (false, "down") => Some(KeyAction::SelectRelative(1)),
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

/// Help overlay shortcuts. Kept as a pure table so the wording can be asserted
/// in unit tests (in particular that `Esc` is listed exactly once and that its
/// description matches the real `on_key_down` priority).
///
/// `Esc` is intentionally consolidated into a single row: the shell resolves it
/// with the priority dialog > help > filter, so while the help overlay is open a
/// bare `Esc` only closes the help (it never clears the filter). F1 is a plain
/// toggle and no longer shares a row with `Esc`.
fn help_shortcuts() -> [(&'static str, &'static str); 13] {
    [
        ("↑ / ↓", "行の選択"),
        ("PgUp / PgDn", "10 行移動"),
        ("Home / End", "先頭 / 末尾"),
        ("Space", "更新の一時停止・再開"),
        ("Ctrl+F / Cmd+F", "絞り込み入力"),
        ("Ctrl+K / Cmd+K", "選択プロセスの終了"),
        ("F2", "詳細パネルの表示切替"),
        ("F5", "今すぐ更新"),
        ("F1", "このヘルプを開く / 閉じる"),
        ("Enter", "確認ダイアログをキャンセル（安全側）"),
        (
            "Enter / Space",
            "行のグループ展開/折りたたみ（行フォーカス時）",
        ),
        ("Ctrl/Cmd+Enter", "確認ダイアログでシグナルを実行"),
        (
            "Esc",
            "ダイアログ/ヘルプを閉じる · 絞り込み解除（表示中は閉じる操作が優先）",
        ),
    ]
}

/// Which overlay was visible in the last rendered frame. Focusing on open and
/// restoring on close is driven by transitions of this value in `Render::render`,
/// so it works for both keyboard shortcuts and button clicks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayKind {
    None,
    Dialog,
    Settings,
    Help,
}

/// The two focusable controls of the confirmation dialog. Both Tab and
/// Shift+Tab toggle between them, which is enough to keep focus in the modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialogButton {
    Cancel,
    Confirm,
}

impl DialogButton {
    fn next(self) -> Self {
        match self {
            Self::Cancel => Self::Confirm,
            Self::Confirm => Self::Cancel,
        }
    }
}

/// Maps a key press while the confirmation dialog is open to a safe action.
///
/// A single Enter always cancels; confirming a signal requires Ctrl/Cmd+Enter or
/// an explicit click on the confirm button. This is the safety-critical part of
/// the dialog: an accidental Enter must never terminate a process.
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
        a11y_filter_hint, a11y_filter_label, a11y_group_row_label, a11y_live_text, a11y_row_label,
        a11y_section_header_label, a11y_sort_accesskit, a11y_sort_direction,
        a11y_temperature_label, a11y_usage_label, app_lookup_key, apply_retry_status,
        bottom_pinned_row_index, cgroup_group_text, dialog_command, gpu_usage_a11y_label,
        gpu_usage_text, gpu_vram_text, help_shortcuts, is_row_activation, is_sort_key_activation,
        key_action, normalised_group_cpu, power_summary_text, process_row_values,
        report_save_result, resolve_probe_retry, sanitize_app_display_name, signal_enabled,
        sort_header_label, sort_header_text, table_columns, temperature_severity_label,
        truncate_label, usage_severity, AccessKitSortDirection, BackendInit, DialogButton,
        KeyAction, ProbeRetry, MAX_APP_DISPLAY_NAME_CHARS,
    };
    use gpui_kit::Modifiers;
    use std::time::Duration;
    use tm_core::{
        format, PlatformInfo, ProcessKey, ProcessSnapshot, ProcessStatus, Signal, SortDirection,
        SortKey,
    };
    use tm_viewmodel::{
        AppGroupRow, AppRowKind, Command, Dashboard, StatusMessage, DEFAULT_REFRESH_INTERVAL,
        OTHERS_APP_GROUP_KEY,
    };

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
        // Tab is handled by the focus-cycling path, never as a dialog command.
        assert_eq!(dialog_command("tab", plain()), None);
        assert_eq!(dialog_command("enter", ctrl()), Some(Command::ConfirmKill));
        assert_eq!(dialog_command("enter", cmd()), Some(Command::ConfirmKill));
    }

    #[test]
    fn dialog_tab_cycles_between_the_two_buttons_in_both_directions() {
        // With two buttons, forward and backward Tab both toggle, which keeps
        // keyboard focus inside the modal (there is no built-in focus scope in
        // this GPUI backend).
        assert_eq!(DialogButton::Cancel.next(), DialogButton::Confirm);
        assert_eq!(DialogButton::Confirm.next(), DialogButton::Cancel);
        assert_eq!(
            DialogButton::Cancel.next().next(),
            DialogButton::Cancel,
            "tab must cycle back to the first button"
        );
    }

    #[test]
    fn help_lists_esc_exactly_once_with_priority_wording() {
        let shortcuts = help_shortcuts();
        let esc_rows: Vec<_> = shortcuts.iter().filter(|(key, _)| *key == "Esc").collect();
        assert_eq!(esc_rows.len(), 1, "Esc must appear in exactly one row");
        let (_, description) = esc_rows[0];
        assert!(
            description.contains("ダイアログ") && description.contains("ヘルプ"),
            "the Esc description must cover both overlays: {description}"
        );
        assert!(
            description.contains("閉じる") && description.contains("絞り込み解除"),
            "the Esc description must state both actions: {description}"
        );
        // F1 no longer shares a row with Esc, so the two keys are unambiguous.
        let f1_rows: Vec<_> = shortcuts.iter().filter(|(key, _)| *key == "F1").collect();
        assert_eq!(f1_rows.len(), 1);
        assert!(!f1_rows[0].1.contains("Esc"), "F1 row must not re-list Esc");
    }

    #[test]
    fn ctrl_and_cmd_start_filter_editing() {
        assert_eq!(key_action("f", ctrl(), false), Some(KeyAction::BeginFilter));
        assert_eq!(key_action("f", cmd(), false), Some(KeyAction::BeginFilter));
    }

    #[test]
    fn ctrl_and_cmd_request_termination() {
        assert_eq!(
            key_action("k", ctrl(), false),
            Some(KeyAction::RequestTerminate)
        );
        assert_eq!(
            key_action("k", cmd(), false),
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
            assert_eq!(key_action(key, plain(), false), Some(action), "{key}");
        }
    }

    #[test]
    fn navigation_never_fires_while_filter_text_is_being_edited() {
        // R3-A02: arrows, page keys and Home/End are IME candidate / caret keys.
        for key in [
            "up", "down", "pageup", "pagedown", "home", "end", "space", "f1", "f2", "f5",
        ] {
            assert_eq!(
                key_action(key, plain(), true),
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
                    key_action(key, modifiers, true),
                    None,
                    "shortcut must not fire during text input: {key}"
                );
            }
        }
    }

    #[test]
    fn editing_keys_still_work_while_filter_text_is_being_edited() {
        assert_eq!(
            key_action("escape", plain(), true),
            Some(KeyAction::CancelFilter)
        );
        assert_eq!(
            key_action("enter", plain(), true),
            Some(KeyAction::CommitFilter)
        );
        assert_eq!(
            key_action("backspace", plain(), true),
            Some(KeyAction::BackspaceFilter)
        );
        // Text keystrokes stay with the platform IME / browser input mirror.
        assert_eq!(key_action("a", plain(), true), None);
        assert_eq!(key_action("あ", plain(), true), None);
    }

    #[test]
    fn modified_editing_keys_are_left_to_the_platform() {
        for modifiers in [ctrl(), cmd()] {
            assert_eq!(key_action("backspace", modifiers, true), None);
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
                assert_eq!(key_action(key, modifiers, false), None, "{key}");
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
    fn sort_header_accessible_name_spells_out_the_direction_in_japanese() {
        assert_eq!(a11y_sort_direction(SortDirection::Ascending), "昇順");
        assert_eq!(a11y_sort_direction(SortDirection::Descending), "降順");
        assert_eq!(
            sort_header_label("CPU", true, SortDirection::Descending),
            "CPU 列で並び替え、現在 降順"
        );
        assert_eq!(
            sort_header_label("名前", false, SortDirection::Ascending),
            "名前 列で並び替え"
        );
    }

    #[test]
    fn sort_header_visible_text_changes_with_direction() {
        // Tofu regression: ▲/▼ used to be missing from IBM Plex, so both
        // directions rendered as the same box. The visible header must differ.
        let asc = sort_header_text("CPU", true, SortDirection::Ascending);
        let desc = sort_header_text("CPU", true, SortDirection::Descending);
        assert_eq!(asc, "CPU↑");
        assert_eq!(desc, "CPU↓");
        assert_ne!(asc, desc);
        assert_eq!(
            sort_header_text("CPU", false, SortDirection::Ascending),
            "CPU"
        );
    }

    #[test]
    fn focused_sort_header_owns_enter_space_for_accesskit() {
        assert_eq!(
            a11y_sort_accesskit(true, SortDirection::Ascending),
            Some(AccessKitSortDirection::Ascending)
        );
        assert_eq!(
            a11y_sort_accesskit(true, SortDirection::Descending),
            Some(AccessKitSortDirection::Descending)
        );
        assert_eq!(a11y_sort_accesskit(false, SortDirection::Ascending), None);
        assert_eq!(a11y_sort_accesskit(false, SortDirection::Descending), None);

        assert!(is_sort_key_activation("enter", plain(), false));
        assert!(is_sort_key_activation("space", plain(), false));
        assert!(!is_sort_key_activation("enter", plain(), true));
        assert!(!is_sort_key_activation(
            "space",
            Modifiers {
                shift: true,
                ..plain()
            },
            false
        ));
        // 既存の Space=一時停止 / F2 ショートカットは見出し以外で従来どおり。
        assert_eq!(
            key_action("space", plain(), false),
            Some(KeyAction::TogglePaused)
        );
        assert_eq!(
            key_action("f2", plain(), false),
            Some(KeyAction::ToggleDetails)
        );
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
    fn filter_box_accessible_name_matches_browser_shell() {
        assert_eq!(a11y_filter_label(), "プロセスの絞り込み");
    }

    #[test]
    fn filter_box_hint_follows_composition_and_editing_state() {
        assert_eq!(a11y_filter_hint(true, true), "変換中");
        assert_eq!(a11y_filter_hint(true, false), "変換中");
        assert_eq!(a11y_filter_hint(false, true), "入力可");
        assert_eq!(a11y_filter_hint(false, false), "クリックで入力");
    }

    #[test]
    fn filter_box_wires_textinput_role_and_redacted_value() {
        // `Div`'s role / aria fields are private to gpui-pre and this repo has
        // no window-rendering test harness, so check the wiring at the source
        // level. Split needles keep the test from matching its own literals.
        let source = include_str!("app.rs");
        assert!(
            source.contains(concat!(".role(", "Role::TextInput)")),
            "filter box must expose the AccessKit text-input role"
        );
        assert!(
            source.contains(concat!(".aria_label(", "a11y_filter_label())")),
            "filter box must expose the Japanese accessible name"
        );
        assert!(
            source.contains(concat!(
                "let filter_aria_value = self.display(self.dashboard.",
                "filter_text());"
            )),
            "aria_value must be fed the redacted display text"
        );
        assert!(
            source.contains(concat!(".aria_value(", "filter_aria_value)")),
            "filter box must expose the display text as its value"
        );
        assert!(
            source.contains(concat!(".aria_description(", "filter_a11y_hint)")),
            "filter box must expose the state hint as its description"
        );
    }

    #[test]
    fn filter_aria_value_never_speaks_raw_local_identifier() {
        // `aria_value` is fed `self.display(filter_text)`, which delegates to
        // the shared redaction boundary under `--redact`. A local identifier
        // typed into the filter must not survive into the announced value.
        use tm_core::redact::{redact_text as core_redact_text, RedactionIdentifiers};

        let ids = RedactionIdentifiers {
            home: "/home/testuser",
            user: "testuser",
            hostname: "nuc",
        };
        let redacted =
            core_redact_text("secret /home/testuser/project user:testuser host:nuc", &ids);
        assert!(!redacted.contains("testuser"), "{redacted}");
        assert!(!redacted.contains("/home/testuser"), "{redacted}");
        assert!(!redacted.contains("host:nuc"), "{redacted}");
        assert!(redacted.contains("<home>"), "{redacted}");
    }

    #[test]
    fn row_accessible_name_uses_japanese_wording_and_marks_selection() {
        let label = a11y_row_label(
            "emacs",
            ProcessStatus::Running,
            90.0,
            1_024,
            2_048,
            4_096,
            42,
            true,
        );
        assert!(label.contains("仮想メモリ 4.0 KiB"), "{label}");
        assert!(label.contains("スワップ 2.0 KiB"), "{label}");
        assert!(label.starts_with("プロセス emacs、状態 "), "{label}");
        assert!(label.contains("CPU 90.0%（高）"), "{label}");
        assert!(label.contains("PID 42"), "{label}");
        assert!(label.ends_with("、選択中"), "{label}");
        assert!(
            !label.contains("redact") && !label.contains("stale"),
            "{label}"
        );

        let plain = a11y_row_label("emacs", ProcessStatus::Sleeping, 10.0, 0, 0, 0, 1, false);
        assert!(!plain.contains("選択中"), "{plain}");
        assert!(plain.contains("CPU 10.0%（低）"), "{plain}");
    }

    #[test]
    fn usage_severity_matches_the_colour_thresholds() {
        assert_eq!(usage_severity(59.9), "低");
        assert_eq!(usage_severity(60.0), "中");
        assert_eq!(usage_severity(84.9), "中");
        assert_eq!(usage_severity(85.0), "高");
    }

    #[test]
    fn action_button_exposes_button_role_and_name_in_shared_base() {
        // `Div`'s role / aria fields are private to gpui-pre and there is no
        // window-rendering harness here, so verify the source wiring. Split
        // needles keep the test from matching its own literals. The inspected
        // slice ends before the enabled/disabled branch: both must inherit the
        // same semantics from `base`.
        let source = include_str!("ui.rs");
        let base = source
            .split(concat!("pub fn action_", "button("))
            .nth(1)
            .and_then(|rest| rest.split("if enabled {").next())
            .expect("action_button base must exist");
        assert!(
            base.contains(concat!(".role(", "Role::Button)")),
            "every action button must expose the AccessKit push-button role"
        );
        assert!(
            base.contains(concat!(".aria_label(", "label)")),
            "the visible label must also be the accessible name"
        );
        assert!(
            !base.contains("if enabled"),
            "role/name must live on the shared base, not in one branch"
        );
    }

    #[test]
    fn accessible_metric_bar_exposes_progress_indicator_semantics() {
        let source = include_str!("ui.rs");
        let helper = source
            .split(concat!("pub fn accessible_", "metric_bar("))
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .expect("accessible_metric_bar helper must exist");
        assert!(
            helper.contains(concat!(".role(", "Role::ProgressIndicator)")),
            "gauges must be discoverable as progress indicators by AT-SPI"
        );
        assert!(helper.contains(concat!(".aria_numeric_value(", "percent as f64)")));
        assert!(helper.contains(".aria_value(format!"));
        assert!(
            helper.contains("metric_bar(percent, color)"),
            "the visual bar must remain the unchanged metric_bar"
        );
    }

    #[test]
    fn help_overlay_exposes_a_named_dialog_to_atspi() {
        let source = include_str!("app.rs");
        let overlay = source
            .split(concat!("fn help_", "overlay("))
            .nth(1)
            .expect("help_overlay must exist");
        let header = overlay
            .split(".absolute()")
            .next()
            .expect("help overlay header must exist");
        assert!(
            header.contains(concat!(".role(", "Role::Dialog)")),
            "the F1 modal must be a dialog node in the real AccessKit tree"
        );
        assert!(
            header.contains(concat!(".aria_label(", "\"キーボード操作\")")),
            "the dialog must carry its Japanese title as accessible name"
        );
        assert!(
            overlay.contains(concat!("\"help-", "close\"")),
            "the close control must use the shared action_button (Role::Button)"
        );
    }

    #[test]
    fn settings_overlay_exposes_a_named_dialog_and_fixed_controls() {
        let source = include_str!("app.rs");
        let overlay = source
            .split(concat!("fn settings_", "overlay("))
            .nth(1)
            .expect("settings_overlay must exist")
            .split("impl EntityInputHandler")
            .next()
            .expect("settings_overlay slice must end at the next impl");
        let header = overlay
            .split(".absolute()")
            .next()
            .expect("settings overlay header must exist");
        assert!(
            header.contains(concat!(".role(", "Role::Dialog)")),
            "the settings modal must be a dialog node in the real AccessKit tree"
        );
        assert!(
            header.contains(concat!(".aria_label(", "\"設定\")")),
            "the dialog must carry its Japanese title as accessible name"
        );
        assert!(
            header.contains(concat!("\"settings-", "overlay\"")),
            "the settings overlay must use its fixed id"
        );
        assert!(
            overlay.contains(".occlude()"),
            "the modal must occlude the table underneath"
        );
        assert!(
            overlay.contains(concat!("\"settings-", "close\"")),
            "the close control must use the shared action_button (Role::Button)"
        );
        assert!(
            overlay.contains("エージェント接続先は Web 側で設定します"),
            "the fixed note must not expose any real connection value"
        );
        assert!(
            overlay.contains("self.show_help"),
            "settings must be hidden while help is open"
        );
        assert!(
            overlay.contains("pending_kill"),
            "settings must be hidden while the kill dialog is open"
        );
    }

    #[test]
    fn gear_button_opens_settings_and_keeps_help_exclusive() {
        let source = include_str!("app.rs");
        let top = source
            .split("fn top_bar(")
            .nth(1)
            .expect("top_bar must exist")
            .split("fn overview(")
            .next()
            .expect("top_bar slice must end at overview");
        assert!(
            top.contains(concat!("\"show-", "settings\"")),
            "the header gear button must use the fixed id"
        );
        assert!(
            top.contains(concat!("action_", "button(")),
            "the gear must be the shared action button (Role::Button + name)"
        );
        assert!(top.contains("this.show_settings = true;"));
        assert!(top.contains(concat!("this.show_", "help = false;")));
        assert!(top.contains("this.show_help = true;"));
        assert!(top.contains(concat!("this.show_", "settings = false;")));
        assert!(
            source.contains(concat!("show_settings: ", "false,")),
            "settings must start closed"
        );
        assert!(
            source.contains(concat!("settings_", "close_focus: cx.focus_handle(),")),
            "the close button must own a stable focus handle"
        );
    }

    #[test]
    fn render_prioritises_settings_before_help_and_restores_focus() {
        let source = include_str!("app.rs");
        let render = source
            .split("fn render(&mut self")
            .nth(1)
            .expect("Render::render must exist")
            .split("fn signal_enabled(")
            .next()
            .expect("render slice must end at the next helper");
        assert!(
            render.contains(concat!("OverlayKind::", "Settings")),
            "settings must be a first-class overlay state"
        );
        let kill = render
            .find("pending_kill")
            .expect("kill dialog must be evaluated first");
        let settings = render
            .find("self.show_settings")
            .expect("show_settings must be read in render");
        let help = render
            .find("self.show_help")
            .expect("show_help must be read in render");
        assert!(
            kill < settings && settings < help,
            "overlay priority must be kill → settings → help"
        );
        assert!(render.contains(concat!("settings_", "close_focus.focus(window, cx)")));
        assert!(render.contains(concat!(".children(", "settings)")));
    }

    #[test]
    fn settings_key_path_closes_on_escape_and_help_is_exclusive() {
        let source = include_str!("app.rs");
        let keys = source
            .split("fn on_key_down(")
            .nth(1)
            .expect("on_key_down must exist")
            .split("fn display(")
            .next()
            .expect("key handler slice must end at display");
        let kill = keys.find("pending_kill").expect("kill dialog first");
        let settings = keys
            .find(concat!("self.show_", "settings"))
            .expect("settings second");
        let help = keys
            .find(concat!("self.show_", "help"))
            .expect("help third");
        assert!(
            kill < settings && settings < help,
            "key priority must be kill → settings → help"
        );
        let block = keys
            .split(concat!("if self.show_", "settings {"))
            .nth(1)
            .expect("settings key block must exist")
            .split(concat!("if self.show_", "help {"))
            .next()
            .expect("settings block must end before help block");
        assert!(block.contains("key == \"escape\""));
        assert!(block.contains(concat!("self.show_settings = ", "false;")));
        assert!(block.contains(concat!("settings_", "close_focus.focus(window, cx)")));
        let help_action = keys
            .split(concat!("KeyAction::", "ShowHelp =>"))
            .nth(1)
            .expect("ShowHelp action must exist")
            .split(concat!("KeyAction::", "ClearFilter"))
            .next()
            .expect("ShowHelp arm slice must end");
        assert!(
            help_action.contains(concat!("self.show_settings = ", "false;")),
            "opening help must close settings"
        );
        let help_overlay = source
            .split(concat!("fn help_", "overlay("))
            .nth(1)
            .expect("help_overlay must exist")
            .split(concat!("fn settings_", "overlay("))
            .next()
            .expect("help_overlay slice must end at settings_overlay");
        assert!(
            help_overlay.contains("self.show_settings"),
            "help must be hidden while settings is open"
        );
    }

    #[test]
    fn settings_controls_only_emit_persisted_commands() {
        let source = include_str!("app.rs");
        let overlay = source
            .split(concat!("fn settings_", "overlay("))
            .nth(1)
            .expect("settings_overlay must exist")
            .split("impl EntityInputHandler")
            .next()
            .expect("settings_overlay slice must end");
        for command in [
            concat!("Command::Set", "Interval("),
            concat!("Command::Set", "SortSpec("),
            concat!("Command::Set", "DetailsVisible("),
            concat!("Command::Set", "TreeView("),
            concat!("Command::Set", "AppGrouping("),
        ] {
            assert!(overlay.contains(command), "settings must wire {command}");
        }
        assert!(overlay.contains(concat!("crate::theme::", "set_theme(new_theme)")));
        assert!(overlay.contains(concat!("this.", "save_settings()")));
        assert!(
            !overlay.contains(concat!("Role::", "TextInput")),
            "the settings modal must be mouse-only, with no text input"
        );
        let gate = source
            .split("let persist = matches!(")
            .nth(1)
            .expect("persist gate must exist")
            .split(");")
            .next()
            .expect("persist gate slice must end");
        for command in [
            concat!("Command::Set", "Interval(_)"),
            concat!("Command::Set", "SortSpec(_)"),
            concat!("Command::Set", "DetailsVisible(_)"),
            concat!("Command::Set", "TreeView(_)"),
        ] {
            assert!(gate.contains(command), "persist gate must keep {command}");
        }
    }

    #[test]
    fn settings_overlay_does_not_replace_existing_export_and_wire_contracts() {
        let source = include_str!("app.rs");
        assert!(
            source.contains(concat!("snapshot_", "to_csv(&snapshot, &ids)")),
            "the 12-column export contract must stay intact"
        );
        for role in [
            concat!("Role::", "Dialog"),
            concat!("Role::", "Button"),
            concat!("Role::", "Table"),
            concat!("Role::", "Status"),
        ] {
            assert!(source.contains(role), "missing AccessKit role {role}");
        }
    }

    #[test]
    fn usage_gauge_aria_label_spells_out_value_and_severity() {
        assert_eq!(a11y_usage_label("CPU 使用率", 90.0), "CPU 使用率 90%、高");
        assert_eq!(
            a11y_usage_label("メモリ使用率", 70.0),
            "メモリ使用率 70%、中"
        );
        assert_eq!(
            a11y_usage_label("スワップ使用率", 10.0),
            "スワップ使用率 10%、低"
        );
        // Out-of-range probe data is clamped like the visible bar.
        assert_eq!(a11y_usage_label("CPU 使用率", 140.0), "CPU 使用率 100%、高");
    }

    #[test]
    fn gpu_overview_helpers_never_fabricate_missing_telemetry() {
        assert_eq!(gpu_usage_text(None), "—");
        assert_eq!(gpu_usage_text(Some(62.5)), "62.5%");
        assert_eq!(gpu_vram_text(None, None), "—");
        assert_eq!(gpu_vram_text(Some(1_073_741_824), None), "—");
        assert_eq!(gpu_vram_text(None, Some(4 * 1_073_741_824)), "—");
        assert_eq!(
            gpu_vram_text(Some(1_073_741_824), Some(4 * 1_073_741_824)),
            format::format_used_of_total(1_073_741_824, 4 * 1_073_741_824)
        );
        assert_eq!(gpu_usage_a11y_label(None), "GPU 使用率 —、不明");
        assert_eq!(gpu_usage_a11y_label(Some(90.0)), "GPU 使用率 90%、高");
    }

    #[test]
    fn temperature_aria_label_carries_state_and_rejects_invalid_data() {
        assert_eq!(
            temperature_severity_label(Some(101.0), Some(68.0), Some(100.0)),
            "危険"
        );
        assert_eq!(
            temperature_severity_label(Some(70.0), Some(68.0), Some(100.0)),
            "注意"
        );
        assert_eq!(
            temperature_severity_label(Some(30.0), Some(68.0), Some(100.0)),
            "正常"
        );
        assert_eq!(temperature_severity_label(None, None, None), "不明");
        // A NaN reading or a broken threshold must never become "正常".
        assert_eq!(
            temperature_severity_label(Some(f32::NAN), Some(68.0), Some(100.0)),
            "不明"
        );
        assert_eq!(
            temperature_severity_label(Some(30.0), Some(-1.0), Some(0.0)),
            "不明"
        );

        let label = a11y_temperature_label(
            "CPU",
            "101°C / crit 100°C",
            Some(101.0),
            Some(68.0),
            Some(100.0),
        );
        assert_eq!(label, "CPU 温度 101°C / crit 100°C、危険");
    }

    #[test]
    fn gauge_aria_wiring_reaches_memory_swap_and_disk_bars() {
        let source = include_str!("app.rs");
        assert!(source.contains(concat!("accessible_", "metric_bar(")));
        assert!(source.contains(concat!("\"memory-", "usage-bar\"")));
        assert!(source.contains(concat!("\"swap-", "usage-bar\"")));
        assert!(source.contains(concat!("(\"disk-", "usage-bar\", index)")));
        assert!(source.contains(concat!("a11y_temperature_", "label(")));
    }

    #[test]
    fn donut_gauge_keeps_the_bars_accessibility_contract() {
        let source = include_str!("app.rs");
        let helper = source
            .split(concat!("fn accessible_", "metric_donut("))
            .nth(1)
            .expect("accessible_metric_donut must exist")
            .split("\n}\n")
            .next()
            .expect("donut helper slice must end");
        assert!(
            helper.contains(concat!(".role(", "Role::ProgressIndicator)")),
            "donut must keep the bar's AccessKit role"
        );
        assert!(helper.contains(".aria_label(label)"));
        assert!(helper.contains(concat!(".aria_numeric_value(", "percent as f64)")));
        assert!(helper.contains(".aria_value(format!"));
        assert!(
            helper.contains("canvas(") && helper.contains("PathBuilder::stroke"),
            "the ring must use GPUI's built-in canvas/path primitives only"
        );
        assert!(
            !helper.contains("unsafe"),
            "the donut helper must stay safe Rust"
        );
    }

    #[test]
    fn chart_style_toggle_defaults_to_bars_and_switches_all_three_gauges() {
        let source = include_str!("app.rs");
        assert!(
            source.contains("use_donut_charts: false"),
            "bars are the default chart style"
        );
        let overview = source
            .split("fn overview(")
            .nth(1)
            .expect("overview must exist")
            .split("fn toolbar(")
            .next()
            .expect("overview slice must end at toolbar");
        assert_eq!(
            overview.matches("accessible_metric_donut(").count(),
            3,
            "CPU, memory and swap must all switch to donuts"
        );
        for id in ["cpu-usage-bar", "memory-usage-bar", "swap-usage-bar"] {
            assert!(overview.contains(id), "missing gauge id {id}");
        }
        assert!(
            overview.contains("a11y_usage_label(\"CPU 使用率\", summary.cpu_total)"),
            "the CPU donut must keep the bar's accessible name"
        );
        let overlay = source
            .split("fn settings_overlay(")
            .nth(1)
            .expect("settings_overlay must exist")
            .split("impl EntityInputHandler")
            .next()
            .expect("settings slice must end");
        assert!(
            overlay.contains("\"グラフ\""),
            "settings must label the chart row"
        );
        assert!(overlay.contains("\"settings-chart-bar\""));
        assert!(overlay.contains("\"settings-chart-donut\""));
        assert!(
            overlay.contains("this.use_donut_charts = false;")
                && overlay.contains("this.use_donut_charts = true;"),
            "both chart buttons must mutate the shell-local flag"
        );
    }

    #[test]
    fn chart_style_toggle_does_not_change_export_or_wire_contracts() {
        let source = include_str!("app.rs");
        assert!(
            source.contains(concat!("snapshot_", "to_csv(&snapshot, &ids)")),
            "the 12-column export contract must stay intact"
        );
        assert!(
            source.contains("this.save_settings()"),
            "settings persistence is untouched"
        );
        assert!(!source.contains("donut") || source.contains("accessible_metric_bar("));
    }

    #[test]
    fn existing_table_row_and_status_accesskit_contract_is_preserved() {
        // The new dialog / button / gauge nodes must not replace the contracts
        // already consumed by the AT-SPI (ta-nativeax) discovery.
        let source = include_str!("app.rs");
        for role in [
            concat!("Role::", "Table"),
            concat!("Role::", "RowGroup"),
            concat!("Role::", "Row"),
            concat!("Role::", "ColumnHeader"),
            concat!("Role::", "Status"),
            concat!("Role::", "TextInput"),
        ] {
            assert!(source.contains(role), "missing AccessKit role {role}");
        }
    }

    #[test]
    fn status_live_text_avoids_internal_terms_and_marks_errors() {
        assert_eq!(a11y_live_text(None), "ステータス: 変更なし");
        let error = StatusMessage {
            text: "収集不可".to_string(),
            is_error: true,
            persistent: true,
        };
        assert_eq!(
            a11y_live_text(Some((&error.text, error.is_error))),
            "エラー: 収集不可"
        );
        let info = StatusMessage {
            text: "  更新  しました ".to_string(),
            is_error: false,
            persistent: false,
        };
        assert_eq!(
            a11y_live_text(Some((&info.text, info.is_error))),
            "更新 しました"
        );
    }

    #[test]
    fn status_a11y_announcement_never_speaks_raw_local_identifiers() {
        // Z1-A11Y: the AccessKit live region is fed the same redacted display
        // string as the visible status bar, never raw `StatusMessage::text`.
        let source = include_str!("app.rs");
        assert!(
            source.contains(concat!(
                "let status_text = status.as_ref().map(|status| self.",
                "display(&status.text));"
            )),
            "the announcement must be built from the redacted status text"
        );
        assert!(
            source.contains(concat!(".aria_value(", "live_text)")),
            "aria_value must expose the redacted announcement"
        );
        assert!(
            source.contains(concat!("node.set_label(", "announcement)")),
            "the synthetic live node must expose the redacted announcement"
        );

        // Behavioural proof: with --redact the shared boundary strips local
        // paths, user names and host names from the announced error text.
        use tm_core::redact::{redact_text as core_redact_text, RedactionIdentifiers};
        let ids = RedactionIdentifiers {
            home: "/home/testuser",
            user: "testuser",
            hostname: "nuc",
        };
        let raw = "probe failed under /home/testuser/proj on nuc for user testuser";
        let redacted = core_redact_text(raw, &ids);
        let announced = a11y_live_text(Some((&redacted, true)));
        assert!(!announced.contains("/home/testuser"), "{announced}");
        assert!(!announced.contains("testuser"), "{announced}");
        assert!(!announced.contains("nuc"), "{announced}");
        assert!(announced.starts_with("エラー: "), "{announced}");
    }

    #[test]
    fn cgroup_detail_row_never_shows_raw_local_identifiers() {
        // Z1-A11Y: cgroup labels derive from /proc paths and can embed local
        // identifiers; the detail row must use the sensor-row redaction path.
        let source = include_str!("app.rs");
        assert!(
            source.contains(concat!(
                "cgroup_group_text(&self.display(&group.label), ",
                "group.members.len())"
            )),
            "cgroup detail row must feed its label through self.display"
        );

        use tm_core::redact::{redact_text as core_redact_text, RedactionIdentifiers};
        let ids = RedactionIdentifiers {
            home: "/home/testuser",
            user: "testuser",
            hostname: "nuc",
        };
        let raw = "/home/testuser/nuc.slice";
        let redacted = core_redact_text(raw, &ids);
        let row = cgroup_group_text(&redacted, 3);
        assert!(!row.contains("/home/testuser"), "{row}");
        assert!(!row.contains("testuser"), "{row}");
        assert!(!row.contains("nuc"), "{row}");
        assert!(row.contains("<home>"), "{row}");
        assert!(row.ends_with("— 3 件"), "{row}");
    }

    #[test]
    fn failed_settings_save_is_visible_but_success_preserves_status() {
        use crate::settings::NOTICE_SAVE_FAILED;
        use std::io;

        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        dashboard.set_persistent_status("起動時の警告");
        report_save_result(
            &mut dashboard,
            Err(io::Error::other("secret /home/user/settings.json")),
        );
        let status = dashboard.status().expect("failed save must be visible");
        assert!(status.is_error);
        assert!(
            status.persistent,
            "save failure must persist like the web shell"
        );
        assert!(status.text.ends_with(NOTICE_SAVE_FAILED), "{}", status.text);
        assert!(
            !status.text.contains("/home"),
            "I/O detail must not leak into the status: {}",
            status.text
        );

        // A successful save must not erase an existing (startup) notice.
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        dashboard.set_persistent_status("起動時の警告");
        report_save_result(&mut dashboard, Ok(()));
        let status = dashboard
            .status()
            .expect("success must not clear an existing status");
        assert!(status.text.ends_with("起動時の警告"), "{}", status.text);
    }

    #[test]
    fn truncate_label_boundaries_keep_a_visible_ellipsis() {
        // A zero limit still yields the ellipsis marker (a visibly truncated
        // announcement); no byte slicing is involved.
        assert_eq!(truncate_label("abc", 0), "…");
        assert_eq!(truncate_label("", 0), "");
        // A one-char limit keeps a single char verbatim but collapses a longer
        // input to the ellipsis (1 - 1 = 0 kept chars + ellipsis).
        assert_eq!(truncate_label("a", 1), "a");
        assert_eq!(truncate_label("abc", 1), "…");
    }

    #[test]
    fn truncate_label_counts_chars_not_bytes_and_preserves_utf8() {
        // Whitespace is collapsed first, then the char limit is applied.
        assert_eq!(truncate_label("  収集  不可  ", 10), "収集 不可");
        // Over the limit: exactly `max_chars` chars, the last one being '…'.
        let over = truncate_label("abcdefghij", 5);
        assert_eq!(over, "abcd…");
        assert_eq!(over.chars().count(), 5);

        // Multibyte text: every cut lands on a char boundary, so the result is
        // always valid UTF-8 and a prefix of the original string.
        let text = "日本語の長いステータスメッセージです";
        for limit in [0, 1, 2, 3, 5, 8] {
            let out = truncate_label(text, limit);
            assert_eq!(String::from_utf8(out.as_bytes().to_vec()).unwrap(), out);
            let kept = out.strip_suffix('…').unwrap_or(out.as_str());
            assert!(text.starts_with(kept), "limit={limit}: {out}");
            assert!(out.chars().count() <= limit.max(1), "limit={limit}: {out}");
        }
        // A limit at or above the length returns the whole normalized string.
        assert_eq!(truncate_label(text, 100), text);
    }

    #[test]
    fn probe_retry_rebuilds_the_native_probe_through_startup_resolution() {
        // Success is only a freshly built native probe, never a synthetic one.
        let calls = std::cell::Cell::new(0);
        let outcome = resolve_probe_retry(false, || {
            calls.set(calls.get() + 1);
            Ok::<_, tm_core::ProbeError>(())
        });
        assert_eq!(outcome, ProbeRetry::Recovered(()));
        assert_eq!(
            calls.get(),
            1,
            "retry must actually re-run the native factory"
        );
    }

    #[test]
    fn probe_retry_keeps_the_shared_failure_wording_when_still_unavailable() {
        let error = tm_core::ProbeError::Permission("再試行も失敗".to_string());
        let expected = tm_core::demo::probe_failure_message(&error);
        let outcome = resolve_probe_retry(false, || Err::<(), _>(error));
        assert_eq!(outcome, ProbeRetry::StillFailed(expected.clone()));
        // Byte-for-byte identical to the startup path's persistent status.
        let startup = BackendInit::resolve(false, || {
            Err::<(), _>(tm_core::ProbeError::Permission("再試行も失敗".to_string()))
        });
        assert_eq!(startup.startup_status(), Some(expected.as_str()));
    }

    #[test]
    fn probe_retry_never_installs_demo_data() {
        // Defensive: even if a caller passed demo = true, retry cannot install
        // synthetic data or touch the native factory.
        let called = std::cell::Cell::new(false);
        let outcome = resolve_probe_retry(true, || {
            called.set(true);
            Ok::<_, tm_core::ProbeError>(())
        });
        assert!(matches!(outcome, ProbeRetry::StillFailed(_)));
        assert!(
            !called.get(),
            "demo resolution must not create a native probe"
        );
    }

    #[test]
    fn retry_status_clears_only_the_matching_persistent_failure() {
        let recovered: ProbeRetry<()> = ProbeRetry::Recovered(());
        let original = "元の起動エラー";

        let mut dashboard = Dashboard::new(
            PlatformInfo::native_read_only("収集不可"),
            DEFAULT_REFRESH_INTERVAL,
        );
        dashboard.set_persistent_status(original);
        // The stored text carries the shared error prefix, which is exactly
        // what the retry path passes back from `dashboard.status()`.
        let stored = dashboard.status().unwrap().text.clone();
        apply_retry_status(&mut dashboard, &recovered, &stored);
        assert_eq!(dashboard.status(), None, "matching failure must be cleared");

        // An unrelated persistent notice is preserved by a recovery.
        let mut dashboard = Dashboard::new(
            PlatformInfo::native_read_only("収集不可"),
            DEFAULT_REFRESH_INTERVAL,
        );
        dashboard.set_persistent_status("設定の警告");
        apply_retry_status(&mut dashboard, &recovered, &stored);
        assert!(
            dashboard
                .status()
                .is_some_and(|status| status.text.ends_with("設定の警告")),
            "a retry must not erase an unrelated notice"
        );

        // A still-failing probe re-publishes the failure as a persistent error.
        let failed: ProbeRetry<()> = ProbeRetry::StillFailed("再試行失敗".to_string());
        apply_retry_status(&mut dashboard, &failed, original);
        let status = dashboard.status().expect("failure must stay visible");
        assert!(status.persistent && status.is_error);
        assert!(status.text.ends_with("再試行失敗"), "{}", status.text);
    }

    #[test]
    fn probe_unavailable_overlay_wires_a_retry_control() {
        // The failure overlay must expose a retry button bound to the recovery
        // path; split literals keep this test from matching its own source.
        let source = include_str!("app.rs");
        assert!(
            source.contains(concat!("\"retry-", "probe\"")),
            "failure overlay must expose a retry button"
        );
        assert!(
            source.contains(concat!("this.", "retry_probe(cx);")),
            "retry button must rebuild the probe through the startup path"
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
    fn settings_debug_hook_never_emits_the_absolute_config_path() {
        let label = super::TaskManagerApp::config_file_label(Some(std::path::PathBuf::from(
            "/home/alice/.config/gpui-task-manager/settings.json",
        )));
        assert_eq!(label, "settings.json");
        assert!(!label.contains("home"));
        assert!(!label.contains("alice"));
        assert!(!label.contains('/'));

        let none = super::TaskManagerApp::config_file_label(None);
        assert_eq!(none, "<unknown>");
        assert!(!none.contains('/'));
    }

    fn sample_process(pid: u32, name: &str) -> ProcessSnapshot {
        ProcessSnapshot {
            key: ProcessKey::new(pid, 1_700_000_000),
            name: name.to_string(),
            command: format!("/usr/bin/{name} --flag"),
            user: Some("alice".to_string()),
            status: ProcessStatus::Sleeping,
            cpu_percent: 1.0,
            memory_bytes: 1_024,
            swap_bytes: 2_048,
            virtual_memory_bytes: 4_096,
            read_bytes: 8_192,
            write_bytes: 4_096,
            threads: Some(7),
            parent_pid: Some(1),
        }
    }

    fn sample_group() -> AppGroupRow {
        let first = ProcessKey::new(100, 1_700_000_000);
        AppGroupRow {
            kind: AppRowKind::Group,
            key: "firefox".to_string(),
            label: "firefox".to_string(),
            index: 0,
            process_key: first,
            member_keys: vec![first, ProcessKey::new(101, 1_700_000_000)],
            depth: 0,
            has_children: true,
            expanded: false,
            cpu_percent: 12.5,
            memory_bytes: 3 * 1_024 * 1_024,
            swap_bytes: 6 * 1_024 * 1_024,
            virtual_memory_bytes: 12 * 1_024 * 1_024,
            read_rate: 3_000,
            write_rate: 1_000,
            process_count: 3,
        }
    }

    fn sample_others(app_count: usize) -> AppGroupRow {
        let first = ProcessKey::new(200, 1_700_000_000);
        AppGroupRow {
            kind: AppRowKind::Others,
            key: "\0others".to_string(),
            label: "others".to_string(),
            index: 0,
            process_key: first,
            member_keys: vec![first, ProcessKey::new(201, 1_700_000_000)],
            depth: 0,
            has_children: true,
            expanded: false,
            cpu_percent: 20.0,
            memory_bytes: 4 * 1_024 * 1_024,
            swap_bytes: 8 * 1_024 * 1_024,
            virtual_memory_bytes: 16 * 1_024 * 1_024,
            read_rate: 7_000,
            write_rate: 2_000,
            process_count: app_count,
        }
    }

    #[test]
    fn multi_process_group_command_is_emphasised_but_single_is_not() {
        let representative = sample_process(100, "firefox");
        let multi = process_row_values(
            Some(&sample_group()),
            &representative,
            1,
            false,
            0,
            true,
            (0, 0),
        );
        assert!(multi.command_emphasis, "3 プロセス must stand out");
        assert_eq!(multi.command, "3 プロセス");
        assert!(multi.is_group);
        assert!(!multi.is_others);

        let mut single = sample_group();
        single.process_count = 1;
        single.has_children = false;
        single.member_keys = vec![single.process_key];
        let one = process_row_values(Some(&single), &representative, 1, false, 0, false, (0, 0));
        assert!(!one.command_emphasis, "one process keeps the normal style");
        assert_eq!(one.command, "1 プロセス");

        let flat = process_row_values(None, &representative, 1, false, 0, false, (0, 0));
        assert!(!flat.command_emphasis);
        assert_eq!(flat.command, representative.command);
    }

    #[test]
    fn others_row_shows_app_count_expand_hint_and_toggle_key() {
        let others = sample_others(4);
        let representative = sample_process(200, "firefox");
        let before = representative.clone();
        let view = process_row_values(Some(&others), &representative, 1, false, 0, true, (0, 0));

        assert!(
            view.is_group,
            "Others activates via ToggleAppGroup like a group"
        );
        assert!(view.is_others);
        assert_eq!(view.group_key.as_deref(), Some("\0others"));
        assert_eq!(view.name, "その他 4 アプリ");
        assert_eq!(view.command, "クリックで展開");
        assert_eq!(view.process_count, 4);
        assert!(view.command_emphasis, "the expand hint stands out");
        assert!(
            view.has_children,
            "Others always offers the expand affordance"
        );
        assert_eq!(view.cpu_percent, others.cpu_percent);
        assert_eq!(view.memory_bytes, others.memory_bytes);
        assert_eq!(view.swap_bytes, others.swap_bytes);
        assert_eq!(view.virtual_memory_bytes, others.virtual_memory_bytes);
        // No representative process identity leaks into an aggregate row.
        assert_eq!(view.pid, "—");
        assert_eq!(view.user, "—");
        assert_eq!(view.status_text, "—");
        // Display-only construction must not mutate the snapshot (export contract).
        assert_eq!(representative, before);
    }

    #[test]
    fn grouped_row_shows_totals_and_fixed_non_aggregatable_columns() {
        let group = sample_group();
        let representative = sample_process(100, "firefox");
        let view = process_row_values(Some(&group), &representative, 1, false, 0, true, (0, 0));

        assert!(view.is_group);
        assert_eq!(view.group_key.as_deref(), Some("firefox"));
        assert_eq!(view.name, "firefox");
        assert_eq!(view.command, "3 プロセス");
        assert_eq!(view.cpu_percent, group.cpu_percent);
        assert_eq!(view.memory_bytes, group.memory_bytes);
        assert_eq!(view.swap_bytes, group.swap_bytes);
        assert_eq!(view.virtual_memory_bytes, group.virtual_memory_bytes);
        // レート列もグループ合計を表示し、代表プロセスの値を使わない (C2-NATIVEIO)。
        assert_eq!(view.read_rate, group.read_rate);
        assert_eq!(view.write_rate, group.write_rate);
        // The representative's single-process numbers never stand in for the sum.
        assert_ne!(view.cpu_percent, representative.cpu_percent);
        assert_ne!(view.memory_bytes, representative.memory_bytes);
        assert_ne!(view.swap_bytes, representative.swap_bytes);
        assert_ne!(
            view.virtual_memory_bytes,
            representative.virtual_memory_bytes
        );
        // No single member's identity reaches a group column.
        assert_eq!(view.pid, "—");
        assert_eq!(view.user, "—");
        assert_eq!(view.status_text, "—");
        assert_eq!(view.threads, "—");
        assert!(!view.command.contains("--flag"));
        assert!(!view.user.contains("alice"));
        assert_eq!(view.status, ProcessStatus::Unknown);
    }

    #[test]
    fn flat_tree_and_expanded_member_rows_keep_snapshot_values() {
        let process = sample_process(42, "emacs");
        let flat = process_row_values(None, &process, 1, true, 0, false, (0, 0));
        let tree = process_row_values(None, &process, 1, false, 1, true, (0, 0));
        for view in [&flat, &tree] {
            assert!(!view.is_group);
            assert_eq!(view.group_key, None);
            assert_eq!(view.name, process.name);
            assert_eq!(view.command, process.command);
            assert_eq!(view.cpu_percent, process.cpu_percent);
            assert_eq!(view.memory_bytes, process.memory_bytes);
            assert_eq!(view.swap_bytes, process.swap_bytes);
            assert_eq!(view.virtual_memory_bytes, process.virtual_memory_bytes);
            assert_eq!(view.pid, "42");
            assert_eq!(view.user, "alice");
            assert_eq!(view.status_text, "待機");
            assert_eq!(view.threads, "7");
            assert_eq!(view.status, process.status);
        }
        assert!(flat.selected);
        assert_eq!(tree.depth, 1);
        assert!(tree.has_children);

        // An expanded member has `kind = Process`: even when a group row is
        // supplied it must fall back to the snapshot, never to group totals.
        let member = AppGroupRow {
            kind: AppRowKind::Process,
            key: "firefox".to_string(),
            label: process.name.clone(),
            index: 7,
            process_key: process.key,
            member_keys: Vec::new(),
            depth: 1,
            has_children: false,
            expanded: false,
            cpu_percent: 99.0,
            memory_bytes: 9_999,
            swap_bytes: 4_999,
            virtual_memory_bytes: 19_998,
            read_rate: 99_000,
            write_rate: 88_000,
            process_count: 1,
        };
        let view = process_row_values(Some(&member), &process, 1, false, 1, false, (12_000, 3_400));
        assert_eq!(view.read_rate, 12_000);
        assert_eq!(view.write_rate, 3_400);
        assert!(!view.is_group);
        assert_eq!(view.group_key, None);
        assert_eq!(view.cpu_percent, process.cpu_percent);
        assert_eq!(view.memory_bytes, process.memory_bytes);
        assert_eq!(view.command, process.command);
        assert_eq!(view.pid, "42");
    }

    #[test]
    fn app_lookup_key_rejects_the_others_nul_key_and_unsafe_input() {
        assert_eq!(app_lookup_key("firefox").as_deref(), Some("firefox"));
        assert_eq!(app_lookup_key("  Firefox  ").as_deref(), Some("Firefox"));
        // The reserved Others bucket must never reach a .desktop search.
        assert_eq!(app_lookup_key("\0others"), None);
        assert_eq!(app_lookup_key("firefox\nName=evil"), None);
        assert_eq!(app_lookup_key(""), None);
        assert_eq!(app_lookup_key(&"a".repeat(129)), None);
    }

    #[test]
    fn display_name_sanitisation_drops_controls_and_caps_length() {
        assert_eq!(
            sanitize_app_display_name("Google  Chrome\nExtra").as_deref(),
            Some("Google Chrome Extra")
        );
        assert_eq!(sanitize_app_display_name(" \t\n "), None);
        let long = sanitize_app_display_name(&"x".repeat(200)).expect("long name");
        assert_eq!(long.chars().count(), MAX_APP_DISPLAY_NAME_CHARS);
    }

    #[test]
    fn default_table_shows_swap_between_memory_and_virtual_memory() {
        let compact = table_columns(false);
        assert_eq!(compact.len(), 7);
        assert_eq!(compact[0].0, "名前");
        assert_eq!(compact[2].0, "メモリ");
        assert_eq!(compact[3].0, "スワップ");
        assert_eq!(compact[3].1, Some(SortKey::Swap));
        assert_eq!(compact[4].0, "仮想メモリ");
        assert_eq!(compact[4].1, Some(SortKey::VirtualMemory));
        assert_eq!(compact[5].0, "読み込み");
        assert_eq!(compact[5].1, None);
        assert_eq!(compact[6].0, "書き込み");
        assert_eq!(compact[6].1, None);
        let verbose = table_columns(true);
        assert_eq!(verbose.len(), 11);
        assert_eq!(verbose[3].0, "スワップ");
        assert_eq!(verbose[4].0, "仮想メモリ");
        assert_eq!(verbose[5].0, "読み込み");
        assert_eq!(verbose[6].0, "書き込み");
        assert_eq!(verbose[7].0, "PID");
        assert_eq!(verbose[10].0, "スレッド");
    }

    #[test]
    fn icon_key_is_shared_by_group_and_process_but_never_by_others() {
        let representative = sample_process(100, "firefox");
        let group = process_row_values(
            Some(&sample_group()),
            &representative,
            1,
            false,
            0,
            true,
            (0, 0),
        );
        assert_eq!(group.icon_key.as_deref(), Some("firefox"));
        let others = process_row_values(
            Some(&sample_others(4)),
            &representative,
            1,
            false,
            0,
            true,
            (0, 0),
        );
        assert_eq!(others.icon_key, None, "NUL bucket must not resolve an icon");
        let flat = process_row_values(None, &representative, 1, false, 0, false, (0, 0));
        assert!(
            flat.icon_key.is_some() && flat.group_key.is_none(),
            "a process row gets an icon key without changing activation"
        );
    }

    #[test]
    fn native_nav_and_verbose_columns_are_wired_without_contract_changes() {
        let source = include_str!("app.rs");
        let render = source
            .split("fn render(&mut self")
            .nth(1)
            .expect("render must exist")
            .split("fn signal_enabled(")
            .next()
            .expect("render slice must end");
        assert!(
            source.contains("Role::Navigation"),
            "left nav must be an AccessKit landmark"
        );
        assert!(render.contains("left_nav(cx)"));
        assert!(
            render.contains("NavSection::Overview"),
            "概要 must switch panes"
        );
        assert!(
            render.contains(".flex_row()"),
            "nav sits left of the content"
        );
        let row = source
            .split("fn process_row(")
            .nth(1)
            .expect("process_row must exist")
            .split("fn details_panel(")
            .next()
            .expect("row slice must end");
        assert!(row.contains("resolve_display_name("));
        assert!(row.contains("sanitize_app_display_name("));
        assert!(row.contains("if self.verbose_columns"));
        assert!(
            row.contains("format::format_bytes(swap_bytes)"),
            "the スワップ cell must render the group/process swap value"
        );
        assert!(
            row.contains("format::format_bytes(virtual_memory)"),
            "the 仮想メモリ cell must render the group/process VM value"
        );
        assert!(
            row.contains("format::format_rate(read_rate)"),
            "the 読み込み cell must render a B/s rate"
        );
        assert!(
            row.contains("format::format_rate(write_rate)"),
            "the 書き込み cell must render a B/s rate"
        );
        let overview = source
            .split("let network_card = card(")
            .nth(1)
            .expect("network card must exist")
            .split("let disk_rows")
            .next()
            .expect("overview slice must end");
        assert!(
            overview.contains("プローブ取得の代理"),
            "network card must label the bandwidth proxy explicitly"
        );
        let table = source
            .split("fn main_area(")
            .nth(1)
            .expect("main_area must exist")
            .split("fn status_bar(")
            .next()
            .expect("table slice must end");
        assert!(table.contains("aria_column_count(table_columns(self.verbose_columns).len())"));
        let settings = source
            .split("fn settings_overlay(")
            .nth(1)
            .expect("settings must exist")
            .split("impl EntityInputHandler")
            .next()
            .expect("settings slice must end");
        assert!(
            settings.contains("settings-columns"),
            "columns must be re-showable"
        );
    }

    #[test]
    fn group_cpu_is_normalised_by_logical_core_count() {
        // The canonical example: a 471.1% sum on 12 cores reads as 39.3%.
        assert!((normalised_group_cpu(471.1, 12) - 39.258_33).abs() < 0.001);
        // 150 / 2 = 75.
        assert!((normalised_group_cpu(150.0, 2) - 75.0).abs() < f32::EPSILON);
        // A core_count of 0 passes the raw value through (0-division guard).
        assert!((normalised_group_cpu(150.0, 0) - 150.0).abs() < f32::EPSILON);
        // Non-finite and negative totals become 0.
        assert_eq!(normalised_group_cpu(f32::NAN, 4), 0.0);
        assert_eq!(normalised_group_cpu(f32::INFINITY, 4), 0.0);
        assert_eq!(normalised_group_cpu(-5.0, 4), 0.0);
        // Above-100 results are clamped.
        assert_eq!(normalised_group_cpu(400.0, 2), 100.0);
    }

    #[test]
    fn grouped_rows_use_normalised_cpu_while_process_rows_do_not() {
        let representative = sample_process(100, "firefox");
        let mut group = sample_group();
        group.cpu_percent = 150.0;

        // Group row: divided by 2 cores -> 75.0.
        let view = process_row_values(Some(&group), &representative, 2, false, 0, true, (0, 0));
        assert!(view.is_group);
        assert!((view.cpu_percent - 75.0).abs() < f32::EPSILON);

        // Others row: same rule applies.
        let mut others = sample_others(4);
        others.cpu_percent = 150.0;
        let view = process_row_values(Some(&others), &representative, 2, false, 0, true, (0, 0));
        assert!(view.is_others);
        assert!((view.cpu_percent - 75.0).abs() < f32::EPSILON);

        // Process row: the raw snapshot value is untouched even when a group
        // row with a large total is supplied alongside it.
        let member = AppGroupRow {
            kind: AppRowKind::Process,
            ..group.clone()
        };
        let view = process_row_values(Some(&member), &representative, 2, false, 1, false, (0, 0));
        assert!(!view.is_group);
        assert_eq!(view.cpu_percent, representative.cpu_percent);
    }

    #[test]
    fn group_accessible_name_states_totals_without_a_member_identity() {
        let label = a11y_group_row_label(
            "firefox",
            12.5,
            3 * 1_024 * 1_024,
            6 * 1_024 * 1_024,
            12 * 1_024 * 1_024,
            3,
            true,
            false,
        );
        assert!(label.contains("仮想メモリ合計 12.0 MiB"), "{label}");
        assert!(label.contains("スワップ合計 6.0 MiB"), "{label}");
        assert!(
            label.starts_with("アプリ firefox、3 プロセス、CPU 合計 12.5%"),
            "{label}"
        );
        assert!(label.contains("メモリ合計 3.0 MiB"), "{label}");
        assert!(label.ends_with("、選択中"), "{label}");
        assert!(!label.contains("PID"), "{label}");
        assert!(!label.contains("--flag"), "{label}");
    }

    #[test]
    fn others_accessible_name_includes_app_count_from_process_count() {
        let label = a11y_group_row_label(
            "others",
            20.0,
            4 * 1_024 * 1_024,
            8 * 1_024 * 1_024,
            16 * 1_024 * 1_024,
            4,
            true,
            true,
        );
        assert!(label.starts_with("その他 4 アプリ"), "{label}");
        assert!(label.contains("CPU 合計 20.0%"), "{label}");
        assert!(label.contains("メモリ合計 4.0 MiB"), "{label}");
        assert!(label.contains("スワップ合計 8.0 MiB"), "{label}");
        assert!(label.ends_with("、選択中"), "{label}");
        assert!(!label.contains("PID"), "{label}");
        assert!(!label.contains("--flag"), "{label}");
    }

    #[test]
    fn focused_row_owns_enter_space_without_breaking_global_key_contracts() {
        assert!(is_row_activation("enter", plain(), false));
        assert!(is_row_activation("space", plain(), false));
        assert!(!is_row_activation("enter", plain(), true));
        assert!(!is_row_activation("space", ctrl(), false));
        assert!(!is_row_activation("space", cmd(), false));
        // Outside a focused row the old keys still mean exactly what they did.
        assert_eq!(
            key_action("space", plain(), false),
            Some(KeyAction::TogglePaused)
        );
        assert_eq!(
            key_action("down", plain(), false),
            Some(KeyAction::SelectRelative(1))
        );
        assert_eq!(dialog_command("enter", plain()), Some(Command::CancelKill));
    }

    #[test]
    fn help_advertises_group_expansion_and_keeps_existing_shortcuts() {
        let shortcuts = help_shortcuts();
        assert!(
            shortcuts.iter().any(|(key, description)| {
                key.contains("Enter") && description.contains("グループ展開/折りたたみ")
            }),
            "help must document group expansion: {shortcuts:?}"
        );
        assert!(shortcuts
            .iter()
            .any(|(key, description)| *key == "Space" && description.contains("一時停止")));
        assert!(shortcuts
            .iter()
            .any(|(key, description)| *key == "Enter" && description.contains("キャンセル")));
        assert!(shortcuts
            .iter()
            .any(|(key, _description)| *key == "Ctrl/Cmd+Enter"));
    }

    #[test]
    fn process_row_wires_group_activation_and_accesskit_semantics() {
        let source = include_str!("app.rs");
        let row = source
            .split("fn process_row(")
            .nth(1)
            .expect("process_row must exist")
            .split("fn details_panel(")
            .next()
            .expect("process_row slice must end at details_panel");
        assert!(row.contains(concat!("Command::Toggle", "AppGroup(group_key)")));
        assert!(row.contains(concat!("app_group_display_", "rows()")));
        assert!(row.contains(concat!("AppRowKind::", "Group")));
        assert!(row.contains("process_row_values("));
        assert!(row.contains("group,"));
        assert!(row.contains(concat!(".aria_label(", "aria_label)")));
        assert!(row.contains(concat!(".aria_expanded(", "expanded)")));
        assert!(row.contains(concat!(".track_focus(&", "row_focus)")));
        assert!(row.contains(concat!(".aria_keyshortcuts(", "\"Enter, Space\")")));
        // Tree nodes keep their original select + toggle behaviour.
        assert!(row.contains(concat!("Command::Toggle", "TreeNode(key)")));
    }

    #[test]
    fn section_header_values_carry_totals_but_ignore_the_representative_process() {
        let representative = sample_process(100, "firefox");
        let header = AppGroupRow {
            kind: AppRowKind::SectionHeader,
            key: tm_viewmodel::APPS_SECTION_KEY.to_string(),
            label: tm_viewmodel::APPS_SECTION_LABEL.to_string(),
            index: 0,
            process_key: ProcessKey::new(u32::MAX, u64::MAX),
            member_keys: Vec::new(),
            depth: 0,
            has_children: false,
            expanded: false,
            // Section totals supplied by the view model (C1-TOTALS).
            cpu_percent: 99.0,
            memory_bytes: 999,
            swap_bytes: 777,
            virtual_memory_bytes: 1_998,
            read_rate: 5_000,
            write_rate: 6_000,
            process_count: 42,
        };
        let view = process_row_values(Some(&header), &representative, 1, true, 0, true, (0, 0));
        assert!(view.is_section_header);
        assert!(!view.is_group);
        assert!(!view.is_others);
        assert_eq!(view.group_key, None);
        assert_eq!(view.icon_key, None);
        assert_eq!(view.name, tm_viewmodel::APPS_SECTION_LABEL);
        assert_eq!(view.command, "");
        assert_eq!(view.pid, "—");
        assert_eq!(view.cpu_percent, header.cpu_percent);
        assert_eq!(view.memory_bytes, header.memory_bytes);
        assert_eq!(view.swap_bytes, header.swap_bytes);
        assert_eq!(view.virtual_memory_bytes, header.virtual_memory_bytes);
        assert_eq!(view.read_rate, header.read_rate);
        assert_eq!(view.write_rate, header.write_rate);
        assert_eq!(view.process_count, header.process_count);
        assert!(!view.selected, "a heading can never be selected");
        assert!(!view.has_children);

        // The accessible name reads those same totals and never the
        // representative process's identity.
        let label = a11y_section_header_label(
            &view.name,
            view.cpu_percent,
            view.memory_bytes,
            view.swap_bytes,
            view.virtual_memory_bytes,
            view.process_count,
        );
        assert!(label.starts_with(tm_viewmodel::APPS_SECTION_LABEL));
        assert!(label.contains("42 プロセス"));
        assert!(label.contains(&format::format_bytes(header.memory_bytes)));
        assert!(label.contains(&format::format_bytes(header.swap_bytes)));
        assert!(label.contains(&format::format_bytes(header.virtual_memory_bytes)));
        assert!(label.contains(&format::format_cpu_percent(header.cpu_percent)));
        assert!(!label.contains(&format!("PID {}", representative.key.pid)));
    }

    #[test]
    fn bottom_pinned_scroll_targets_the_others_row_only_when_at_the_end() {
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        let mut snapshot = tm_core::demo::demo_snapshot(0);
        // The stock demo has only one-process apps, so add a second firefox to
        // keep a real group beside the folded singles (Others needs both).
        snapshot.processes.push(ProcessSnapshot {
            key: ProcessKey::new(999, 1),
            name: "firefox".into(),
            command: "/usr/lib/firefox/firefox --new-window".into(),
            cpu_percent: 1.0,
            memory_bytes: 10,
            ..ProcessSnapshot::default()
        });
        dashboard.ingest(snapshot);
        // No injected classification: one trailing Others row closes the list.
        let rows = dashboard.app_group_display_rows();
        let others = rows
            .iter()
            .rposition(|row| row.key == OTHERS_APP_GROUP_KEY)
            .expect("others row");
        assert_eq!(others + 1, rows.len());
        assert_eq!(bottom_pinned_row_index(&rows, false), None);
        assert_eq!(bottom_pinned_row_index(&rows, true), Some(others));

        // More rows in a later sample shift the bucket down; the pure helper
        // follows the new index, so scrolling there keeps it on screen.
        let mut next = tm_core::demo::demo_snapshot(0);
        next.processes.push(ProcessSnapshot {
            key: ProcessKey::new(999, 1),
            name: "firefox".into(),
            command: "/usr/lib/firefox/firefox --new-window".into(),
            cpu_percent: 1.0,
            memory_bytes: 10,
            ..ProcessSnapshot::default()
        });
        // A second multi-process app adds a real display row (extra single
        // processes would only enlarge the already-folded Others bucket).
        next.processes.extend((0..2).map(|index| ProcessSnapshot {
            key: ProcessKey::new(500 + index, 9),
            name: "chrome".into(),
            command: "/usr/bin/chrome --new-window".into(),
            cpu_percent: 1.0,
            memory_bytes: 10,
            ..ProcessSnapshot::default()
        }));
        dashboard.ingest(next);
        let grown = dashboard.app_group_display_rows();
        assert!(grown.len() > rows.len());
        let grown_others = grown
            .iter()
            .rposition(|row| row.key == OTHERS_APP_GROUP_KEY)
            .expect("others row after growth");
        assert!(grown_others > others);
        assert_eq!(bottom_pinned_row_index(&grown, true), Some(grown_others));
        assert_eq!(bottom_pinned_row_index(&grown, false), None);
        assert_eq!(bottom_pinned_row_index(&[], true), None);
    }

    #[test]
    fn native_sections_render_headings_without_focus_or_click() {
        let source = include_str!("app.rs");
        let row = source
            .split("fn process_row(")
            .nth(1)
            .expect("process_row must exist")
            .split("fn details_panel(")
            .next()
            .expect("process_row slice must end at details_panel");
        assert!(row.contains("app_group_display_rows()"));
        assert!(row.contains("AppRowKind::SectionHeader"));
        assert!(row.contains("Role::RowHeader"));
        assert!(row.contains("is_section_header"));
        // The heading branch excludes focus, aria state and on_click.
        assert!(row.contains(".when(!is_section_header, |this| {"));
        let keys = source
            .split("fn on_key_down(")
            .nth(1)
            .expect("on_key_down must exist")
            .split("fn render(")
            .next()
            .expect("on_key_down slice must end");
        assert!(keys.contains("is_focusable_display_row"));
        assert!(keys.contains("row_to_display_index"));

        let shell = source
            .split("fn sync_app_keys(&mut self)")
            .nth(1)
            .expect("sync_app_keys must exist")
            .split("fn start_timer(")
            .next()
            .expect("sync_app_keys slice must end");
        assert!(shell.contains("tm_core::model::group_by_app"));
        assert!(shell.contains("resolve_display_name("));
        assert!(shell.contains("app_lookup_key("));
        assert!(shell.contains("set_app_keys(app_keys)"));
    }

    #[test]
    fn process_row_styles_multi_process_count_and_wires_others() {
        let source = include_str!("app.rs");
        let row = source
            .split("fn process_row(")
            .nth(1)
            .expect("process_row must exist")
            .split("fn details_panel(")
            .next()
            .expect("process_row slice must end at details_panel");
        // Both aggregate kinds reach process_row_values, so Others also gets
        // the totals, the reserved toggle key and the expand affordance.
        assert!(row.contains(concat!("AppRowKind::", "Others")));
        assert!(row.contains("process_row_values("));
        assert!(row.contains("group,"));
        // Emphasis is data-driven and applies both weight and accent colour.
        assert!(row.contains("command_emphasis"));
        assert!(row.contains("FontWeight::BOLD"));
        assert!(row.contains(".text_color(rgb(if command_emphasis {"));
        assert!(row.contains("palette().blue"));
        // Accessible name and expansion state distinguish the Others row;
        // it never borrows an application icon.
        assert!(row.contains("a11y_group_row_label("));
        assert!(row.contains("virtual_memory,"));
        assert!(row.contains(".when(has_children || is_others, |this| {"));
        assert!(row.contains("this.aria_expanded(expanded)"));
        assert!(row.contains("let app_icon = if is_others {"));
    }

    #[test]
    fn group_row_icon_is_optional_decorative_and_keeps_a11y_label() {
        // GPUI's element internals are private here, so lock the wiring at the
        // source level alongside the existing row-semantics test.
        let source = include_str!("app.rs");
        let row = source
            .split("fn process_row(")
            .nth(1)
            .expect("process_row must exist")
            .split("fn details_panel(")
            .next()
            .expect("process_row slice must end at details_panel");
        assert!(row.contains(".as_deref()"));
        assert!(row.contains("img(path)"));
        assert!(row.contains(".w(px(16.0))"));
        assert!(row.contains(".h(px(16.0))"));
        assert!(row.contains(".with_fallback("));
        assert!(row.contains("status_dot(dot_color)"));
        assert!(row.contains("a11y_group_row_label("));
    }

    #[test]
    fn toggle_app_group_command_expands_and_collapses_group_members() {
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        let mut snapshot = tm_core::demo::demo_snapshot(0);
        assert!(
            snapshot.processes.len() >= 2,
            "demo snapshot needs two processes"
        );
        // Group keys now derive from the executable in `command`, so copy
        // both the display name and the command to form a real multi-member
        // app group (R1-GROUPKEY).
        let first = snapshot.processes[0].clone();
        snapshot.processes[1].name = first.name.clone();
        snapshot.processes[1].command = first.command.clone();
        dashboard.ingest(snapshot);

        let group = dashboard
            .app_group_rows()
            .into_iter()
            .find(|row| row.kind == AppRowKind::Group && row.has_children)
            .expect("a multi-member group in demo data");
        let key = group.key.clone();
        let collapsed_count = dashboard.app_group_rows().len();
        dashboard.apply(Command::ToggleAppGroup(key.clone()));
        assert!(dashboard.is_app_group_expanded(&key));
        assert!(
            dashboard.app_group_rows().len() > collapsed_count,
            "expanding must reveal member rows"
        );
        dashboard.apply(Command::ToggleAppGroup(key.clone()));
        assert!(!dashboard.is_app_group_expanded(&key));
        assert_eq!(dashboard.app_group_rows().len(), collapsed_count);
    }

    #[test]
    fn grouped_display_does_not_change_the_export_twelve_column_contract() {
        use tm_core::redact::RedactionIdentifiers;

        let mut snapshot = tm_core::SystemSnapshot::default();
        for pid in [10, 20, 30] {
            snapshot.processes.push(ProcessSnapshot {
                key: ProcessKey::new(pid, 1),
                name: "firefox".to_string(),
                ..ProcessSnapshot::default()
            });
        }
        let before = snapshot.processes.clone();
        let group = sample_group();
        // Building an aggregate display row only borrows the snapshot.
        let _ = process_row_values(
            Some(&group),
            &snapshot.processes[0],
            1,
            false,
            0,
            true,
            (0, 0),
        );
        assert_eq!(snapshot.processes, before);

        let ids = RedactionIdentifiers {
            home: "<home>",
            user: "<user>",
            hostname: "<host>",
        };
        let csv = tm_core::export::snapshot_to_csv(&snapshot, &ids);
        for line in csv.lines() {
            assert_eq!(line.matches(',').count(), 11, "12 columns: {line}");
        }
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn real_xdg_icons_resolve_for_firefox_and_chrome() {
        // Runtime proof against the live host: the group-key → .desktop → PNG
        // chain must produce a real file, otherwise the UI silently falls back
        // to the status dot (which the user reported as "no icon").
        let mut resolver = tm_core::icon::AppIconResolver::new(
            tm_core::icon::icon_search_env(
                std::env::var("HOME").ok().as_deref(),
                std::env::var("XDG_DATA_HOME").ok().as_deref(),
                std::env::var("XDG_DATA_DIRS").ok().as_deref(),
                &[],
            ),
            crate::app::NativeIconFs,
        );
        for key in ["firefox", "chrome"] {
            let path = resolver.resolve(key);
            assert!(path.is_some(), "no icon resolved for {key}");
            let path = path.expect("icon path");
            assert!(path.is_file(), "resolved path is not a file: {path:?}");
            assert_eq!(
                path.extension()
                    .and_then(|v| v.to_str())
                    .map(|v| v.eq_ignore_ascii_case("png")),
                Some(true),
                "expected a PNG icon, got {path:?}"
            );
        }
    }
}
