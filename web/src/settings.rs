//! Browser settings storage (`localStorage`).
//!
//! The schema lives in [`tm_viewmodel::Settings`] so the browser and native
//! shells stay compatible; this module only owns the storage medium.
//!
//! Only presentation preferences are stored (refresh interval, sort, details
//! panel). Process data, filters, tokens and host names are never persisted.
//!
//! `localStorage` access can fail (private mode, disabled storage, quota); every
//! failure degrades to defaults / a silent skip rather than a panic, because
//! losing a preference must never break the UI.
//!
//! Storage compatibility (R2-D01 / R5-D02 / R3-U02): a load keeps the raw JSON
//! object so a later save re-emits fields written by a newer shell and never
//! downgrades a newer `version`. Corrupt input is quarantined under a sibling
//! `*.corrupt.<timestamp>` key before defaults are installed, then yields a
//! fixed, redacted [`SettingsNotice`] plus, on wasm, a separate DOM notice
//! node. A later clean load clears both the queued notice and the DOM node.
//! Neither the `body[data-gpui-proof]` hook nor the existing `aria-live`
//! mirror is touched.
//!
//! Schema-version compatibility policy (R2X-D3), identical in the native shell:
//!
//! - **Backward**: a file from an older build (or with no `version`) is read with
//!   `#[serde(default)]` fallbacks for fields that did not exist yet, and its
//!   in-memory version is raised to the current `SETTINGS_VERSION`. The next save
//!   writes that current version, migrating the file forward.
//! - **Forward**: a file from a newer build keeps its greater numeric `version`
//!   and every unknown field in the raw object. Neither load nor save downgrades
//!   it; unrecognised fields round-trip untouched even if this build cannot
//!   interpret them.
//! - **Opaque version**: a `version` that is not a non-negative integer (string,
//!   fractional, negative, or larger than `u32::MAX`) is never interpreted or
//!   rewritten. It is written back verbatim so a newer shell still recognises
//!   its own schema; normalising it here would be a silent downgrade.
//! - **Corruption**: only malformed JSON or a wrong type in a *known* field
//!   (other than `version`) falls back to defaults with a fixed redacted notice.
//!
//! Cross-tab writes (HA-WEBMERGE): `localStorage` has no atomic
//! compare-and-swap. A naive "load then write the whole document" pair from two
//! tabs can interleave, and whichever tab saves last silently drops the other
//! tab's field. The chosen design is therefore **diff merge + storage sync**:
//! a save starts from the document re-read immediately before the write and
//! overwrites only the known fields whose value actually changed since the last
//! load/save ([`LAST_LOADED`]); the shell's `storage` listener mirrors a remote
//! write back into the UI so the next diff is computed against fresh state.
//! Unknown fields and the highest `version` always come from the re-read value.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use tm_viewmodel::{
    CORRUPT_BACKUP_LIMIT, MAX_SETTINGS_BYTES, Settings, SettingsDocument, merged_map_with_baseline,
    parse_document as parse_shared_document, strip_bom,
};
// Re-exported so callers can use one canonical notice type from this module. The
// shape and redaction contract come from `tm_viewmodel::settings_policy`; only
// the fixed wording and the save-failure announcement guard stay in this shell.
pub use tm_viewmodel::SettingsNotice;

/// Key used in `localStorage`.
pub const STORAGE_KEY: &str = "gpui-task-manager.settings";

/// DOM id of the additive configuration-notice node.
///
/// It is deliberately distinct from `body[data-gpui-proof]` and the shell's
/// `status-live` mirror so the CDP proof hook and redaction path stay intact.
pub const SETTINGS_NOTICE_DOM_ID: &str = "gpui-settings-notice";

/// Prefix of the `localStorage` key that quarantines a corrupt settings value.
///
/// The native shell renames a corrupt file to `*.corrupt-<nanos>`; the browser
/// equivalent is a sibling key with this prefix and a hex timestamp, so the
/// offending bytes survive for diagnosis without blocking a clean reload.
pub const CORRUPT_BACKUP_KEY_PREFIX: &str = "gpui-task-manager.settings.corrupt.";

/// Fixed, redacted text shown when a stored settings value is corrupt.
///
/// The offending bytes are preserved under a key ending in
/// `.corrupt.<timestamp>` before defaults are installed. Only that fixed
/// suffix is named here: no key namespace, path, host name or token is echoed.
pub const NOTICE_CORRUPT: &str = "保存された設定を読み込めませんでした。破損した設定は末尾が .corrupt.<timestamp> の別キーへ退避し、既定値で起動します。退避物には保持上限があり、復元手順は README.md を参照してください。";

/// Fixed, redacted text shown when persisting settings fails.
///
/// Published to the additive notice node and queued in `PENDING_NOTICE`, so the
/// shell can also copy it into the status bar without shell-side changes
/// (C2-SETTINGS). It never contains a path, token or storage error detail.
pub const NOTICE_SAVE_FAILED: &str =
    "設定を保存できませんでした。ブラウザのストレージ設定（容量・権限）を確認してください";
/// Fixed, redacted text shown when a concurrent tab edited the same field.
pub const NOTICE_SAVE_CONFLICT: &str =
    "他のタブでの設定変更と競合したため、この変更で上書きしました。";

/// 更新間隔の UI プリセット（ミリ秒）。ネイティブ版と同じ 4 段階を使う。
///
/// ここで定義してシェルから参照することで、ボタンの候補と保存される
/// `settings.interval_ms` がずれないようにする。値はすべて
/// [`tm_viewmodel::MIN_REFRESH_INTERVAL`]〜[`tm_viewmodel::MAX_REFRESH_INTERVAL`] の範囲内。
pub const INTERVAL_PRESETS_MS: [u64; 4] = [500, 1_000, 2_000, 5_000];

/// 更新間隔プリセットの表示ラベル（ネイティブ版と同じ表記）。
pub fn interval_label(interval_ms: u64) -> String {
    match interval_ms {
        500 => "0.5s".to_string(),
        1_000 => "1s".to_string(),
        2_000 => "2s".to_string(),
        5_000 => "5s".to_string(),
        other => format!("{other}ms"),
    }
}

/// Builds the corrupt-load notice from this shell's fixed redacted text.
fn corrupt_notice() -> SettingsNotice {
    SettingsNotice::new(NOTICE_CORRUPT)
}

/// Builds the save-failure notice from this shell's fixed redacted text.
fn save_failed_notice() -> SettingsNotice {
    SettingsNotice::new(NOTICE_SAVE_FAILED)
}

static LAST_LOADED: Mutex<Option<serde_json::Map<String, serde_json::Value>>> = Mutex::new(None);
static PENDING_NOTICE: Mutex<Option<SettingsNotice>> = Mutex::new(None);
static SAVE_CONFLICT: AtomicBool = AtomicBool::new(false);

/// Returns and clears whether the last save overwrote a concurrent edit to the
/// same known field (`SAVE_CONFLICT`).
pub fn take_save_conflict() -> bool {
    SAVE_CONFLICT.swap(false, Ordering::AcqRel)
}

fn has_same_field_conflict(
    settings: &Settings,
    baseline: Option<&serde_json::Map<String, serde_json::Value>>,
    stored: Option<&str>,
) -> bool {
    let Some(base) = baseline else {
        return false;
    };
    let Some(raw_text) = stored else {
        return false;
    };
    let Ok(serde_json::Value::Object(disk)) =
        serde_json::from_str::<serde_json::Value>(strip_bom(raw_text))
    else {
        return false;
    };
    let mut effective = settings.clone();
    if effective.version <= tm_viewmodel::SETTINGS_VERSION {
        effective.interval_ms = effective.interval_ms.clamp(
            tm_viewmodel::MIN_REFRESH_INTERVAL.as_millis() as u64,
            tm_viewmodel::MAX_REFRESH_INTERVAL.as_millis() as u64,
        );
    }
    let Ok(serde_json::Value::Object(ours)) = serde_json::to_value(effective) else {
        return false;
    };
    for (key, ours_val) in ours {
        if key == "version" {
            continue;
        }
        if let (Some(base_val), Some(disk_val)) = (base.get(&key), disk.get(&key))
            && &ours_val != base_val
            && disk_val != base_val
            && &ours_val != disk_val
        {
            return true;
        }
    }
    false
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Returns the `localStorage` handle, if the browser exposes one.
fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// Builds a collision-free quarantine key for a value backed up at `nanos`.
///
/// `existing` is the snapshot of `localStorage` keys taken immediately before
/// the write. The plain `prefix + hex(nanos)` key is used when free; when it is
/// already taken (a second tab, or an earlier quarantine in the same
/// millisecond — `web-time` only has millisecond resolution) a numeric `-N`
/// suffix is appended until a free key is found.
///
/// Judgment (EC-BACKUP): an in-process monotonic counter was rejected because
/// it cannot see keys another tab wrote and would add shared state that races
/// on startup. Reusing the `-N` form already parsed by
/// [`corrupt_backup_sort_key`] activates that previously dead logic, keeps the
/// key self-describing and correctly ordered by the existing retention sweep,
/// and needs no extra state. A failed enumeration arrives here as an empty
/// slice, i.e. the unsuffixed fallback key.
///
/// Pure and timestamp/key-injected so the format stays testable without a
/// browser; [`quarantine_corrupt_with`] supplies the real storage snapshot.
#[cfg(any(target_family = "wasm", test))]
fn corrupt_backup_key(nanos: u128, existing: &[String]) -> String {
    let base = format!("{CORRUPT_BACKUP_KEY_PREFIX}{nanos:016x}");
    if !existing.iter().any(|key| key == &base) {
        return base;
    }
    // At most `existing.len()` candidates can be occupied, so the bounded range
    // always contains a free suffix; no unbounded loop is needed.
    for suffix in 1..=(existing.len() as u64 + 1) {
        let candidate = format!("{base}-{suffix}");
        if !existing.iter().any(|key| key == &candidate) {
            return candidate;
        }
    }
    unreachable!("bounded suffix search always finds a free key")
}

/// Wall-clock nanoseconds since the Unix epoch, used to keep quarantine keys
/// distinct. `0` is a safe fallback when the clock is unavailable.
#[cfg(target_family = "wasm")]
fn now_nanos() -> u128 {
    let ms = web_sys::js_sys::Date::now();
    if ms.is_finite() && ms >= 0.0 {
        (ms as u128).saturating_mul(1_000_000)
    } else {
        0
    }
}

/// Describes the two writes that quarantine a corrupt value: the backup key to
/// preserve the offending bytes under, and the default JSON to install at the
/// primary key so a reload no longer sees the corrupt document.
#[cfg(any(target_family = "wasm", test))]
fn quarantine_writes(nanos: u128, existing: &[String]) -> (String, String) {
    let default = serde_json::to_string(&Settings::default())
        .expect("Settings always serializes to a JSON object");
    (corrupt_backup_key(nanos, existing), default)
}

/// Sort key for a quarantine key: fixed-width timestamp, then the numeric
/// `-N` collision suffix.
///
/// Only keys with the exact prefix and a hex timestamp of at least 16 digits
/// are eligible, so an unrelated `localStorage` entry is never removed by the
/// retention sweep. The 16-digit minimum is the current epoch-nanos width;
/// accepting longer hex strings keeps the retention cap effective if the
/// clock ever yields a value beyond `u64` (R1-FWDCOMPAT).
#[cfg(any(target_family = "wasm", test))]
fn corrupt_backup_sort_key(key: &str) -> Option<(String, u64)> {
    let rest = key.strip_prefix(CORRUPT_BACKUP_KEY_PREFIX)?;
    let (timestamp, suffix) = match rest.split_once('-') {
        Some((timestamp, suffix)) => (timestamp, suffix.parse::<u64>().ok()?),
        None => (rest, 0),
    };
    if timestamp.len() < 16 || !timestamp.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((timestamp.to_string(), suffix))
}

/// Quarantines `raw` through an injected writer and returns the backup key.
///
/// `write` returns `true` on success. A failed backup never blocks installing
/// the defaults at [`STORAGE_KEY`] (the native shell still starts in that case).
/// After a successful quarantine, only the newest [`CORRUPT_BACKUP_LIMIT`]
/// backups are kept; enumeration/removal failures are ignored so cleanup never
/// blocks startup either.
#[cfg(any(target_family = "wasm", test))]
fn quarantine_corrupt_with(
    raw: &str,
    nanos: u128,
    mut write: impl FnMut(&str, &str) -> bool,
    keys: impl Fn() -> Vec<String>,
    remove: impl Fn(&str),
) -> String {
    // Snapshot the namespace before choosing the key. `keys()` is the injected
    // storage enumeration; on wasm it uses `Storage::length`/`key`, whose
    // failures already degrade to an empty snapshot (see `quarantine_corrupt`).
    let existing = keys();
    let (backup_key, default_json) = quarantine_writes(nanos, &existing);
    let backed_up = write(&backup_key, raw);
    let _ = write(STORAGE_KEY, &default_json);
    if backed_up {
        let mut backups: Vec<String> = keys()
            .into_iter()
            .filter(|key| corrupt_backup_sort_key(key).is_some())
            .collect();
        backups.sort_by_key(|key| corrupt_backup_sort_key(key));
        for key in backups.into_iter().rev().skip(CORRUPT_BACKUP_LIMIT) {
            remove(&key);
        }
    }
    backup_key
}

/// Browser-backed [`quarantine_corrupt_with`]: mirrors the native shell's
/// "move the corrupt file aside before the next save" step in `localStorage`.
#[cfg(target_family = "wasm")]
fn quarantine_corrupt(raw: &str) {
    let Some(storage) = storage() else {
        return;
    };
    let key = quarantine_corrupt_with(
        raw,
        now_nanos(),
        |key, value| storage.set_item(key, value).is_ok(),
        || {
            (0..storage.length().unwrap_or(0))
                .filter_map(|index| storage.key(index).ok().flatten())
                .collect()
        },
        |key| {
            let _ = storage.remove_item(key);
        },
    );
    // The key is a fixed namespace plus a timestamp; `raw` is never logged.
    log::warn!("破損設定を退避しました: {key}");
}

/// Native builds have no `localStorage`; the quarantine is a no-op there.
#[cfg(not(target_family = "wasm"))]
fn quarantine_corrupt(_raw: &str) {}

/// Parses a persisted JSON document, applying the shared size cap first.
///
/// `localStorage` quotas are browser-dependent (commonly around 5 MiB per
/// origin, shared by every key), so a value near [`MAX_SETTINGS_BYTES`] is not a
/// legitimate preference document even if the browser accepts it. Over-limit
/// values take the ordinary quarantine + redacted-notice path. `str::len`
/// counts bytes, matching the native on-disk byte cap. The BOM handling,
/// clamping, version interpretation and raw-object round-trip are the shared
/// policy in `tm_viewmodel::settings_policy` (C2-SETTINGSSHARE).
fn parse_document(text: &str) -> Option<SettingsDocument> {
    if (text.len() as u64) > MAX_SETTINGS_BYTES {
        return None;
    }
    parse_shared_document(text)
}

/// Test-only shorthand for the overwrite-all case (no baseline available).
///
/// Production saves use [`merged_map_with_baseline`] directly so concurrent
/// known-field edits survive; regressions that exercise the older contract call
/// this wrapper.
#[cfg(test)]
fn merged_map(
    settings: &Settings,
    raw: Option<&serde_json::Map<String, serde_json::Value>>,
) -> serde_json::Map<String, serde_json::Value> {
    merged_map_with_baseline(settings, None, raw)
}

/// Pure, baseline-injected variant of [`merged_for_save`] so tests can model two
/// tabs without depending on the process-wide [`LAST_LOADED`] state.
///
/// The three-way diff is the shared `tm_viewmodel::merged_map_with_baseline`:
/// an untouched known field keeps the value re-read from storage, and a field
/// the destination dropped is restored from ours (HA-WEBMERGE / C2-SETTINGSSHARE).
fn merged_for_save_inner(
    settings: &Settings,
    stored: Option<&str>,
    baseline: Option<&serde_json::Map<String, serde_json::Value>>,
) -> serde_json::Map<String, serde_json::Value> {
    let raw = stored
        // Ignore an oversized re-read value just like the load path does: it is
        // not a usable merge base, so fall back to the in-memory baseline.
        .filter(|text| (text.len() as u64) <= MAX_SETTINGS_BYTES)
        .and_then(|text| serde_json::from_str::<serde_json::Value>(strip_bom(text)).ok())
        .and_then(|value| value.as_object().cloned())
        .or_else(|| baseline.cloned());
    merged_map_with_baseline(settings, baseline, raw.as_ref())
}

/// Raw-injected loading, shared by [`load_with_notice`] and the tests
/// (no browser needed).
fn load_from_raw(raw: Option<&str>) -> Settings {
    let Some(raw) = raw else {
        // No stored value is the healthy "missing" state: clear any stale
        // notice from an earlier corrupt load, as the native shell does.
        *lock(&LAST_LOADED) = None;
        *lock(&PENDING_NOTICE) = None;
        clear_notice_dom();
        return Settings::default();
    };
    match parse_document(raw) {
        Some(document) => {
            *lock(&LAST_LOADED) = Some(document.raw);
            *lock(&PENDING_NOTICE) = None;
            // Same path as the notice clear: a healthy load must not leave the
            // corrupt notice node on screen (AC-WEBSETTINGS).
            clear_notice_dom();
            document.settings
        }
        None => {
            quarantine_corrupt(raw);
            let notice = corrupt_notice();
            *lock(&LAST_LOADED) = None;
            *lock(&PENDING_NOTICE) = Some(notice.clone());
            log::warn!("保存された設定を読み込めません（既定値を使います）");
            publish_notice_dom(&notice);
            Settings::default()
        }
    }
}

/// Loads settings and returns the pending configuration notice, if any.
pub fn load_with_notice() -> (Settings, Option<SettingsNotice>) {
    load_from_raw_with_notice(
        storage()
            .and_then(|storage| storage.get_item(STORAGE_KEY).ok().flatten())
            .as_deref(),
    )
}

/// Raw-injected variant of [`load_with_notice`], also used by the tests.
fn load_from_raw_with_notice(raw: Option<&str>) -> (Settings, Option<SettingsNotice>) {
    let settings = load_from_raw(raw);
    (settings, take_pending_notice())
}

/// Takes the redacted notice recorded by the last [`load_with_notice`], if any.
pub fn take_pending_notice() -> Option<SettingsNotice> {
    lock(&PENDING_NOTICE).take()
}

/// Writes a fixed, redacted notice into a dedicated DOM node.
///
/// The node is additive: it never writes `body[data-gpui-proof]` and never
/// touches the shell's `status-live` mirror, so the CDP hook and the existing
/// `aria-live` / redaction contract keep working.
#[cfg(target_family = "wasm")]
fn publish_notice_dom(notice: &SettingsNotice) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let Some(body) = document.body() else {
        return;
    };
    let element = match document.get_element_by_id(SETTINGS_NOTICE_DOM_ID) {
        Some(element) => element,
        None => {
            let Ok(element) = document.create_element("div") else {
                return;
            };
            if element.set_attribute("id", SETTINGS_NOTICE_DOM_ID).is_err() {
                return;
            }
            let _ = element.set_attribute("role", "alert");
            let _ = element.set_attribute(
                "style",
                "position:fixed;top:8px;left:8px;z-index:9999;max-width:min(560px,90vw);\
                 padding:8px 12px;background:#3a1f1f;color:#ffd7d7;border:1px solid #a33;\
                 border-radius:6px;font:13px/1.4 sans-serif",
            );
            if body.append_child(&element).is_err() {
                return;
            }
            element
        }
    };
    // The text is a fixed constant, so no path, token or host name is echoed.
    if element.text_content().as_deref() != Some(notice.text.as_str()) {
        element.set_text_content(Some(&notice.text));
    }
}

/// Native builds have no DOM; notice publication is a no-op there.
#[cfg(not(target_family = "wasm"))]
fn publish_notice_dom(_notice: &SettingsNotice) {}

/// Removes the additive notice DOM node on a healthy load.
///
/// A corrupt load publishes a fixed notice into this node; leaving it behind
/// after settings later load cleanly would show a stale error indefinitely.
/// This runs on exactly the path that clears `PENDING_NOTICE` (AC-WEBSETTINGS).
#[cfg(target_family = "wasm")]
fn clear_notice_dom() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    if let Some(element) = document.get_element_by_id(SETTINGS_NOTICE_DOM_ID) {
        element.remove();
    }
}

/// Native builds have no DOM; clearing the notice node is a no-op there.
#[cfg(not(target_family = "wasm"))]
fn clear_notice_dom() {}

/// Parses a persisted settings string, falling back to defaults on bad JSON.
///
/// Kept pure so the fallback path can be tested without a browser context.
fn parse_saved(raw: &str) -> Settings {
    match parse_document(raw) {
        Some(document) => document.settings,
        None => {
            log::warn!("保存された設定を読み込めません（既定値を使います）: 不正な JSON");
            Settings::default()
        }
    }
}

/// Builds the JSON object to persist from the value currently in `localStorage`.
///
/// `stored` is the value re-read immediately before the write, so another tab
/// that wrote a newer `version`, extra fields, or a different known field after
/// our load cannot be rolled back by this save (C2-SETTINGS / HA-WEBMERGE).
/// Only known fields that differ from [`LAST_LOADED`] are applied; that
/// snapshot is also the fallback for an unreadable destination. A full CAS is
/// impossible with `localStorage`, which is why the diff is paired with the
/// shell's `storage` reload rather than treated as a transaction.
fn merged_for_save(
    settings: &Settings,
    stored: Option<&str>,
) -> serde_json::Map<String, serde_json::Value> {
    let baseline = lock(&LAST_LOADED).clone();
    merged_for_save_inner(settings, stored, baseline.as_ref())
}

/// Whether a save failure may replace the currently queued notice.
///
/// A corrupt load and a failed save are both persistent errors, but the
/// corrupt notice carries the quarantine / recovery guidance and must win when
/// both happen back-to-back (e.g. the first write after quarantine fails). Any
/// other state — no notice or a transient one — may be replaced.
fn should_announce_save_failure(current: Option<&SettingsNotice>) -> bool {
    !current.is_some_and(|notice| notice.is_error && notice.persistent)
}

/// Records a fixed, redacted save-failure notice and publishes it to the DOM
/// node. The shell can drain `PENDING_NOTICE` later without any shell change;
/// the DOM node shows the failure immediately (C2-SETTINGS).
///
/// A persistent pending notice (normally the corrupt-load notice) is kept
/// intact in both places: a save failure immediately after quarantine must not
/// erase the recovery guidance from `PENDING_NOTICE` or the DOM node.
fn record_save_failure() {
    let notice = {
        let mut pending = lock(&PENDING_NOTICE);
        if !should_announce_save_failure(pending.as_ref()) {
            // Do not republish either: the DOM node already carries the fixed
            // corrupt text, and overwriting it would lose the same notice.
            return;
        }
        let notice = save_failed_notice();
        *pending = Some(notice.clone());
        notice
    };
    publish_notice_dom(&notice);
}

/// Parses a [`Settings`] value from a stored JSON baseline map.
pub(crate) fn settings_from_baseline(
    baseline: &serde_json::Map<String, serde_json::Value>,
) -> Option<Settings> {
    serde_json::from_value::<Settings>(serde_json::Value::Object(baseline.clone()))
        .ok()
        .map(Settings::normalized)
}

/// Returns the [`Settings`] parsed from the latest loaded or saved baseline, if any.
pub fn last_loaded_settings() -> Option<Settings> {
    let baseline = lock(&LAST_LOADED).clone()?;
    settings_from_baseline(&baseline)
}

#[cfg(test)]
pub(crate) fn test_parse_document(text: &str) -> Option<SettingsDocument> {
    parse_document(text)
}

#[cfg(test)]
pub(crate) fn test_merged_for_save(
    settings: &Settings,
    stored: Option<&str>,
    baseline: Option<&serde_json::Map<String, serde_json::Value>>,
) -> serde_json::Map<String, serde_json::Value> {
    merged_for_save_inner(settings, stored, baseline)
}

/// Persists settings. Returns an error message on failure so the caller can
/// surface it, but callers are free to ignore it.
///
/// Unknown fields and the newest `version` written by any tab are preserved,
/// and known fields another tab changed are kept unless this caller explicitly
/// edited them since its last load/save (HA-WEBMERGE). A failure also queues a
/// redacted notice for the status bar / notice node; a success leaves any
/// existing notice untouched.
pub fn save(settings: &Settings) -> Result<(), String> {
    let result = (|| {
        let storage = storage().ok_or_else(|| "localStorage を利用できません".to_string())?;
        // Re-read first: a parallel tab may have changed the stored value since
        // this process loaded it, and that newest value drives max(version).
        let stored = storage.get_item(STORAGE_KEY).ok().flatten();
        let baseline = lock(&LAST_LOADED).clone();
        if has_same_field_conflict(settings, baseline.as_ref(), stored.as_deref()) {
            SAVE_CONFLICT.store(true, Ordering::Release);
        }
        let map = merged_for_save_inner(settings, stored.as_deref(), baseline.as_ref());
        let json = serde_json::to_string(&map)
            .map_err(|error| format!("設定を JSON に変換できません: {error}"))?;
        storage
            .set_item(STORAGE_KEY, &json)
            .map_err(|_| "設定を保存できません（ストレージ容量または権限）".to_string())?;
        *lock(&LAST_LOADED) = Some(map);
        Ok(())
    })();
    if result.is_err() {
        record_save_failure();
    } else {
        // A later successful save supersedes the earlier failure notice.
        // Leaving PENDING_NOTICE queued would make the next persist_settings
        // re-set the same persistent status even though storage now works, and
        // the DOM notice node would survive until a page reload (R1-FRESH).
        *lock(&PENDING_NOTICE) = None;
        clear_notice_dom();
    }
    result
}

/// Inserts or updates a single unknown field in `localStorage` without
/// disturbing other keys.
#[allow(dead_code)]
pub fn save_unknown_field(key: &str, value: serde_json::Value) -> Result<(), String> {
    let storage = storage().ok_or_else(|| "localStorage を利用できません".to_string())?;
    let mut map = storage
        .get_item(STORAGE_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(strip_bom(&raw)).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    map.insert(key.to_string(), value);
    let json = serde_json::to_string(&map)
        .map_err(|error| format!("設定を JSON に変換できません: {error}"))?;
    storage
        .set_item(STORAGE_KEY, &json)
        .map_err(|_| "設定を保存できません（ストレージ容量または権限）".to_string())
}

/// Raises the persisted `version` monotonically in `localStorage`.
#[allow(dead_code)]
pub fn save_version(version: u32) -> Result<(), String> {
    let storage = storage().ok_or_else(|| "localStorage を利用できません".to_string())?;
    let mut map = storage
        .get_item(STORAGE_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(strip_bom(&raw)).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    match map.get("version") {
        Some(existing) => {
            if let Some(stored) = existing.as_u64().and_then(|v| u32::try_from(v).ok()) {
                map.insert(
                    "version".to_string(),
                    serde_json::Value::from(stored.max(version)),
                );
            }
        }
        None => {
            map.insert("version".to_string(), serde_json::Value::from(version));
        }
    }
    let json = serde_json::to_string(&map)
        .map_err(|error| format!("設定を JSON に変換できません: {error}"))?;
    storage
        .set_item(STORAGE_KEY, &json)
        .map_err(|_| "設定を保存できません（ストレージ容量または権限）".to_string())
}

#[cfg(test)]
mod tests;
