//! Shared presentation model and state types for the native shell.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tm_core::{SystemProbe, Timestamp};
use tm_viewmodel::{Command, Dashboard};

use crate::settings::Settings;
use crate::theme::palette;

pub(super) const COL_CPU: f32 = 76.0;
pub(super) const COL_MEMORY: f32 = 96.0;
pub(super) const COL_PID: f32 = 64.0;
pub(super) const COL_USER: f32 = 104.0;
pub(super) const COL_STATUS: f32 = 78.0;
pub(super) const COL_THREADS: f32 = 64.0;
pub(super) const DETAILS_WIDTH: f32 = 320.0;
pub(super) const MIN_DETAILS_WIDTH: f32 = 240.0;
pub(super) const CONTEXT_MENU_WIDTH: f32 = 216.0;
pub(super) const CONTEXT_MENU_MARGIN: f32 = 8.0;
/// Overview card height aligned with the web shell (260 px) so the system card
/// accommodates host, uptime, process count, 2 disks and up to 3 temperature
/// sensors without overflowing into the toolbar.
pub(super) const OVERVIEW_CARD_HEIGHT: f32 = 260.0;
/// Viewport width below which overview cards wrap into a 2x2 grid and the
/// filter box / details panel narrow to avoid horizontal clipping.
pub(super) const NARROW_LAYOUT_WIDTH: f32 = 960.0;
pub(super) const FILTER_BOX_WIDTH: f32 = 300.0;
pub(super) const NARROW_FILTER_BOX_WIDTH: f32 = 200.0;
pub(super) const SIDEBAR_WIDTH_EXPANDED: f32 = 176.0;
pub(super) const SIDEBAR_WIDTH_COLLAPSED: f32 = 52.0;
pub(super) const DISK_IO_HISTORY_CAP: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ResponsiveLayout {
    pub(super) overview_columns: usize,
    pub(super) filter_box_width: f32,
    pub(super) details_width: f32,
}

pub(super) fn responsive_layout(viewport_width: f32) -> ResponsiveLayout {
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
pub(super) fn power_summary_text(snapshot: Option<&tm_core::SystemSnapshot>) -> String {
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
pub(super) fn cgroup_group_text(label: &str, members: usize) -> String {
    format!("{label} — {members} 件")
}

pub(super) type SharedProbe = Arc<Mutex<Option<Box<dyn SystemProbe>>>>;

/// Startup decision for the native shell (R3-S02B).
///
/// This is the window-side counterpart of the `main.rs` preflight. Both use
/// `tm_core::demo::choose_backend` and `tm_core::demo::probe_failure_message`,
/// so the policy and the wording stay identical across every entry point:
/// `--demo` is the *only* route to synthetic data, and a failed native probe is
/// an explicit error rather than an implicit switch to demo data (R3-S02).
///
/// A failed startup deliberately carries no probe: [`super::TaskManagerApp`] keeps an
/// empty `SharedProbe`, shows the shared failure message as a persistent status
/// and never displays the DEMO badge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BackendInit<P> {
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
    pub(super) fn resolve(
        demo: bool,
        native: impl FnOnce() -> Result<P, tm_core::ProbeError>,
    ) -> Self {
        match tm_core::demo::choose_backend(demo, native) {
            Ok(tm_core::demo::BackendChoice::Demo) => Self::Demo,
            Ok(tm_core::demo::BackendChoice::Native(probe)) => Self::Native(probe),
            Err(error) => Self::Failed(tm_core::demo::probe_failure_message(&error)),
        }
    }

    /// Persistent startup status to surface in the status bar.
    pub(super) fn startup_status(&self) -> Option<&str> {
        match self {
            Self::Demo | Self::Native(_) => None,
            Self::Failed(message) => Some(message.as_str()),
        }
    }

    /// Whether the DEMO badge and synthetic data are justified.
    pub(super) fn is_demo(&self) -> bool {
        matches!(self, Self::Demo)
    }
}

/// Small snapshot of the values the overview and status bar render.
///
/// Cloning these values instead of the whole process list keeps `render` cheap:
/// process rows are built lazily by the virtual list from the live snapshot.
pub(super) struct Summary {
    pub(super) cpu_total: f32,
    pub(super) cores: Vec<f32>,
    pub(super) load: [f32; 3],
    pub(super) uptime_secs: u64,
    pub(super) frequency_mhz: Option<u64>,
    pub(super) mem_used: u64,
    pub(super) mem_total: u64,
    pub(super) mem_percent: f32,
    pub(super) swap_used: u64,
    pub(super) swap_total: u64,
    pub(super) swap_percent: f32,
    pub(super) rx_rate: u64,
    pub(super) tx_rate: u64,
    pub(super) disk_read_rate: u64,
    pub(super) disk_write_rate: u64,
    pub(super) process_count: usize,
    pub(super) visible_count: usize,
    pub(super) hostname: String,
    pub(super) kernel: String,
    pub(super) sampled_at: Option<Timestamp>,
    pub(super) paused: bool,
    pub(super) interval_ms: u64,
    pub(super) disks: Vec<DiskRow>,
    pub(super) gpus: Vec<tm_core::GpuSnapshot>,
    pub(super) cpu_history: Vec<f32>,
    pub(super) mem_history: Vec<f32>,
    pub(super) rx_history: Vec<f32>,
    pub(super) tx_history: Vec<f32>,
}

pub(super) struct DiskRow {
    pub(super) mount: String,
    pub(super) percent: f32,
    pub(super) used_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) available_bytes: u64,
    pub(super) read_rate: u64,
    pub(super) write_rate: u64,
}

/// Primary navigation sections displayed in the collapsible left sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NavSection {
    Processes,
    Performance,
    Storage,
    Network,
}

impl NavSection {
    pub(super) const ALL: [Self; 4] = [
        Self::Processes,
        Self::Performance,
        Self::Storage,
        Self::Network,
    ];

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::Processes => "nav-processes",
            Self::Performance => "nav-performance",
            Self::Storage => "nav-storage",
            Self::Network => "nav-network",
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Processes => "プロセス",
            Self::Performance => "パフォーマンス",
            Self::Storage => "ストレージ",
            Self::Network => "ネットワーク",
        }
    }

    pub(super) const fn badge(self) -> &'static str {
        match self {
            Self::Processes => "P",
            Self::Performance => "G",
            Self::Storage => "S",
            Self::Network => "N",
        }
    }

    pub(super) fn accent(self) -> u32 {
        match self {
            Self::Processes => palette().blue,
            Self::Performance => palette().mauve,
            Self::Storage => palette().green,
            Self::Network => palette().teal,
        }
    }
}

pub(super) struct SummaryCache {
    pub(super) key: (u64, bool),
    pub(super) summary: Arc<Summary>,
}

pub(super) use tm_viewmodel::ChartStyle;

/// Canonical overview card kinds and display order shared by the GPUI renderer
/// and semantic UI snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OverviewCardKind {
    Cpu,
    Memory,
    Gpu,
    System,
    Network,
}

impl OverviewCardKind {
    pub(super) const ORDER: [Self; 5] = [
        Self::Cpu,
        Self::Memory,
        Self::Gpu,
        Self::System,
        Self::Network,
    ];

    #[cfg(test)]
    pub(super) const fn title(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Memory => "メモリ",
            Self::Gpu => "GPU",
            Self::System => "システム",
            Self::Network => "ネットワーク",
        }
    }
}

/// Aggregated resource totals for a process group (Applications or Background).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct GroupTotals {
    pub(super) count: usize,
    pub(super) cpu_percent: f32,
    pub(super) memory_bytes: u64,
    pub(super) threads: u32,
}

impl GroupTotals {
    pub(super) fn add_process(
        &mut self,
        cpu_percent: f32,
        memory_bytes: u64,
        threads: Option<u32>,
    ) {
        self.count += 1;
        if cpu_percent.is_finite() && cpu_percent > 0.0 {
            self.cpu_percent += cpu_percent;
        }
        self.memory_bytes = self.memory_bytes.saturating_add(memory_bytes);
        self.threads = self.threads.saturating_add(threads.unwrap_or(0));
    }
}

/// Top-level process group rendered when grouping by type is enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ProcessGroup {
    Applications,
    Background,
}

impl ProcessGroup {
    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::Applications => "group-applications",
            Self::Background => "group-background",
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Applications => "アプリケーション",
            Self::Background => "バックグラウンド プロセス",
        }
    }
}

/// Row rendered inside the virtualised process table.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum DisplayRow {
    GroupHeader {
        group: ProcessGroup,
        totals: GroupTotals,
        collapsed: bool,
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
pub(super) struct SettingsSnapshot {
    pub(super) theme: tm_viewmodel::Theme,
    pub(super) interval: Duration,
    pub(super) details_visible: bool,
    pub(super) tree_view: bool,
    pub(super) show_app_icons: bool,
    pub(super) group_by_type: bool,
    pub(super) chart_style: ChartStyle,
}

impl SettingsSnapshot {
    pub(super) fn defaults() -> Self {
        let defaults = Settings::default();
        Self {
            theme: defaults.theme,
            interval: Duration::from_millis(defaults.interval_ms),
            details_visible: defaults.details_visible,
            tree_view: defaults.tree_view,
            show_app_icons: defaults.show_app_icons,
            group_by_type: defaults.group_by_type,
            chart_style: defaults.chart_style,
        }
    }

    pub(super) fn capture(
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
    pub(super) fn apply_to_dashboard(&self, dashboard: &mut Dashboard) -> tm_viewmodel::Theme {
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
