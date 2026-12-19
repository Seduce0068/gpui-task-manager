use std::collections::HashSet;
use std::time::Duration;

use tm_core::format;
use tm_core::{
    Filter, MetricHistory, PlatformInfo, ProcessKey, RingBuffer, SortSpec, SystemSnapshot,
    Timestamp, WindowVisibility,
};

use crate::trend::{percent_trend, unknown_trend};
use crate::{
    filter_preset, trend_delta, Command, Effect, FilterPresetId, PendingKill, StatusMessage,
    TrendDelta, TrendUnit, HISTORY_CAPACITY, MAX_REFRESH_INTERVAL, MIN_REFRESH_INTERVAL,
};

mod ingest;
mod signals;
mod view;

/// Presentation state for one dashboard window.
pub struct Dashboard {
    platform: PlatformInfo,
    snapshot: Option<SystemSnapshot>,
    visible: Vec<usize>,
    visible_depths: Vec<usize>,
    visible_has_children: Vec<bool>,
    tree_view: bool,
    collapsed: HashSet<ProcessKey>,
    history: MetricHistory,
    sort: SortSpec,
    filter: Filter,
    active_preset: Option<FilterPresetId>,
    selected: Option<ProcessKey>,
    selection_hint: usize,
    /// CPU history of the currently selected process (R1-I08).
    ///
    /// Only one series is retained: it is bounded by [`HISTORY_CAPACITY`], reset
    /// whenever the selection changes, and never persisted. Swapping to another
    /// process starts a fresh series rather than attributing old samples to it.
    selected_cpu_history: RingBuffer<f32>,
    /// Process identity the retained series belongs to.
    selected_cpu_history_key: Option<ProcessKey>,
    details_visible: bool,
    paused: bool,
    interval: Duration,
    /// Window visibility reported by the shell (R2-PLATFORM-02).
    ///
    /// Defaults to visible so existing shells keep their cadence; the native
    /// probe mirrors this state for the plan embedded in its snapshots.
    window_visibility: WindowVisibility,
    pending_kill: Option<PendingKill>,
    status: Option<StatusMessage>,
    last_network: Option<(u64, u64)>,
    /// Physical interface names whose counters contributed to `last_network`.
    ///
    /// Cumulative totals are only comparable while the set of contributors is
    /// unchanged: a hot-plugged interface brings its own boot-time counter and
    /// would otherwise look like a one-frame traffic spike (WC-IFHOT).
    last_network_interfaces: HashSet<String>,
    /// High-water mark of ingested sample times in the current clock era. A
    /// snapshot older than this is late unless its network counters show it is
    /// newer than the baseline, in which case the mark is rebased onto the new
    /// clock era (WB-CLOCK). Only an accepted snapshot may clear transient
    /// status or become the network baseline.
    last_ingested_at: Option<Timestamp>,
    network_rates: (u64, u64),
    /// Monotonic counter incremented whenever any field projected into a shell
    /// summary/overview changes (snapshot ingestion, visible row count, pause
    /// state, or refresh interval). Shells can key cached summaries on this ID
    /// so pure UI repaints skip redundant allocations and redaction.
    summary_generation: u64,
}

impl Dashboard {
    /// Creates a dashboard for a backend.
    pub fn new(platform: PlatformInfo, interval: Duration) -> Self {
        Self {
            platform,
            snapshot: None,
            visible: Vec::new(),
            visible_depths: Vec::new(),
            visible_has_children: Vec::new(),
            tree_view: false,
            collapsed: HashSet::new(),
            history: MetricHistory::new(HISTORY_CAPACITY),
            sort: SortSpec::default(),
            filter: Filter::default(),
            active_preset: None,
            selected: None,
            selection_hint: 0,
            selected_cpu_history: RingBuffer::new(HISTORY_CAPACITY),
            selected_cpu_history_key: None,
            details_visible: true,
            paused: false,
            interval: clamp_interval(interval),
            window_visibility: WindowVisibility::Visible,
            pending_kill: None,
            status: None,
            last_network: None,
            last_network_interfaces: HashSet::new(),
            last_ingested_at: None,
            network_rates: (0, 0),
            summary_generation: 0,
        }
    }

    /// Backend description.
    pub fn platform_info(&self) -> &PlatformInfo {
        &self.platform
    }

    /// Monotonic generation ID for summary/overview state.
    ///
    /// Advances whenever a snapshot is ingested, the visible row count changes,
    /// the pause state flips, or the refresh interval changes. Pure interaction
    /// updates (selection, details toggle, sort order with unchanged row count)
    /// leave this value unchanged so shells can reuse a cached summary.
    pub fn summary_generation(&self) -> u64 {
        self.summary_generation
    }

    fn bump_summary_generation(&mut self) {
        self.summary_generation = self.summary_generation.wrapping_add(1);
    }

    /// Latest snapshot, if one has been ingested.
    pub fn snapshot(&self) -> Option<&SystemSnapshot> {
        self.snapshot.as_ref()
    }

    /// Chart history.
    pub fn history(&self) -> &MetricHistory {
        &self.history
    }

    /// Active sort spec.
    pub fn sort_spec(&self) -> SortSpec {
        self.sort
    }

    /// Active filter.
    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    /// Free-text filter as typed by the user.
    pub fn filter_text(&self) -> &str {
        &self.filter.text
    }

    /// Preset currently driving the filter, if any (R1-I06).
    ///
    /// Any direct filter edit clears this marker: the table must not claim a
    /// preset is active after the user has changed one of its fields.
    pub fn active_filter_preset(&self) -> Option<FilterPresetId> {
        self.active_preset
    }

    /// Current user-configured refresh interval.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Window visibility reported by the shell (R2-PLATFORM-02).
    pub fn window_visibility(&self) -> WindowVisibility {
        self.window_visibility
    }

    /// Records window visibility so the sampling plan can follow the window.
    ///
    /// Presentation-only: this value is never persisted. The shell must pass
    /// the same value to the native probe so the snapshot's embedded plan
    /// agrees with this state.
    pub fn set_window_visibility(&mut self, visibility: WindowVisibility) {
        self.window_visibility = visibility;
    }

    /// Interval the sampler should actually wait: the configured value raised
    /// to the snapshot's adaptive floor and the window visibility floor (R1-I11).
    ///
    /// While `window_visibility` is [`WindowVisibility::Hidden`], the interval
    /// is raised to at least [`tm_core::BACKGROUND_INTERVAL_MS`] even before a
    /// new probe snapshot arrives (and on browser shells that have no local
    /// probe). While visible and before the first snapshot (or with a legacy
    /// wire snapshot whose `sampling` field defaults to zero), this is exactly
    /// `interval()`.
    pub fn effective_interval(&self) -> Duration {
        let base = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.sampling.effective_interval(self.interval))
            .unwrap_or(self.interval);
        match self.window_visibility {
            WindowVisibility::Visible => base,
            WindowVisibility::Hidden => {
                base.max(Duration::from_millis(tm_core::BACKGROUND_INTERVAL_MS))
            }
        }
    }

    /// Power state of the latest snapshot, if one has been ingested.
    pub fn power(&self) -> Option<&tm_core::PowerSnapshot> {
        self.snapshot.as_ref().map(|snapshot| &snapshot.power)
    }

    /// Adaptive sampling plan of the latest snapshot, if one has been ingested.
    pub fn sampling_plan(&self) -> Option<tm_core::SamplingPlan> {
        self.snapshot.as_ref().map(|snapshot| snapshot.sampling)
    }

    /// Read-only cgroup groups of the latest snapshot (R1-I12).
    pub fn cgroup_groups(&self) -> &[tm_core::CgroupGroup] {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.cgroups.as_slice())
            .unwrap_or_default()
    }

    /// Whether sampling is paused.
    pub fn paused(&self) -> bool {
        self.paused
    }

    /// Whether the details panel is visible.
    pub fn details_visible(&self) -> bool {
        self.details_visible
    }

    /// Whether the process table is shown as a tree.
    pub fn tree_view(&self) -> bool {
        self.tree_view
    }

    /// Signal waiting for confirmation.
    pub fn pending_kill(&self) -> Option<&PendingKill> {
        self.pending_kill.as_ref()
    }

    /// Current status-bar message.
    pub fn status(&self) -> Option<&StatusMessage> {
        self.status.as_ref()
    }

    /// Latest network rates in bytes per second.
    pub fn network_rates(&self) -> (u64, u64) {
        self.network_rates
    }

    /// CPU trend from the oldest retained sample to the newest (R5-I05).
    pub fn cpu_trend(&self) -> TrendDelta {
        percent_trend(&self.history.cpu_percent)
    }

    /// Memory trend from the oldest retained sample to the newest (R5-I05).
    pub fn memory_trend(&self) -> TrendDelta {
        percent_trend(&self.history.memory_percent)
    }

    /// Combined network trend (RX + TX) over the retained history (R5-I05).
    ///
    /// RX and TX are summed at each end of the window so the badge describes
    /// total traffic, matching the single network overview card.
    pub fn network_trend(&self) -> TrendDelta {
        if self.history.len() < 2 {
            return unknown_trend();
        }
        let total = |rx: Option<&u64>, tx: Option<&u64>| -> Option<f64> {
            Some(rx?.saturating_add(*tx?) as f64)
        };
        trend_delta(
            total(
                self.history.network_rx_rate.earliest(),
                self.history.network_tx_rate.earliest(),
            ),
            total(
                self.history.network_rx_rate.latest(),
                self.history.network_tx_rate.latest(),
            ),
            0.0,
            TrendUnit::BytesPerSecond,
        )
    }

    /// Applies a command to the presentation state and returns the effects the
    /// shell must execute (R2-C01/C02).
    ///
    /// # Effect contract
    ///
    /// This method performs no I/O: every returned [`Effect`] is a request that
    /// the calling shell MUST execute exactly once ([`Effect::SampleNow`]
    /// requests a fresh probe sample, [`Effect::Signal`] sends a confirmed
    /// signal). Discarding the vector silently loses the user's intent, so the
    /// shells iterate over and execute the whole result rather than inspecting
    /// a single case.
    ///
    /// Commands for which [`Command::is_effect_free`] is `true` only change
    /// display state and are guaranteed to return an empty vector in every
    /// state — this is the "empty" precondition the settings-restore path relies
    /// on. The three stateful commands ([`Command::Tick`], [`Command::SetPaused`]
    /// on resume, [`Command::ConfirmKill`]) emit an effect only in some states,
    /// so their result must never be dropped. Tests in this module pin both
    /// halves of the contract.
    pub fn apply(&mut self, command: Command) -> Vec<Effect> {
        match command {
            Command::Tick => {
                if self.paused {
                    Vec::new()
                } else {
                    vec![Effect::SampleNow]
                }
            }
            Command::Select(key) => {
                self.selected = key.filter(|key| {
                    self.snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.process(*key).is_some())
                });
                self.sync_selection_hint();
                self.sync_selected_cpu_history();
                Vec::new()
            }
            Command::SelectRelative(delta) => {
                self.select_relative(delta);
                Vec::new()
            }
            Command::SetSortKey(key) => {
                self.sort.toggle(key);
                self.recompute_visible();
                Vec::new()
            }
            Command::SetSortSpec(spec) => {
                self.sort = spec;
                self.recompute_visible();
                Vec::new()
            }
            Command::ApplyFilterPreset(id) => {
                // Clone the static preset: a preset is shared immutable data,
                // the dashboard owns its own mutable filter.
                self.filter = filter_preset(id).filter.clone();
                self.active_preset = Some(id);
                self.recompute_visible();
                Vec::new()
            }
            Command::SetFilterText(text) => {
                self.filter.text = text;
                self.active_preset = None;
                self.recompute_visible();
                Vec::new()
            }
            Command::ClearFilter => {
                self.filter = Filter::default();
                self.active_preset = None;
                self.recompute_visible();
                Vec::new()
            }
            Command::SetMinVirtualMemoryBytes(bytes) => {
                self.filter.min_virtual_memory_bytes = bytes;
                self.active_preset = None;
                self.recompute_visible();
                Vec::new()
            }
            Command::SetInterval(interval) => {
                let clamped = clamp_interval(interval);
                if self.interval != clamped {
                    self.interval = clamped;
                    self.bump_summary_generation();
                }
                Vec::new()
            }
            Command::SetWindowVisibility(visibility) => {
                self.set_window_visibility(visibility);
                Vec::new()
            }
            Command::SetPaused(paused) => {
                if self.paused != paused {
                    self.paused = paused;
                    self.bump_summary_generation();
                }
                // A persistent startup/configuration notice must survive a
                // pause/resume cycle (R24 history review).
                let notice_persistent = self.status.as_ref().is_some_and(|s| s.persistent);
                if paused {
                    if !notice_persistent {
                        self.status = Some(StatusMessage::info("更新を一時停止しました"));
                    }
                    Vec::new()
                } else {
                    // The bytes received while paused are stale for an instant
                    // rate; start a fresh baseline on the next sample.
                    self.last_network = None;
                    if !notice_persistent {
                        self.status = Some(StatusMessage::info("更新を再開しました"));
                    }
                    vec![Effect::SampleNow]
                }
            }
            Command::ToggleDetails => {
                self.details_visible = !self.details_visible;
                Vec::new()
            }
            Command::SetDetailsVisible(visible) => {
                self.details_visible = visible;
                Vec::new()
            }
            Command::ToggleTreeView => {
                self.tree_view = !self.tree_view;
                self.recompute_visible();
                Vec::new()
            }
            Command::SetTreeView(tree_view) => {
                self.tree_view = tree_view;
                self.recompute_visible();
                Vec::new()
            }
            Command::ToggleTreeNode(key) => {
                if self.tree_view {
                    if self.collapsed.contains(&key) {
                        self.collapsed.remove(&key);
                    } else {
                        self.collapsed.insert(key);
                    }
                    self.recompute_visible();
                }
                Vec::new()
            }
            Command::RequestSignal { key, signal } => {
                self.request_signal(key, signal);
                Vec::new()
            }
            Command::ConfirmKill => self.confirm_kill(),
            Command::CancelKill => {
                self.pending_kill = None;
                Vec::new()
            }
        }
    }

    /// Sets a transient status message (cleared on the next successful sample).
    ///
    /// Persistent notices survive automatic transitions (ingest / pause-resume)
    /// but an explicit transient message replaces them, as documented in
    /// SECURITY.md §5. All transient writes go through this method so a future
    /// policy change (e.g. protecting persistent notices) needs one edit here.
    pub fn set_status(&mut self, text: impl Into<String>, is_error: bool) {
        self.status = Some(if is_error {
            StatusMessage::error(text)
        } else {
            StatusMessage::info(text)
        });
    }

    /// Sets a persistent status message (startup/configuration notices).
    ///
    /// Unlike transient messages, it is not cleared by a successful sample.
    pub fn set_persistent_status(&mut self, text: impl Into<String>) {
        self.status = Some(StatusMessage::persistent_error(text));
    }

    /// Clears the current status only when it is transient (R3-U05).
    pub fn clear_transient_status(&mut self) {
        if self
            .status
            .as_ref()
            .is_some_and(|status| !status.persistent)
        {
            self.status = None;
        }
    }

    /// Clears the status message.
    pub fn clear_status(&mut self) {
        self.status = None;
    }

    /// Formats the overview CPU label, shared by both shells.
    pub fn cpu_label(&self) -> String {
        match &self.snapshot {
            Some(snapshot) => format::format_percent(snapshot.cpu.total_percent),
            None => "—".to_string(),
        }
    }
}

fn clamp_interval(interval: Duration) -> Duration {
    interval.clamp(MIN_REFRESH_INTERVAL, MAX_REFRESH_INTERVAL)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{DEFAULT_REFRESH_INTERVAL, STATUS_PREFIX_ERROR};
    use tm_core::demo::{demo_snapshot, DemoProbe};
    use tm_core::{SortKey, SystemProbe};

    pub(crate) fn dashboard() -> Dashboard {
        Dashboard::new(PlatformInfo::native("Linux"), DEFAULT_REFRESH_INTERVAL)
    }

    pub(crate) fn ingest_ticks(dashboard: &mut Dashboard, ticks: u64) {
        for tick in 0..ticks {
            dashboard.ingest(demo_snapshot(tick));
        }
    }

    pub(crate) fn firefox_key() -> ProcessKey {
        tm_core::demo::demo_process_key(800).expect("demo firefox process")
    }

    #[test]
    fn persistent_notice_survives_pause_resume_and_rate_starts_fresh() {
        let mut dashboard = dashboard();
        dashboard.set_persistent_status("デモデータで起動しました");
        dashboard.apply(Command::SetPaused(true));
        dashboard.apply(Command::SetPaused(false));
        let status = dashboard.status().expect("persistent notice survives");
        assert!(status.persistent);
        assert_eq!(
            status.text,
            format!("{STATUS_PREFIX_ERROR} デモデータで起動しました")
        );

        // A sample after resume starts a fresh network baseline, so bytes
        // received while paused are not reported as an instant-rate spike.
        dashboard.ingest(demo_snapshot(0));
        assert_eq!(dashboard.network_rates(), (0, 0));
        dashboard.ingest(demo_snapshot(1));
        assert!(dashboard.network_rates().0 > 0 || dashboard.network_rates().1 > 0);
    }

    #[test]
    fn pause_notice_survives_in_flight_ingest() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(0));
        dashboard.apply(Command::SetPaused(true));
        assert_eq!(
            dashboard.status().map(|status| status.text.as_str()),
            Some("[情報] 更新を一時停止しました")
        );
        // A sample that was in flight when pause was pressed must not wipe the
        // notice: `ingest` is a no-op while paused.
        dashboard.ingest(demo_snapshot(1));
        assert_eq!(
            dashboard.status().map(|status| status.text.as_str()),
            Some("[情報] 更新を一時停止しました")
        );

        dashboard.apply(Command::SetPaused(false));
        dashboard.ingest(demo_snapshot(2));
        assert!(dashboard.status().is_none());
    }

    #[test]
    fn transient_status_is_cleared_but_persistent_status_survives() {
        let mut dashboard = dashboard();
        dashboard.set_status("一時的なお知らせ", false);
        dashboard.clear_transient_status();
        assert!(dashboard.status().is_none());

        dashboard.set_persistent_status("起動時の警告");
        dashboard.clear_transient_status();
        let status = dashboard.status().expect("persistent status survives");
        assert!(status.persistent);
        assert_eq!(status.text, format!("{STATUS_PREFIX_ERROR} 起動時の警告"));
    }

    #[test]
    fn prefixed_transient_status_is_cleared_by_ingest_but_persistent_is_not() {
        let mut dashboard = dashboard();
        dashboard.set_status("一時的なお知らせ", true);
        assert!(dashboard
            .status()
            .expect("transient")
            .text
            .starts_with(STATUS_PREFIX_ERROR));
        dashboard.ingest(demo_snapshot(0));
        assert!(
            dashboard.status().is_none(),
            "an ingested snapshot clears a transient notice even when its text has a marker"
        );

        dashboard.set_persistent_status("デモデータで起動しました");
        dashboard.ingest(demo_snapshot(1));
        let status = dashboard.status().expect("persistent survives ingest");
        assert!(status.persistent);
        assert!(
            status.text.starts_with(STATUS_PREFIX_ERROR),
            "{}",
            status.text
        );
    }

    #[test]
    fn tick_samples_only_when_running() {
        let mut dashboard = dashboard();
        assert_eq!(dashboard.apply(Command::Tick), vec![Effect::SampleNow]);
        dashboard.apply(Command::SetPaused(true));
        assert!(dashboard.apply(Command::Tick).is_empty());
        assert_eq!(
            dashboard.apply(Command::SetPaused(false)),
            vec![Effect::SampleNow]
        );
    }

    #[test]
    fn interval_is_clamped() {
        let mut dashboard = dashboard();
        dashboard.apply(Command::SetInterval(Duration::from_millis(1)));
        assert_eq!(dashboard.interval(), MIN_REFRESH_INTERVAL);
        dashboard.apply(Command::SetInterval(Duration::from_secs(3_600)));
        assert_eq!(dashboard.interval(), MAX_REFRESH_INTERVAL);
    }

    /// R2-PLATFORM-02: visibility is shell-owned presentation state.
    #[test]
    fn window_visibility_is_an_effect_free_dashboard_state() {
        let mut dashboard = dashboard();
        assert_eq!(dashboard.window_visibility(), WindowVisibility::Visible);
        let command = Command::SetWindowVisibility(WindowVisibility::Hidden);
        assert!(command.is_effect_free());
        assert!(dashboard.apply(command).is_empty());
        assert_eq!(dashboard.window_visibility(), WindowVisibility::Hidden);
        dashboard.set_window_visibility(WindowVisibility::Visible);
        assert_eq!(dashboard.window_visibility(), WindowVisibility::Visible);
    }

    #[test]
    fn effective_interval_follows_the_snapshot_plan_without_changing_startup() {
        use tm_core::{
            BatterySnapshot, BatteryState, PowerSnapshot, PowerSource, SamplingPlan,
            SamplingProfile, BATTERY_INTERVAL_MS, LOW_BATTERY_PERCENT,
        };

        let mut dashboard = dashboard();
        // No snapshot yet: exactly the configured cadence.
        assert_eq!(dashboard.effective_interval(), DEFAULT_REFRESH_INTERVAL);
        assert!(dashboard.power().is_none());
        assert!(dashboard.sampling_plan().is_none());
        assert!(dashboard.cgroup_groups().is_empty());

        // The demo snapshot is on AC and keeps the interactive 1 s cadence.
        dashboard.ingest(demo_snapshot(0));
        assert_eq!(dashboard.effective_interval(), DEFAULT_REFRESH_INTERVAL);
        assert_eq!(dashboard.cgroup_groups().len(), 2);

        // A battery plan raises a too-fast configured interval as a floor.
        let mut battery = demo_snapshot(1);
        battery.power = PowerSnapshot {
            source: PowerSource::Battery,
            batteries: vec![BatterySnapshot {
                name: "BAT0".into(),
                capacity_percent: Some(LOW_BATTERY_PERCENT + 10),
                state: BatteryState::Discharging,
            }],
        };
        battery.sampling =
            tm_core::recommended_sampling_plan(&battery.power, tm_core::WindowVisibility::Visible);
        dashboard.ingest(battery);
        assert_eq!(
            dashboard.sampling_plan(),
            Some(SamplingPlan {
                interval_ms: BATTERY_INTERVAL_MS,
                profile: SamplingProfile::Battery,
            })
        );
        assert_eq!(
            dashboard.effective_interval(),
            Duration::from_millis(BATTERY_INTERVAL_MS)
        );
        // A deliberately slower user setting is always respected.
        dashboard.apply(Command::SetInterval(Duration::from_secs(10)));
        assert_eq!(dashboard.effective_interval(), MAX_REFRESH_INTERVAL);

        // Hiding the window immediately enforces the background interval floor,
        // while still respecting a slower user setting and restoring on Visible.
        dashboard.apply(Command::SetInterval(Duration::from_millis(500)));
        dashboard.ingest(demo_snapshot(2));
        assert_eq!(dashboard.effective_interval(), Duration::from_millis(500));
        dashboard.apply(Command::SetWindowVisibility(WindowVisibility::Hidden));
        assert_eq!(
            dashboard.effective_interval(),
            Duration::from_millis(tm_core::BACKGROUND_INTERVAL_MS)
        );
        dashboard.apply(Command::SetInterval(Duration::from_secs(10)));
        assert_eq!(dashboard.effective_interval(), MAX_REFRESH_INTERVAL);
        dashboard.apply(Command::SetInterval(Duration::from_millis(500)));
        dashboard.apply(Command::SetWindowVisibility(WindowVisibility::Visible));
        assert_eq!(dashboard.effective_interval(), Duration::from_millis(500));
    }

    #[test]
    fn effective_interval_matches_all_ui_presets_when_visible_on_ac() {
        let mut dashboard = dashboard();
        dashboard.ingest(demo_snapshot(0));
        for millis in [500u64, 1_000, 2_000, 5_000] {
            let expected = Duration::from_millis(millis);
            dashboard.apply(Command::SetInterval(expected));
            assert_eq!(dashboard.interval(), expected);
            assert_eq!(dashboard.effective_interval(), expected);
        }
    }

    #[test]
    fn demo_probe_drives_dashboard() {
        let mut probe = DemoProbe::new();
        let mut dashboard = Dashboard::new(probe.platform_info(), DEFAULT_REFRESH_INTERVAL);
        for _ in 0..3 {
            let snapshot = probe.sample().expect("demo sample");
            dashboard.ingest(snapshot);
        }
        assert_eq!(dashboard.history().len(), 3);
        assert!(dashboard.cpu_label().ends_with('%'));
    }

    #[test]
    fn summary_generation_advances_only_on_summary_relevant_changes() {
        let mut dashboard = dashboard();
        assert_eq!(dashboard.summary_generation(), 0);

        // Ingesting a snapshot advances the generation by 1.
        dashboard.ingest(demo_snapshot(0));
        let gen_after_first = dashboard.summary_generation();
        assert_eq!(gen_after_first, 1);

        // Pure UI interactions that do not alter summary fields keep the ID stable.
        dashboard.apply(Command::SelectRelative(1));
        dashboard.apply(Command::ToggleDetails);
        dashboard.apply(Command::SetWindowVisibility(WindowVisibility::Hidden));
        dashboard.apply(Command::SetSortKey(SortKey::Memory));
        dashboard.apply(Command::SetInterval(DEFAULT_REFRESH_INTERVAL));
        dashboard.apply(Command::SetPaused(false));
        assert_eq!(dashboard.summary_generation(), gen_after_first);

        // Changing interval advances the generation once; repeating the same value does not.
        dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
        let gen_after_interval = dashboard.summary_generation();
        assert_eq!(gen_after_interval, gen_after_first + 1);
        dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
        assert_eq!(dashboard.summary_generation(), gen_after_interval);

        // Filtering that changes visible_count advances the generation; clearing restores and advances.
        dashboard.apply(Command::SetFilterText(
            "definitely-no-such-process-xyz".into(),
        ));
        let gen_after_filter = dashboard.summary_generation();
        assert_eq!(gen_after_filter, gen_after_interval + 1);
        dashboard.apply(Command::ClearFilter);
        let gen_after_clear = dashboard.summary_generation();
        assert_eq!(gen_after_clear, gen_after_filter + 1);

        // Pausing advances the generation, and a paused ingest is ignored without advancing.
        dashboard.apply(Command::SetPaused(true));
        let gen_after_pause = dashboard.summary_generation();
        assert_eq!(gen_after_pause, gen_after_clear + 1);
        dashboard.ingest(demo_snapshot(1));
        assert_eq!(dashboard.summary_generation(), gen_after_pause);

        // Resuming and ingesting advance the generation again.
        dashboard.apply(Command::SetPaused(false));
        let gen_after_resume = dashboard.summary_generation();
        assert_eq!(gen_after_resume, gen_after_pause + 1);
        dashboard.ingest(demo_snapshot(2));
        assert_eq!(dashboard.summary_generation(), gen_after_resume + 1);
    }
}
