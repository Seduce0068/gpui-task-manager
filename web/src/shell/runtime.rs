use super::*;

impl TaskManagerApp {
    /// Creates the shell. Live mode is selected by `?agent=` in the page URL.
    ///
    /// `initial_visibility` comes from GPUI's `Window::visibility()` (already
    /// normalised from the document's `visibilitychange` by gpui-pre-web), so
    /// the dashboard starts from the same truth as the window observer wired
    /// in `lib.rs`. There is no probe in the browser, so this only sets
    /// presentation state (R3 web wiring).
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        initial_visibility: WindowVisibility,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let (dashboard, source) = match agent_config_from_url() {
            Some(config) => {
                let http = cx.http_client();
                // The executor supplies the fetch deadline on wasm as well as
                // natively; see `AgentClient::fetch_snapshot`.
                let client = Arc::new(AgentClient::new(
                    config,
                    http,
                    cx.background_executor().clone(),
                ));
                // The browser can never signal processes, even in live mode.
                let platform = PlatformInfo::native_read_only("Linux (エージェント経由)");
                let mut dashboard = Dashboard::new(platform, DEFAULT_REFRESH_INTERVAL);
                dashboard.set_status("エージェントに接続しています…", false);
                (dashboard, DataSource::Live(client))
            }
            None => {
                let probe = DemoProbe::new();
                let platform = probe.platform_info();
                let mut dashboard = Dashboard::new(platform, DEFAULT_REFRESH_INTERVAL);
                // A missing `?agent=` used to drop straight into demo mode with
                // no explanation. Keep the notice persistent so the first demo
                // sample cannot clear it (R3-S05).
                dashboard.set_persistent_status(DEMO_MODE_NOTICE);
                (dashboard, DataSource::Demo(probe))
            }
        };

        let mut app = Self {
            dashboard,
            filter_input: FilterInput::new(),
            source,
            focus_handle,
            scroll_handle: UniformListScrollHandle::new(),
            live_total: None,
            live_error: None,
            reconnect_required: false,
            stale: false,
            ticks: 0,
            last_export: None,
            row_menu: None,
            menu_proof: MenuProof::None,
            preserved_settings: tm_viewmodel::Settings::default(),
        };
        // Align the dashboard with the window's already-normalised visibility
        // before any sampler / DOM proof work starts (R3 web wiring).
        app.apply_window_visibility(initial_visibility, cx);
        app.restore_settings();
        app.spawn_sampler(cx);
        app.sync_proof_dom();
        app
    }

    /// Applies a window-visibility change to the dashboard only (R3 web wiring).
    ///
    /// The browser has no `SystemProbe`, so visibility never reaches a sampler
    /// or a snapshot: `snapshot.sampling` and the `sampling_ms=` DOM proof field
    /// derived from `dashboard.effective_interval()` keep reflecting the agent's
    /// data and are unchanged here. Propagating visibility to the agent is a
    /// separate task. `Command::SetWindowVisibility` is effect-free; the
    /// exhaustive match makes a future effect impossible to drop silently
    /// (R2-C01). The equality guard keeps a redundant observer event from
    /// forcing an extra frame.
    pub(super) fn is_window_visible(&self) -> bool {
        should_notify_for_visibility(self.dashboard.window_visibility())
    }

    pub fn apply_window_visibility(
        &mut self,
        visibility: WindowVisibility,
        cx: &mut Context<Self>,
    ) {
        if self.dashboard.window_visibility() == visibility {
            return;
        }
        for effect in self
            .dashboard
            .apply(Command::SetWindowVisibility(visibility))
        {
            match effect {
                Effect::SampleNow => {}
                Effect::Signal { .. } => {}
            }
        }
        if should_notify_for_visibility(visibility) {
            self.sync_proof_dom();
            cx.notify();
        }
    }

    /// Starts the sampling loop at the currently configured interval.
    ///
    /// One task handles both modes. It awaits the current sample before sleeping,
    /// so at most one fetch is in flight (no request pile-up if the agent stalls).
    /// The wait is re-read from the dashboard on every cycle: a restored
    /// `settings.interval_ms` and a UI preset change both reach the sampler
    /// without restarting the task.
    pub(super) fn spawn_sampler(&self, cx: &mut Context<Self>) {
        let live = match &self.source {
            DataSource::Live(client) => Some(client.clone()),
            DataSource::Demo(_) => None,
        };
        cx.spawn(async move |this, cx| {
            // Consecutive non-auth live failures; drives the exponential
            // backoff below and resets on the first success.
            let mut consecutive_failures: u32 = 0;
            loop {
                // `?agent=` / `#token=` can change without a page reload when
                // the loopback agent is restarted with a fresh token. Re-read
                // them every cycle so the *same* client (and its single
                // in-flight fetch) picks up the new settings (R3-S04).
                let alive = this.update(cx, |app, cx| {
                    if app.refresh_agent_config() && app.is_window_visible() {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                match &live {
                    Some(client) => {
                        let result = client.fetch_snapshot().await;
                        let succeeded = result.is_ok();
                        // `handle_live_result` records `reconnect_required`
                        // for 401/403 auth rejections; surface it so this
                        // loop can stop polling a credential that will never
                        // become valid again until the user re-enters it.
                        let outcome = this.update(cx, |app, cx| {
                            app.handle_live_result(result);
                            if app.is_window_visible() {
                                cx.notify();
                            }
                            app.reconnect_required
                        });
                        match outcome {
                            // Auth failure: stop automatic polling. The
                            // reconnect guidance tells the user to paste the
                            // fresh `#token=` URL and reload, which starts a
                            // new sampler with the new credential.
                            Ok(true) => break,
                            Ok(false) => {}
                            Err(_) => break,
                        }
                        if succeeded {
                            consecutive_failures = 0;
                        } else {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                        }
                    }
                    None => {
                        let alive = this.update(cx, |app, cx| {
                            app.ingest_demo();
                            if app.is_window_visible() {
                                cx.notify();
                            }
                        });
                        if alive.is_err() {
                            break;
                        }
                        consecutive_failures = 0;
                    }
                }
                // Read *after* the sample so the newest applied interval (preset
                // click or persisted settings) decides the next wait. Never
                // freeze the cadence at startup. `effective_interval` also
                // applies the adaptive power plan as a floor (R1-I11).
                // After a communication failure the wait backs off
                // exponentially (capped) instead of hammering a dead agent
                // at the healthy cadence.
                let interval = match this.update(cx, |app, _| {
                    sampler_poll_wait(app.dashboard.effective_interval(), consecutive_failures)
                }) {
                    Ok(interval) => interval,
                    Err(_) => break,
                };
                cx.background_executor().timer(interval).await;
            }
        })
        .detach();
    }

    /// Re-reads the connection settings from the page URL and applies them to
    /// the live client when they changed (R3-S04).
    ///
    /// The agent generates a new token per process, so a restart invalidates the
    /// one captured in `TaskManagerApp::new`. Because only the URL fragment
    /// changes, the browser never reloads the page; polling `agent_config_from_url`
    /// here is what closes that gap. Returns `true` only on a real change so the
    /// sampler avoids notifying the UI on every poll.
    pub(super) fn refresh_agent_config(&mut self) -> bool {
        let Some(config) = agent_config_from_url() else {
            return false;
        };
        let DataSource::Live(client) = &self.source else {
            return false;
        };
        if !client.set_config(config) {
            return false;
        }
        self.live_error = None;
        self.reconnect_required = false;
        // Transient: the next successful sample clears it, and the auth
        // guidance (if any) is replaced by the fresh connection attempt.
        self.dashboard.set_status(RELOAD_NOTICE, false);
        self.sync_proof_dom();
        true
    }

    /// Takes one sample from the deterministic demo probe.
    pub(super) fn ingest_demo(&mut self) {
        if let DataSource::Demo(probe) = &mut self.source {
            match probe.sample() {
                Ok(snapshot) => {
                    self.ticks = self.ticks.saturating_add(1);
                    self.live_error = None;
                    self.dashboard.ingest(snapshot);
                }
                Err(error) => {
                    self.dashboard
                        .set_status(format!("デモデータの生成に失敗しました: {error}"), true);
                }
            }
        }
        self.sync_proof_dom();
    }

    /// Ingests a live response, or surfaces the error without falling back to demo.
    pub(super) fn handle_live_result(
        &mut self,
        result: Result<crate::agent::SnapshotResponse, String>,
    ) {
        // Freshness is decided against the snapshot that is *already on screen*,
        // before the new one replaces it. A failure before the first successful
        // fetch has nothing to mark stale; `live_error` covers that case.
        let had_snapshot = self.dashboard.snapshot().is_some();
        self.stale = stale_after_poll(had_snapshot, result.is_ok());
        match result {
            Ok(response) => {
                self.ticks = self.ticks.saturating_add(1);
                self.live_total = Some(response.total_process_count);
                self.live_error = None;
                self.reconnect_required = false;
                self.dashboard.ingest(response.snapshot);
            }
            Err(error) => {
                // An auth rejection carries fixed re-entry guidance (the token
                // itself is never echoed). Track it so the DOM proof can expose
                // a boolean without mirroring any error text.
                self.reconnect_required = crate::agent::requires_reconnect(&error);
                self.live_error = Some(error.clone());
                self.dashboard
                    .set_status(format!("エージェントから取得できません: {error}"), true);
            }
        }
        self.sync_proof_dom();
    }

    /// 保存された表示設定（更新間隔・ソート・詳細パネル）を復元する。
    ///
    /// 保存対象は表示設定だけで、プロセス情報・フィルタ・トークンは含まない。
    pub(super) fn restore_settings(&mut self) {
        let (settings, notice) = crate::settings::load_with_notice();
        self.preserved_settings = settings.clone();
        if let Some(notice) = notice {
            self.dashboard.set_persistent_status(notice.text);
        }
        // パレットは Dashboard の状態ではなくシェル側の表示状態なので、
        // 設定の復元時にここで直接切り替える（ネイティブ版と同じ手順）。
        set_theme(settings.theme);
        for command in [
            Command::SetInterval(Duration::from_millis(settings.interval_ms)),
            Command::SetSortSpec(settings.sort),
            Command::SetDetailsVisible(settings.details_visible),
            Command::SetTreeView(settings.tree_view),
        ] {
            for effect in self.dashboard.apply(command) {
                if let Effect::Signal { .. } = effect {
                    // Restoring settings never triggers process actions.
                }
            }
        }
    }

    /// 表示設定だけを `localStorage` に保存する。
    pub(super) fn persist_settings(&self) {
        let preserved = crate::settings::last_loaded_settings()
            .unwrap_or_else(|| self.preserved_settings.clone());
        let settings = build_persisted_settings(&self.dashboard, theme(), &preserved);
        match crate::settings::save(&settings) {
            Ok(()) => {
                if crate::settings::take_save_conflict() {
                    log::info!("{}", crate::settings::NOTICE_SAVE_CONFLICT);
                }
            }
            Err(message) => {
                log::warn!("設定を保存できません: {message}");
            }
        }
    }

    /// 現在のスナップショットを redact 済みの CSV / JSON としてダウンロードする。
    ///
    /// 変換そのものは [`tm_core::export`] の純粋関数へ委譲する。ブラウザは
    /// エージェント側の環境変数（HOME / USER / hostname）を読めないため識別子は
    /// 空で渡すが、Dashboard のスナップショットはエージェント／デモプローブが
    /// 既に redact したものだけである。エクスポート関数はさらにプライベートな
    /// clone へ識別子非依存の redact（tailnet ドメインなど）を適用する。
    /// エージェントのトークンは `AgentClient` 内に留まり、ここへは渡らない。
    pub(super) fn export_snapshot(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        let (content, rows) = match self.dashboard.snapshot() {
            Some(snapshot) => (export_document(snapshot, format), snapshot.processes.len()),
            None => {
                self.dashboard
                    .set_status("エクスポートできるスナップショットがありません", true);
                self.sync_proof_dom();
                cx.notify();
                return;
            }
        };
        download_text(format.filename(), format.mime(), &content);
        self.last_export = Some(format);
        // 既存の aria-live 経路で完了を読み上げる（色だけに依存しない）。
        self.dashboard
            .set_status(export_status_message(format, rows, content.len()), false);
        self.sync_proof_dom();
        cx.notify();
    }

    /// エクスポートボタン（CSV / JSON）。既存ボタンと同じ DOM id / role / aria 規約。
    pub(super) fn export_button(
        &self,
        format: ExportFormat,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(format!(
                "現在のスナップショットを {} ファイルとしてダウンロードする（redact 済み）",
                format.label()
            ))
            .px_2()
            .py_1()
            .rounded_md()
            .text_xs()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(palette().surface))
            .bg(rgb(palette().mantle))
            .text_color(rgb(on_fill_text_color(palette().blue, palette().mantle)))
            .hover(|style| {
                style
                    .bg(rgb(palette().surface))
                    .text_color(rgb(palette().text))
            })
            .on_click(cx.listener(move |this, _event, window, cx| {
                this.focus_handle.focus(window, cx);
                this.export_snapshot(format, cx);
            }))
            .child(format.label())
    }
}

/// Builds the `Settings` value written by the browser shell while preserving
/// native-only display options loaded from storage.
pub(super) fn build_persisted_settings(
    dashboard: &Dashboard,
    theme: tm_viewmodel::Theme,
    preserved: &tm_viewmodel::Settings,
) -> tm_viewmodel::Settings {
    tm_viewmodel::Settings {
        version: tm_viewmodel::SETTINGS_VERSION,
        interval_ms: dashboard.interval().as_millis() as u64,
        sort: dashboard.sort_spec(),
        details_visible: dashboard.details_visible(),
        tree_view: dashboard.tree_view(),
        theme,
        show_app_icons: preserved.show_app_icons,
        group_by_type: preserved.group_by_type,
        chart_style: preserved.chart_style,
    }
}

/// Resolves the sampler's timer wait from the interval currently applied to the
/// dashboard.
///
/// `Dashboard::interval()` is already clamped by `Command::SetInterval` and
/// `Settings::normalized`; clamping here too keeps the cadence inside the
/// supported range even if a future caller applies a raw value. Kept pure so
/// the `settings.interval_ms` → sampler mapping is testable on the native host.
pub(super) fn sampler_wait(interval: Duration) -> Duration {
    interval.clamp(MIN_REFRESH_INTERVAL, MAX_REFRESH_INTERVAL)
}

/// Upper bound for the failure backoff in [`sampler_poll_wait`].
pub(super) const SAMPLER_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Resolves the wait before the next poll.
///
/// With no consecutive failures this is exactly [`sampler_wait`]. After
/// communication failures the base interval doubles per failure
/// (`base`, `2x`, `4x`, ...) capped at [`SAMPLER_MAX_BACKOFF`], so a dead or
/// unreachable agent is retried ever more slowly while a healthy agent
/// keeps the configured cadence. Auth failures never reach this wait: the
/// sampler stops instead (see `spawn_sampler`).
pub(super) fn sampler_poll_wait(interval: Duration, consecutive_failures: u32) -> Duration {
    let base = sampler_wait(interval);
    if consecutive_failures <= 1 {
        return base;
    }
    let factor = 1u32 << (consecutive_failures - 1).min(16);
    base.checked_mul(factor)
        .unwrap_or(SAMPLER_MAX_BACKOFF)
        .min(SAMPLER_MAX_BACKOFF)
}

/// Whether UI repaints and DOM proof updates should run for `visibility`.
pub(super) fn should_notify_for_visibility(visibility: WindowVisibility) -> bool {
    visibility == WindowVisibility::Visible
}

/// Identifiers handed to the pure exporters.
///
/// The browser cannot read the agent host's `HOME` / `USER` / hostname, and the
/// dashboard only ever holds snapshots that were redacted before reaching it
/// (synthetic demo data, or the agent's `--redact`-style wire response). Passing
/// empty identifiers is therefore correct here; `tm_core::export` still applies
/// its identifier-independent redaction (tailnet domains, `host.<id>` suffixes
/// and bare `tail…` tokens) to a private clone of the snapshot.
pub(super) fn export_identifiers() -> RedactionIdentifiers<'static> {
    RedactionIdentifiers {
        home: "",
        user: "",
        hostname: "",
    }
}

/// Runs the pure `tm_core` exporter for the requested format.
pub(super) fn export_document(snapshot: &SystemSnapshot, format: ExportFormat) -> String {
    let ids = export_identifiers();
    match format {
        ExportFormat::Csv => snapshot_to_csv(snapshot, &ids),
        ExportFormat::Json => snapshot_to_json(snapshot, &ids),
    }
}

/// Status text announced through the existing polite `aria-live` path.
pub(super) fn export_status_message(format: ExportFormat, rows: usize, bytes: usize) -> String {
    format!(
        "{} をエクスポートしました（{} 件 / {} バイト、redact 済み）",
        format.label(),
        rows,
        bytes
    )
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen(inline_js = r#"
export function tmDownloadText(filename, mime, text) {
  const blob = new Blob([text], { type: mime });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = filename;
  anchor.rel = 'noopener';
  document.body.appendChild(anchor);
  anchor.click();
  anchor.remove();
  setTimeout(() => URL.revokeObjectURL(url), 0);
}
"#)]
extern "C" {
    #[wasm_bindgen(js_name = "tmDownloadText")]
    fn tm_download_text(filename: &str, mime: &str, text: &str);
}

/// Hands the exported text to the browser as a Blob download.
///
/// The wasm implementation is a tiny inline-JS helper because `web/Cargo.toml`
/// (out of scope for this task) does not enable the `Url` / `HtmlAnchorElement`
/// web-sys features. Native builds have no DOM; the same conversion path is
/// still exercised by the pure-function tests below.
#[cfg(target_family = "wasm")]
pub(super) fn download_text(filename: &str, mime: &str, content: &str) {
    tm_download_text(filename, mime, content);
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn download_text(_filename: &str, _mime: &str, _content: &str) {}

/// Whether the snapshot left on screen after a poll must be shown as stale.
///
/// Only a failed refresh of an already-populated dashboard makes displayed data
/// old. A first-attempt failure has nothing stale to label; it is reported via
/// `live_error` and the empty-state overlay instead. Keeping this decision in a
/// pure function makes the freshness boundary testable on the native host.
pub(super) fn stale_after_poll(had_snapshot: bool, succeeded: bool) -> bool {
    had_snapshot && !succeeded
}

/// Stale markers apply to live data only; demo mode has no freshness contract.
pub(super) fn is_stale(is_live: bool, stale: bool) -> bool {
    is_live && stale
}
