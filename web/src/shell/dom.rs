use super::*;

impl TaskManagerApp {
    // -------------------------------------------------------------- DOM proof

    /// Writes a compact state summary into `document.title` and
    /// `body[data-gpui-proof]` so the CDP verification script can assert on it.
    ///
    /// This is the only DOM interaction in the shell; everything else is drawn on
    /// the GPUI canvas.
    #[cfg(target_family = "wasm")]
    pub(super) fn sync_proof_dom(&self) {
        if !self.is_window_visible() {
            return;
        }
        let Some(window) = web_sys::window() else {
            return;
        };
        let Some(document) = window.document() else {
            return;
        };
        let snapshot = self.dashboard.snapshot();
        let live = matches!(&self.source, DataSource::Live(_));
        let mode = if live { "live" } else { "demo" };
        // Additive field: existing CDP assertions parse `key=value;` pairs and
        // keep working, while new checks can assert that a failed refresh
        // leaves the old snapshot flagged as stale.
        let stale = u8::from(is_stale(live, self.stale));
        let (cpu, mem, total, sampled) = match snapshot {
            Some(snapshot) => (
                snapshot.cpu.total_percent,
                snapshot.memory.used_percent(),
                snapshot.process_count(),
                snapshot.sampled_at.as_secs(),
            ),
            None => (0.0, 0.0, 0, 0),
        };
        let sort = self.dashboard.sort_spec();
        let direction = match sort.direction {
            SortDirection::Ascending => "asc",
            SortDirection::Descending => "desc",
        };
        let selected = self
            .dashboard
            .selected_key()
            .map(|key| key.pid.to_string())
            .unwrap_or_else(|| "-".to_string());
        let filter = self.dashboard.filter_text().replace(';', ",");
        // IME 検証用: 入力欄の表示テキスト（変換中を含む）と変換中フラグ。
        // composition 中は `filter` が変わらず `ime_composing=1` になることを
        // CDP スクリプトが確認する。
        let ime_field = self.filter_input.text().replace(';', ",");
        let ime_composing = if self.filter_input.is_composing() {
            1
        } else {
            0
        };
        let ime_marked = self
            .filter_input
            .marked_range()
            .map(|range| format!("{}:{}", range.start, range.end))
            .unwrap_or_else(|| "-".to_string());
        let ime_selection = self.filter_input.selection();
        let ime_selection = format!("{}:{}", ime_selection.start, ime_selection.end);
        let viewport_width = window
            .inner_width()
            .ok()
            .and_then(|value| value.as_f64())
            .map(|value| value as u32)
            .unwrap_or(0);
        let viewport_height = window
            .inner_height()
            .ok()
            .and_then(|value| value.as_f64())
            .map(|value| value as u32)
            .unwrap_or(0);
        let rows = self.dashboard.visible_count();
        // `interval=` keeps the user-configured value byte-for-byte for the
        // existing CDP hooks; the additive `sampling_ms=` reports the adaptive
        // cadence the sampler actually waits for (R1-I11).
        let interval_ms = sampler_wait(self.dashboard.interval()).as_millis() as u64;
        let effective_interval_ms =
            sampler_wait(self.dashboard.effective_interval()).as_millis() as u64;
        let theme_label = theme().slug();
        let proof = format!(
            "mode={mode};tick={};cpu={cpu:.1};mem={mem:.1};rows={rows};total={total};\
             filter={filter};selected_pid={selected};sort={};dir={direction};\
             sampled={sampled};vw={viewport_width};vh={viewport_height};live_error={};\
             stale={stale};ime_composing={ime_composing};ime_field={ime_field};ime_marked={ime_marked};\
             ime_selection={ime_selection};theme={theme_label};",
            self.ticks,
            sort.key.label(),
            if self.live_error.is_some() { 1 } else { 0 },
        );
        let proof = proof_with_interval(&proof, interval_ms);
        let proof = proof_with_export(&proof, self.last_export);
        let proof = proof_with_reconnect(&proof, self.reconnect_required);
        let menu = if self.row_menu.is_some() {
            MenuProof::Open
        } else {
            self.menu_proof
        };
        let proof = proof_with_menu(&proof, menu);
        let proof = proof_with_preset(&proof, self.dashboard.active_filter_preset());
        let proof = proof_with_sampling(&proof, self.dashboard.snapshot(), effective_interval_ms);
        document.set_title(&format!(
            "GPUI タスクマネージャー (Web) | mode={mode} tick={} rows={rows} selected={selected} filter={filter}",
            self.ticks
        ));
        if let Some(body) = document.body() {
            let _ = body.set_attribute("data-gpui-proof", &proof);
        }
        self.sync_a11y_dom(&document);
    }

    /// Browser-side `aria-live` mirror for the canvas-only UI.
    ///
    /// The canvas carries no DOM semantics, so a visually hidden
    /// `role="status" aria-live="polite"` node announces status changes. This
    /// is additive: `body[data-gpui-proof]` is written just before this call
    /// and keeps its exact key=value; format. Only already-redacted status
    /// text is copied here — never the agent token.
    #[cfg(target_family = "wasm")]
    pub(super) fn sync_a11y_dom(&self, document: &web_sys::Document) {
        let Some(body) = document.body() else {
            return;
        };
        let element = match document.get_element_by_id(A11Y_LIVE_DOM_ID) {
            Some(element) => element,
            None => {
                let Ok(element) = document.create_element("div") else {
                    return;
                };
                if element.set_attribute("id", A11Y_LIVE_DOM_ID).is_err() {
                    return;
                }
                let _ = element.set_attribute("role", "status");
                let _ = element.set_attribute("aria-live", "polite");
                let _ = element.set_attribute("aria-atomic", "true");
                // Visually hidden but still in the accessibility tree.
                let _ = element.set_attribute(
                    "style",
                    "position:fixed;width:1px;height:1px;overflow:hidden;\
                     clip:rect(0 0 0 0);white-space:nowrap",
                );
                if body.append_child(&element).is_err() {
                    return;
                }
                element
            }
        };
        let text = a11y_live_text(
            self.dashboard.status(),
            is_stale(matches!(&self.source, DataSource::Live(_)), self.stale),
        );
        // Avoid re-announcing an unchanged message on every sample.
        if element.text_content().as_deref() != Some(text.as_str()) {
            let _ = element.set_text_content(Some(&text));
        }
    }

    /// Native builds have no DOM; the hook is a no-op there.
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn sync_proof_dom(&self) {}
}

/// Appends the refresh-interval field to the DOM proof string.
///
/// Additive only: existing `key=value;` pairs stay byte-for-byte identical, so
/// the headless-Chrome assertions keep parsing the hook. The value is a plain
/// millisecond count derived from the clamped sampler interval — it can never
/// carry user text or an agent token.
#[cfg(any(target_family = "wasm", test))]
pub(super) fn proof_with_interval(proof: &str, interval_ms: u64) -> String {
    format!("{proof}interval={interval_ms};")
}

/// Appends the last export format to the DOM proof string.
///
/// Additive only: the fixed `csv` / `json` / `none` value can never carry user
/// text, a hostname or the agent token, and every pre-existing `key=value;`
/// pair stays byte-for-byte identical.
#[cfg(any(target_family = "wasm", test))]
pub(super) fn proof_with_export(proof: &str, last_export: Option<ExportFormat>) -> String {
    let value = last_export.map(ExportFormat::proof_value).unwrap_or("none");
    format!("{proof}export={value};")
}

/// Appends the auth-failure re-entry marker to the DOM proof string.
///
/// Additive only: a plain `0` / `1` with no error text, token or endpoint, so
/// every pre-existing `key=value;` pair stays byte-for-byte identical and the
/// headless-Chrome parser keeps working.
#[cfg(any(target_family = "wasm", test))]
pub(super) fn proof_with_reconnect(proof: &str, required: bool) -> String {
    format!("{proof}reconnect={};", u8::from(required))
}

/// Appends the row-context-menu state to the DOM proof string.
///
/// Additive only: the value is one of four fixed identifiers (never a process
/// name, command or token), so every pre-existing `key=value;` pair stays
/// byte-for-byte identical and the headless-Chrome parser keeps working.
#[cfg(any(target_family = "wasm", test))]
pub(super) fn proof_with_menu(proof: &str, menu: MenuProof) -> String {
    format!("{proof}menu={};", menu.proof_value())
}

/// Fixed ASCII identifier for a filter preset in the DOM proof.
///
/// The Japanese chip label is intentionally *not* mirrored: a fixed identifier
/// keeps the `key=value;` grammar stable and can never carry user text, a
/// hostname or the agent token. Match is exhaustive so a newly added preset
/// forces this mapping to be updated.
#[cfg(any(target_family = "wasm", test))]
pub(super) fn preset_proof_value(id: FilterPresetId) -> &'static str {
    match id {
        FilterPresetId::All => "all",
        FilterPresetId::HighCpu => "high_cpu",
        FilterPresetId::HighMemory => "high_memory",
        FilterPresetId::LargeVirtualMemory => "large_virtual_memory",
        FilterPresetId::Running => "running",
    }
}

/// Appends the active filter preset to the DOM proof string.
///
/// Additive only: `none` or a fixed identifier from [`preset_proof_value`], so
/// every pre-existing `key=value;` pair stays byte-for-byte identical.
#[cfg(any(target_family = "wasm", test))]
pub(super) fn proof_with_preset(proof: &str, preset: Option<FilterPresetId>) -> String {
    let value = preset.map(preset_proof_value).unwrap_or("none");
    format!("{proof}preset={value};")
}

/// Appends the adaptive power / sampling / cgroup summary to the DOM proof.
///
/// Additive only: every value is a fixed ASCII identifier or a number, so no
/// agent-derived text, host name or token can enter the proof. The pre-existing
/// `key=value;` pairs remain byte-for-byte identical (R1-I10..I12).
#[cfg(any(target_family = "wasm", test))]
pub(super) fn proof_with_sampling(
    proof: &str,
    snapshot: Option<&SystemSnapshot>,
    effective_interval_ms: u64,
) -> String {
    let source = snapshot.map_or("none", |snapshot| snapshot.power.source.id());
    let profile = snapshot.map_or("none", |snapshot| snapshot.sampling.profile.id());
    let groups = snapshot.map_or(0, |snapshot| snapshot.cgroups.len());
    format!(
        "{proof}power={source};sampling={profile};sampling_ms={effective_interval_ms};cgroups={groups};"
    )
}

// In-memory copy of the `#token=` fragment value (wasm only).
//
// The fragment entry is removed from the address bar right after the token
// is read into memory (see `agent_config_from_url`), so later polls can no
// longer read it from the URL. This cache is what lets those polls keep
// presenting the same token; a freshly pasted `#token=` replaces it.
#[cfg(target_family = "wasm")]
thread_local! {
    static URL_FRAGMENT_TOKEN: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(target_family = "wasm")]
pub(super) fn cached_url_token() -> Option<String> {
    URL_FRAGMENT_TOKEN.with(|cache| cache.borrow().clone())
}

#[cfg(target_family = "wasm")]
pub(super) fn store_url_token(token: Option<String>) {
    URL_FRAGMENT_TOKEN.with(|cache| *cache.borrow_mut() = token);
}

/// Removes every `token` parameter from a URL fragment (without the `#`).
///
/// Remaining parameters keep their original order and encoding. Pure so the
/// scrubbing rule is testable on the native host.
pub(super) fn fragment_without_token(fragment: &str) -> String {
    fragment
        .split('&')
        .filter(|part| part.split('=').next().unwrap_or("") != "token")
        .collect::<Vec<_>>()
        .join("&")
}

/// Returns `href` with any `token` fragment parameter removed.
///
/// The `#` itself is dropped when no parameter remains. Pure so the URL
/// rewrite handed to `history.replaceState` is testable on the native host.
pub(super) fn url_without_fragment_token(href: &str) -> String {
    match href.split_once('#') {
        None => href.to_string(),
        Some((base, fragment)) => {
            let rest = fragment_without_token(fragment);
            if rest.is_empty() {
                base.to_string()
            } else {
                format!("{base}#{rest}")
            }
        }
    }
}

/// Rewrites the current URL without the `token` fragment parameter.
///
/// `replaceState` neither reloads nor adds a history entry, so the sampler
/// keeps running while the secret disappears from the address bar, from
/// screenshots and from anything that copies the visible URL.
#[cfg(target_family = "wasm")]
pub(super) fn scrub_url_fragment_token(location: &web_sys::Location) {
    let Ok(href) = location.href() else {
        return;
    };
    let scrubbed = url_without_fragment_token(&href);
    if scrubbed == href {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };
    let Ok(history) = window.history() else {
        return;
    };
    let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&scrubbed));
}

/// Reads `?agent=<url>#token=<token>` from the page URL.
///
/// The endpoint comes from the query string; the token comes from the URL
/// **fragment**, which browsers do not send to the server and do not include in
/// the `Referer` header. Right after the token is read into memory it is
/// scrubbed from the fragment with `history.replaceState`, so the secret does
/// not linger in the address bar; later polls reuse the in-memory copy (and a
/// newly pasted `#token=` replaces it). The token is only kept in memory: it
/// is never written to the DOM, the title, the console or the agent request URL.
pub(super) fn agent_config_from_url() -> Option<AgentConfig> {
    #[cfg(target_family = "wasm")]
    {
        let location = web_sys::window()?.location();
        let search = location.search().ok()?;
        if search.is_empty() {
            return None;
        }
        let params = web_sys::UrlSearchParams::new_with_str(&search).ok()?;
        let endpoint = params.get("agent")?;
        let endpoint = endpoint.trim().to_string();
        if endpoint.is_empty() {
            return None;
        }
        let fragment = location
            .hash()
            .ok()
            .and_then(|hash| hash.strip_prefix('#').map(str::to_string));
        let url_token = fragment.as_deref().and_then(|fragment| {
            web_sys::UrlSearchParams::new_with_str(fragment)
                .ok()
                .and_then(|params| params.get("token"))
        });
        // Read into memory first, then remove `token` from the address bar.
        // A token-less fragment reuses the memory copy so the per-cycle
        // config refresh does not mistake the scrubbed URL for "no token".
        let token = match url_token {
            Some(token) if !token.trim().is_empty() => {
                let token = Some(token);
                store_url_token(token.clone());
                token
            }
            _ => cached_url_token(),
        };
        if fragment
            .as_deref()
            .is_some_and(|fragment| fragment_without_token(fragment) != fragment)
        {
            scrub_url_fragment_token(&location);
        }
        Some(AgentConfig::new(endpoint, token))
    }
    #[cfg(not(target_family = "wasm"))]
    {
        None
    }
}
