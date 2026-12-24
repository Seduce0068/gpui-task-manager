//! Application lifecycle, sampling loop, summary cache and redaction helpers.

use super::input::FocusRegion;
use super::*;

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
            show_app_icons: settings.show_app_icons,
            group_by_type: settings.group_by_type,
            apps_group_collapsed: false,
            bg_group_collapsed: false,
            chart_style: settings.chart_style,
            nav_section: NavSection::Processes,
            sidebar_collapsed: false,
            disk_read_history: VecDeque::with_capacity(DISK_IO_HISTORY_CAP),
            disk_write_history: VecDeque::with_capacity(DISK_IO_HISTORY_CAP),
            gpu_history: VecDeque::with_capacity(DISK_IO_HISTORY_CAP),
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
    pub(super) fn debug_save_settings_once(&self) {
        if std::env::var("TM_DEBUG_SETTINGS").as_deref() != Ok("1") {
            return;
        }
        let settings = self.current_settings();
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

    pub(super) fn start_timer(&self, cx: &mut Context<Self>) {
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

    pub(super) fn request_sample(&mut self, cx: &mut Context<Self>) {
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
                            // An in-flight sample can resolve after the user
                            // paused: keep the disk I/O history frozen just
                            // like the dashboard history and rates.
                            if !this.dashboard.paused() {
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
                                let gpu_util = snapshot
                                    .gpus
                                    .first()
                                    .and_then(|gpu| gpu.utilization_percent)
                                    .unwrap_or(0.0);
                                push_bounded(&mut this.gpu_history, gpu_util, DISK_IO_HISTORY_CAP);
                            }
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

    pub(super) fn send_signal(&mut self, key: ProcessKey, signal: Signal, cx: &mut Context<Self>) {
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

    pub(super) fn execute_effects(&mut self, effects: Vec<Effect>, cx: &mut Context<Self>) {
        for effect in effects {
            match effect {
                Effect::SampleNow => self.request_sample(cx),
                Effect::Signal { key, signal } => self.send_signal(key, signal, cx),
            }
        }
    }
}

/// Replaces local identifiers with generic values for public screenshots.
///
/// The rules are shared with the agent's `--redact` snapshot endpoint so the
/// native UI and the JSON evidence hide the same set of identifiers.
pub(super) fn redact_text(text: &str, hostname: &str) -> String {
    let (home, user) = cached_redaction_env();
    let ids = tm_core::redact::RedactionIdentifiers {
        home,
        user,
        hostname,
    };
    tm_core::redact::redact_text(text, &ids)
}

pub(super) fn display_for_dashboard(dashboard: &Dashboard, redact: bool, value: &str) -> String {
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

pub(super) fn total_disk_io_rates(disks: &[tm_core::DiskUsageSnapshot]) -> (u64, u64) {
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

pub(super) fn push_bounded(buf: &mut VecDeque<f32>, value: f32, cap: usize) {
    if buf.len() >= cap {
        buf.pop_front();
    }
    buf.push_back(value);
}

pub(super) fn build_summary(dashboard: &Dashboard, redact: bool) -> Summary {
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
            .and_then(|s| s.kernel_version.as_deref())
            .map(|kernel| display_for_dashboard(dashboard, redact, kernel))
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
        gpus: snapshot
            .map(|s| {
                s.gpus
                    .iter()
                    .map(|gpu| tm_core::GpuSnapshot {
                        name: display_for_dashboard(dashboard, redact, &gpu.name),
                        utilization_percent: gpu.utilization_percent,
                        memory_used_bytes: gpu.memory_used_bytes,
                        memory_total_bytes: gpu.memory_total_bytes,
                        temperature_c: gpu.temperature_c,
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

pub(super) fn cached_summary(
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

pub(super) fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
