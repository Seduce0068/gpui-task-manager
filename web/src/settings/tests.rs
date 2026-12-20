use super::*;
use tm_core::{SortDirection, SortKey, SortSpec};

// Tests that touch the process-wide PENDING_NOTICE must not interleave.
static NOTICE_TEST_LOCK: Mutex<()> = Mutex::new(());

/// In-memory stand-in for `localStorage`, shared by the quarantine tests.
#[derive(Default)]
struct MemoryStorage {
    entries: std::cell::RefCell<std::collections::HashMap<String, String>>,
    writes: std::cell::RefCell<Vec<(String, String)>>,
}

impl MemoryStorage {
    fn write(&self, key: &str, value: &str) -> bool {
        self.writes
            .borrow_mut()
            .push((key.to_string(), value.to_string()));
        self.entries
            .borrow_mut()
            .insert(key.to_string(), value.to_string());
        true
    }

    fn keys(&self) -> Vec<String> {
        self.entries.borrow().keys().cloned().collect()
    }

    fn remove(&self, key: &str) {
        self.entries.borrow_mut().remove(key);
    }
}

#[test]
fn storage_key_is_namespaced() {
    assert!(STORAGE_KEY.starts_with("gpui-task-manager."));
}

#[test]
fn json_round_trip_matches_the_shared_schema() {
    let settings = Settings {
        version: tm_viewmodel::SETTINGS_VERSION,
        interval_ms: 2_000,
        sort: SortSpec {
            key: SortKey::Name,
            direction: SortDirection::Ascending,
        },
        details_visible: false,
        tree_view: false,
        theme: tm_viewmodel::Theme::Dark,
        show_app_icons: false,
        group_by_type: false,
        chart_style: tm_viewmodel::ChartStyle::Pie,
    };
    let json = serde_json::to_string(&settings).expect("serialize");
    let restored: Settings = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(restored, settings);
}

#[test]
fn future_fields_are_ignored_and_version_normalised() {
    // A newer shell may write fields this build does not know. `#[serde(default)]`
    // must let us read them without losing the known values.
    let raw = r#"{"version":1,"interval_ms":1500,"future_flag":42}"#;
    let settings = parse_saved(raw);
    assert_eq!(settings.interval_ms, 1_500);
    assert_eq!(settings.version, tm_viewmodel::SETTINGS_VERSION);
    assert_eq!(settings.theme, tm_viewmodel::Theme::Dark);
}

#[test]
fn corrupt_json_falls_back_to_defaults() {
    let settings = parse_saved("{ not json");
    assert_eq!(settings.interval_ms, 1_000);
    assert_eq!(settings.version, tm_viewmodel::SETTINGS_VERSION);
    assert!(settings.details_visible);
}

#[test]
fn bom_prefixed_settings_load_without_a_corrupt_notice() {
    let _guard = lock(&NOTICE_TEST_LOCK);
    let raw = "\u{feff}{\"version\":9,\"interval_ms\":1500,\"future_flag\":42}";
    let document = parse_document(raw).expect("BOM-prefixed JSON must parse");
    assert_eq!(document.settings.version, 9);
    assert_eq!(document.settings.interval_ms, 1_500);
    assert_eq!(
        document.raw.get("future_flag"),
        Some(&serde_json::json!(42))
    );

    let (settings, notice) = load_from_raw_with_notice(Some(raw));
    assert_eq!(settings.interval_ms, 1_500);
    assert_eq!(notice, None, "a BOM must not be treated as corruption");
}

#[test]
fn oversized_stored_value_is_treated_as_corrupt() {
    let _guard = lock(&NOTICE_TEST_LOCK);
    let raw = format!(
        "{{\"version\":9,\"interval_ms\":1500,\"pad\":\"{}\"}}",
        "x".repeat(MAX_SETTINGS_BYTES as usize)
    );
    assert!(
        parse_document(&raw).is_none(),
        "oversized value must be rejected"
    );
    let (settings, notice) = load_from_raw_with_notice(Some(&raw));
    assert_eq!(settings, Settings::default());
    assert!(
        notice.is_some(),
        "oversized value must yield a corrupt notice"
    );

    // An oversized re-read value must not feed the save merge either.
    let map = merged_for_save_inner(&Settings::default(), Some(&raw), None);
    assert_ne!(map.get("version"), Some(&serde_json::json!(9)));
    assert!(!map.contains_key("pad"));
}

#[test]
fn stored_values_are_clamped() {
    let restored: Settings = serde_json::from_str(r#"{"interval_ms":1}"#).expect("parse");
    let restored = restored.normalized();
    assert_eq!(
        restored.interval_ms,
        tm_viewmodel::MIN_REFRESH_INTERVAL.as_millis() as u64
    );
}

#[test]
fn interval_presets_are_supported_and_distinct() {
    let minimum = tm_viewmodel::MIN_REFRESH_INTERVAL.as_millis() as u64;
    let maximum = tm_viewmodel::MAX_REFRESH_INTERVAL.as_millis() as u64;
    for (index, &millis) in INTERVAL_PRESETS_MS.iter().enumerate() {
        assert!(
            (minimum..=maximum).contains(&millis),
            "preset {millis} is outside the sampler range"
        );
        // 正規化で値が変わらない = ボタンの表示値と保存値が一致する。
        let normalized = Settings {
            interval_ms: millis,
            ..Settings::default()
        }
        .normalized();
        assert_eq!(normalized.interval_ms, millis);
        for &other in &INTERVAL_PRESETS_MS[index + 1..] {
            assert_ne!(millis, other, "presets must be unique");
        }
    }
}

#[test]
fn interval_preset_round_trips_through_persisted_json() {
    // UI で選んだ更新間隔が localStorage の JSON を往復しても保たれること。
    for &millis in &INTERVAL_PRESETS_MS {
        let settings = Settings {
            interval_ms: millis,
            ..Settings::default()
        }
        .normalized();
        let json = serde_json::to_string(&settings).expect("serialize");
        assert_eq!(parse_saved(&json).interval_ms, millis);
    }
}

#[test]
fn interval_labels_match_the_native_shell() {
    assert_eq!(interval_label(500), "0.5s");
    assert_eq!(interval_label(1_000), "1s");
    assert_eq!(interval_label(2_000), "2s");
    assert_eq!(interval_label(5_000), "5s");
    assert_eq!(interval_label(1_234), "1234ms");
}

#[test]
fn future_schema_version_is_preserved_but_old_versions_are_upgraded() {
    let document = parse_document(r#"{"version":9,"interval_ms":1500}"#).expect("future version");
    assert_eq!(document.settings.version, 9);
    let document = parse_document(r#"{"version":1,"interval_ms":1500}"#).expect("old version");
    assert_eq!(document.settings.version, tm_viewmodel::SETTINGS_VERSION);
}

#[test]
fn unknown_fields_and_future_version_survive_a_load_save_round_trip() {
    let raw = r#"{"version":9,"interval_ms":1500,"future_flag":42,"future_nested":{"a":[1,2]}}"#;
    let document = parse_document(raw).expect("parse document");
    assert_eq!(document.settings.version, 9);

    // シェルは現在版の Settings を組み立てて save する。読み込んだ document の
    // 未知フィールドと将来版が上書きされないことを固定する。
    let caller = Settings {
        version: tm_viewmodel::SETTINGS_VERSION,
        ..document.settings.clone()
    };
    let map = merged_map(&caller, Some(&document.raw));
    let json = serde_json::to_string(&map).expect("serialize");
    let reloaded = parse_document(&json).expect("reload document");
    assert_eq!(
        reloaded.settings.version, 9,
        "future version was downgraded"
    );
    assert_eq!(
        reloaded.raw.get("future_flag"),
        Some(&serde_json::json!(42))
    );
    assert_eq!(
        reloaded.raw.get("future_nested"),
        Some(&serde_json::json!({"a": [1, 2]}))
    );
}

#[test]
fn save_merges_against_the_freshly_reread_stored_value() {
    // Another tab may have changed localStorage after this process loaded.
    // The value passed to the merge is the one re-read immediately before
    // the write, and it must drive both `max(version)` and unknown field
    // preservation (C2-SETTINGS). The pure, baseline-injected variant keeps
    // this assertion independent of the process-wide `LAST_LOADED` state.
    let caller = Settings {
        version: tm_viewmodel::SETTINGS_VERSION,
        interval_ms: 2_000,
        ..Settings::default()
    };
    let latest = r#"{"version":11,"interval_ms":1500,"newer_only":{"x":2}}"#;
    let map = merged_for_save_inner(&caller, Some(latest), None);
    let json = serde_json::to_string(&map).expect("serialize");
    let reloaded = parse_document(&json).expect("reload document");
    assert_eq!(
        reloaded.settings.version, 11,
        "freshly read version must not be downgraded"
    );
    assert_eq!(reloaded.settings.interval_ms, 2_000);
    assert_eq!(
        reloaded.raw.get("newer_only"),
        Some(&serde_json::json!({"x": 2}))
    );

    // A different `stored` value yields a different result: the merge is
    // driven by the current contents, not a snapshot taken at load time.
    let stale = r#"{"version":9,"interval_ms":1500,"stale_only":1}"#;
    let stale_map = merged_for_save_inner(&caller, Some(stale), None);
    assert_eq!(stale_map.get("version"), Some(&serde_json::json!(9)));
    assert!(stale_map.contains_key("stale_only"));
    assert!(!stale_map.contains_key("newer_only"));

    // If the newest value has a lower version, max(that, current) wins -
    // an old in-memory version must not be resurrected.
    let downgraded = r#"{"version":1,"interval_ms":1500,"fresh_only":2}"#;
    let map = merged_for_save_inner(&caller, Some(downgraded), None);
    assert_eq!(
        map.get("version"),
        Some(&serde_json::json!(tm_viewmodel::SETTINGS_VERSION))
    );
    assert_eq!(map.get("fresh_only"), Some(&serde_json::json!(2)));
    assert!(!map.contains_key("stale_only"));
}

#[test]
fn two_tab_sequential_saves_keep_both_interval_and_theme() {
    // HA-WEBMERGE acceptance: tab A changes interval, tab B changes theme.
    // Both edits must survive even though each tab re-reads and rewrites the
    // same single localStorage key.
    let initial = r#"{"version":2,"interval_ms":1000,"theme":"Dark","unknown_flag":7}"#;
    let tab_a = parse_document(initial).expect("tab A load");
    let tab_b = parse_document(initial).expect("tab B load");
    assert_eq!(tab_a.settings.interval_ms, 1_000);
    assert_eq!(tab_b.settings.theme, tm_viewmodel::Theme::Dark);

    // Tab A edits only interval.
    let a_settings = Settings {
        interval_ms: 2_000,
        ..tab_a.settings.clone()
    };
    let after_a = serde_json::to_string(&merged_for_save_inner(
        &a_settings,
        Some(initial),
        Some(&tab_a.raw),
    ))
    .expect("serialize A");

    // Tab B observes the storage event and reloads, so its next diff is
    // based on the value tab A just wrote.
    let tab_b_reloaded = parse_document(&after_a).expect("tab B reload");
    assert_eq!(tab_b_reloaded.settings.interval_ms, 2_000);
    let b_settings = Settings {
        theme: tm_viewmodel::Theme::Light,
        ..tab_b_reloaded.settings.clone()
    };
    let after_b = serde_json::to_string(&merged_for_save_inner(
        &b_settings,
        Some(&after_a),
        Some(&tab_b_reloaded.raw),
    ))
    .expect("serialize B");

    let final_doc = parse_document(&after_b).expect("final load");
    assert_eq!(final_doc.settings.interval_ms, 2_000, "tab A edit was lost");
    assert_eq!(
        final_doc.settings.theme,
        tm_viewmodel::Theme::Light,
        "tab B edit was lost"
    );
    assert_eq!(final_doc.settings.version, 2);
    assert_eq!(
        final_doc.raw.get("unknown_flag"),
        Some(&serde_json::json!(7))
    );

    // Even if the storage event is missed, B's stale interval must not be
    // written back: the diff only contains the field B actually touched.
    let b_stale = Settings {
        theme: tm_viewmodel::Theme::Light,
        ..tab_b.settings.clone()
    };
    let stale_map = merged_for_save_inner(&b_stale, Some(&after_a), Some(&tab_b.raw));
    assert_eq!(
        stale_map.get("interval_ms"),
        Some(&serde_json::json!(2_000))
    );
    assert_eq!(stale_map.get("theme"), Some(&serde_json::json!("Light")));
}

#[test]
fn diff_merge_keeps_unknown_fields_and_future_version() {
    // The diff must not rewrite fields this build does not own, and the
    // version policy from R2-D01 / R2X-D3 must stay byte-for-byte intact.
    let loaded = r#"{"version":9,"interval_ms":1000,"theme":"Dark","future":{"x":[1,2]}}"#;
    let document = parse_document(loaded).expect("load future document");
    let caller = Settings {
        theme: tm_viewmodel::Theme::Light,
        ..document.settings.clone()
    };
    // Another tab upgraded the version and added a field after our load.
    let stored =
        r#"{"version":11,"interval_ms":2000,"theme":"Dark","future":{"x":[1,2]},"newer_only":3}"#;
    let map = merged_for_save_inner(&caller, Some(stored), Some(&document.raw));

    assert_eq!(map.get("version"), Some(&serde_json::json!(11)));
    assert_eq!(
        map.get("interval_ms"),
        Some(&serde_json::json!(2_000)),
        "untouched known field must not overwrite the newer stored value"
    );
    assert_eq!(map.get("theme"), Some(&serde_json::json!("Light")));
    assert_eq!(map.get("future"), Some(&serde_json::json!({"x": [1, 2]})));
    assert_eq!(map.get("newer_only"), Some(&serde_json::json!(3)));

    // Opaque versions are still preserved verbatim by the diff path.
    let mut document_value = serde_json::json!({"interval_ms": 1000, "future_flag": 1});
    document_value["version"] = serde_json::json!("9");
    let opaque = parse_document(&document_value.to_string()).expect("opaque version loads");
    let opaque_caller = Settings {
        interval_ms: 2_000,
        ..opaque.settings.clone()
    };
    let opaque_map = merged_for_save_inner(
        &opaque_caller,
        Some(&document_value.to_string()),
        Some(&opaque.raw),
    );
    assert_eq!(opaque_map.get("version"), Some(&serde_json::json!("9")));
    assert_eq!(
        opaque_map.get("interval_ms"),
        Some(&serde_json::json!(2_000))
    );
    assert_eq!(opaque_map.get("future_flag"), Some(&serde_json::json!(1)));
}

#[test]
fn merged_for_save_uses_last_loaded_as_the_diff_baseline() {
    let _guard = lock(&NOTICE_TEST_LOCK);
    let loaded = r#"{"version":2,"interval_ms":1000,"theme":"Dark"}"#;
    let document = parse_document(loaded).expect("load document");
    *lock(&LAST_LOADED) = Some(document.raw.clone());
    let caller = Settings {
        theme: tm_viewmodel::Theme::Light,
        ..document.settings.clone()
    };
    // The public wrapper must read LAST_LOADED itself: only `theme` changed,
    // so a newer `interval_ms` written by another tab is kept.
    let stored = r#"{"version":2,"interval_ms":2000,"theme":"Dark"}"#;
    let map = merged_for_save(&caller, Some(stored));
    assert_eq!(map.get("interval_ms"), Some(&serde_json::json!(2_000)));
    assert_eq!(map.get("theme"), Some(&serde_json::json!("Light")));
    *lock(&LAST_LOADED) = None;
}

#[test]
fn corrupt_notice_is_redacted_and_drained_once() {
    // All assertions about the process-wide notice share one lock: the test
    // runner is parallel and these globals must not race.
    let _guard = lock(&NOTICE_TEST_LOCK);
    let (_settings, notice) = load_from_raw_with_notice(Some("{ not json"));
    let notice = notice.expect("pending notice");
    assert_eq!(notice.text, NOTICE_CORRUPT);
    assert!(notice.is_error);
    assert!(notice.persistent, "startup notice must survive a sample");
    // 赤退契約: パス・ホスト名・トークン・パーサ詳細を含まない。
    assert!(!notice.text.contains('/'), "{}", notice.text);
    assert!(!notice.text.contains("not json"), "{}", notice.text);
    assert!(!notice.text.contains(STORAGE_KEY), "{}", notice.text);
    assert_eq!(take_pending_notice(), None, "notice must be drained once");

    // A healthy value produces no notice on the next load.
    let (_settings, notice) = load_from_raw_with_notice(Some(r#"{"interval_ms":1500}"#));
    assert_eq!(notice, None);

    // A failed save is queued for the shell (which already drains notices)
    // with a fixed, redacted message; it is drained exactly once.
    record_save_failure();
    let notice = take_pending_notice().expect("save failure notice");
    assert_eq!(notice, save_failed_notice());
    assert_eq!(notice.text, NOTICE_SAVE_FAILED);
    assert!(notice.is_error);
    assert!(notice.persistent, "must survive the next sample");
    assert!(!notice.text.contains('/'), "{}", notice.text);
    assert!(!notice.text.contains(STORAGE_KEY), "{}", notice.text);
    assert_eq!(take_pending_notice(), None, "notice must be drained once");
}

#[test]
fn save_failure_guard_keeps_only_persistent_errors() {
    assert!(should_announce_save_failure(None));
    assert!(should_announce_save_failure(Some(&SettingsNotice {
        text: "一時的なお知らせ".to_string(),
        is_error: false,
        persistent: false,
    })));
    // Both fixed notices are persistent errors; neither may be replaced.
    assert!(!should_announce_save_failure(Some(&corrupt_notice())));
    assert!(!should_announce_save_failure(Some(&save_failed_notice())));
}

#[test]
fn save_failure_after_corrupt_load_keeps_the_corrupt_notice() {
    let _guard = lock(&NOTICE_TEST_LOCK);

    // A corrupt load leaves the fixed, persistent corrupt notice pending.
    // Use the non-draining loader so the notice is still queued when the
    // immediately following save fails.
    let _ = load_from_raw(Some("{ not json"));

    // The recovery guidance must win in PENDING_NOTICE; publish_notice_dom
    // is skipped as well, so the DOM node keeps the same fixed text.
    record_save_failure();
    let notice = take_pending_notice().expect("corrupt notice must survive");
    assert_eq!(notice, corrupt_notice());
    assert_eq!(notice.text, NOTICE_CORRUPT);
    assert!(notice.is_error && notice.persistent);
    assert!(!notice.text.contains('/'));
    assert!(!notice.text.contains(STORAGE_KEY));
    assert_eq!(take_pending_notice(), None, "notice must be drained once");

    // After the persistent notice is drained, a save failure is queued
    // again with the existing fixed, redacted text (drain-once contract).
    record_save_failure();
    let notice = take_pending_notice().expect("save failure notice");
    assert_eq!(notice, save_failed_notice());
    assert_eq!(notice.text, NOTICE_SAVE_FAILED);
    assert!(notice.is_error && notice.persistent);
    assert!(!notice.text.contains('/'));
    assert!(!notice.text.contains(STORAGE_KEY));
    assert_eq!(take_pending_notice(), None, "notice must be drained once");
}

#[test]
fn healthy_load_clears_a_stale_corrupt_notice_and_dom_node() {
    let _guard = lock(&NOTICE_TEST_LOCK);

    // A corrupt load leaves a persistent notice (and, on wasm, a DOM node).
    let (_settings, notice) = load_from_raw_with_notice(Some("{ not json"));
    assert!(notice.is_some(), "corrupt load must queue a notice");

    // A later healthy load clears both the queued notice and the DOM node.
    // `clear_notice_dom` runs on this very path; on native it is a no-op but
    // must remain safe to call (AC-WEBSETTINGS).
    let (_settings, notice) = load_from_raw_with_notice(Some(r#"{"interval_ms":1500}"#));
    assert_eq!(notice, None, "stale notice must be cleared on a clean load");
    assert_eq!(take_pending_notice(), None);

    // A missing stored value is also a healthy load and clears the notice.
    let (_settings, notice) = load_from_raw_with_notice(None);
    assert_eq!(notice, None);
    clear_notice_dom();
}

#[test]
fn corrupt_value_is_quarantined_then_defaults_installed() {
    let raw = "{ not json";
    let nanos = 0x0000_0000_0000_1234u128;
    let storage = MemoryStorage::default();

    let key = quarantine_corrupt_with(
        raw,
        nanos,
        |key, value| storage.write(key, value),
        || storage.keys(),
        |key| storage.remove(key),
    );
    assert_eq!(key, format!("{CORRUPT_BACKUP_KEY_PREFIX}{nanos:016x}"));
    assert!(key.starts_with(CORRUPT_BACKUP_KEY_PREFIX));
    let writes = storage.writes.borrow();
    assert_eq!(writes.len(), 2, "backup first, then default at primary key");
    assert_eq!(writes[0], (key.clone(), raw.to_string()));
    assert_eq!(writes[1].0, STORAGE_KEY);
    assert_eq!(
        parse_saved(&writes[1].1).interval_ms,
        1_000,
        "installed value must be a healthy default document"
    );
    drop(writes);

    // Each quarantine gets a distinct key so earlier backups survive.
    let next = quarantine_corrupt_with(
        raw,
        nanos + 1,
        |key, value| storage.write(key, value),
        || storage.keys(),
        |key| storage.remove(key),
    );
    assert_ne!(key, next);

    // A failed backup write must not prevent installing the defaults.
    let failed = MemoryStorage::default();
    quarantine_corrupt_with(
        raw,
        nanos,
        |key, value| {
            if key.starts_with(CORRUPT_BACKUP_KEY_PREFIX) {
                false
            } else {
                failed.write(key, value)
            }
        },
        || failed.keys(),
        |key| failed.remove(key),
    );
    let installed = failed.writes.borrow();
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].0, STORAGE_KEY);
}

#[test]
fn corrupt_backup_sort_key_keeps_long_hex_timestamps_in_the_retention_sweep() {
    // 16 digits is today's epoch-nanos width. A wider value (clock anomaly
    // or a future epoch) must still be eligible for pruning, otherwise the
    // five-backup cap stops applying and localStorage fills up (R1-FWDCOMPAT).
    let wide = format!("{CORRUPT_BACKUP_KEY_PREFIX}10000000000000000");
    assert!(corrupt_backup_sort_key(&wide).is_some());
    let short = format!("{CORRUPT_BACKUP_KEY_PREFIX}1000");
    assert!(corrupt_backup_sort_key(&short).is_none());
    let non_hex = format!("{CORRUPT_BACKUP_KEY_PREFIX}zzzzzzzzzzzzzzzz");
    assert!(corrupt_backup_sort_key(&non_hex).is_none());
}

#[test]
fn corrupt_backup_sort_key_orders_numeric_suffixes() {
    let stamp = 0x1000u128;
    let key = |suffix: &str| format!("{CORRUPT_BACKUP_KEY_PREFIX}{stamp:016x}{suffix}");
    let plain = corrupt_backup_sort_key(&key(""));
    let one = corrupt_backup_sort_key(&key("-1"));
    let two = corrupt_backup_sort_key(&key("-2"));
    let ten = corrupt_backup_sort_key(&key("-10"));
    assert!(plain < one, "base must sort before -1");
    assert!(one < two, "-1 must sort before -2");
    assert!(two < ten, "-2 must sort before -10");
    assert_eq!(one, Some((format!("{stamp:016x}"), 1)));
    assert_eq!(plain, Some((format!("{stamp:016x}"), 0)));
    assert!(corrupt_backup_sort_key(STORAGE_KEY).is_none());
}

#[test]
fn corrupt_backup_key_avoids_collisions_with_numeric_suffix() {
    let nanos = 0x0000_0000_0000_1234u128;
    let base = format!("{CORRUPT_BACKUP_KEY_PREFIX}{nanos:016x}");
    // Empty snapshot is also the enumeration-failure fallback.
    assert_eq!(corrupt_backup_key(nanos, &[]), base);

    let first = corrupt_backup_key(nanos, std::slice::from_ref(&base));
    assert_eq!(first, format!("{base}-1"));
    let second = corrupt_backup_key(nanos, &[base.clone(), first.clone()]);
    assert_eq!(second, format!("{base}-2"));

    // A different timestamp is never a collision.
    let other = corrupt_backup_key(nanos + 1, &[base, first, second]);
    assert_eq!(
        other,
        format!("{CORRUPT_BACKUP_KEY_PREFIX}{:016x}", nanos + 1)
    );
}

#[test]
fn quarantines_in_the_same_millisecond_get_distinct_keys() {
    let raw = "{ not json";
    let nanos = 0x0000_0000_0000_1234u128;
    let storage = MemoryStorage::default();
    let first = quarantine_corrupt_with(
        raw,
        nanos,
        |key, value| storage.write(key, value),
        || storage.keys(),
        |key| storage.remove(key),
    );
    let second = quarantine_corrupt_with(
        raw,
        nanos,
        |key, value| storage.write(key, value),
        || storage.keys(),
        |key| storage.remove(key),
    );
    assert_ne!(first, second);
    assert_eq!(second, format!("{first}-1"));
    // Both offending documents survive side by side instead of overwriting.
    let entries = storage.entries.borrow();
    assert_eq!(entries.get(&first).map(String::as_str), Some(raw));
    assert_eq!(entries.get(&second).map(String::as_str), Some(raw));
}

#[test]
fn six_quarantines_keep_only_the_five_newest_backups() {
    let storage = MemoryStorage::default();
    for stamp in [0x1000u128, 0x1001, 0x1002, 0x1003, 0x1004, 0x1005] {
        quarantine_corrupt_with(
            "{ not json",
            stamp,
            |key, value| storage.write(key, value),
            || storage.keys(),
            |key| storage.remove(key),
        );
    }
    let mut backups: Vec<String> = storage
        .keys()
        .into_iter()
        .filter(|key| key.starts_with(CORRUPT_BACKUP_KEY_PREFIX))
        .collect();
    backups.sort();
    assert_eq!(backups.len(), CORRUPT_BACKUP_LIMIT, "oldest must be pruned");
    assert!(!backups.contains(&format!("{CORRUPT_BACKUP_KEY_PREFIX}{:016x}", 0x1000)));
    assert!(backups.contains(&format!("{CORRUPT_BACKUP_KEY_PREFIX}{:016x}", 0x1005)));
    assert!(storage.entries.borrow().contains_key(STORAGE_KEY));
}

#[test]
fn six_quarantines_in_one_millisecond_keep_only_the_five_newest() {
    // web-time has 1ms resolution, so a burst of quarantines can share one
    // timestamp. Collision suffixes must stay distinct AND prune correctly.
    let nanos = 0x0000_0000_0000_1234u128;
    let storage = MemoryStorage::default();
    let mut issued = Vec::new();
    for _ in 0..6 {
        issued.push(quarantine_corrupt_with(
            "{ not json",
            nanos,
            |key, value| storage.write(key, value),
            || storage.keys(),
            |key| storage.remove(key),
        ));
    }
    assert_eq!(
        issued[0],
        format!("{CORRUPT_BACKUP_KEY_PREFIX}{nanos:016x}")
    );
    assert_eq!(
        issued[5],
        format!("{CORRUPT_BACKUP_KEY_PREFIX}{nanos:016x}-5")
    );

    let backups: Vec<String> = storage
        .keys()
        .into_iter()
        .filter(|key| key.starts_with(CORRUPT_BACKUP_KEY_PREFIX))
        .collect();
    assert_eq!(backups.len(), CORRUPT_BACKUP_LIMIT, "oldest must be pruned");
    assert!(!backups.contains(&issued[0]), "plain key is the oldest");
    for key in &issued[1..] {
        assert!(backups.contains(key), "{key} must survive");
    }
    assert!(storage.entries.borrow().contains_key(STORAGE_KEY));
}

#[test]
fn notice_dom_id_is_additive_and_distinct_from_existing_hooks() {
    assert_eq!(SETTINGS_NOTICE_DOM_ID, "gpui-settings-notice");
    assert_ne!(SETTINGS_NOTICE_DOM_ID, "data-gpui-proof");
    assert_ne!(SETTINGS_NOTICE_DOM_ID, "status-live");
    assert_ne!(SETTINGS_NOTICE_DOM_ID, STORAGE_KEY);
}

#[test]
fn merged_map_keeps_unknown_fields_without_a_loaded_document() {
    let settings = Settings {
        interval_ms: 20_000,
        ..Settings::default()
    };
    let map = merged_map(&settings, None);
    assert_eq!(
        map.get("version"),
        Some(&serde_json::json!(tm_viewmodel::SETTINGS_VERSION))
    );
    assert_eq!(map.get("interval_ms"), Some(&serde_json::json!(10_000)));
    assert_ne!(map.get("interval_ms"), Some(&serde_json::json!(20_000)));
}

#[test]
fn schema_policy_upgrades_old_and_versionless_documents_on_save() {
    // Backward compatibility: v1 predates tree_view/theme. serde defaults
    // fill them, and a save must record the current version.
    for raw in [
        r#"{"version":1,"interval_ms":1500}"#,
        r#"{"interval_ms":1500}"#,
    ] {
        let document = parse_document(raw).expect("parse document");
        assert_eq!(document.settings.version, tm_viewmodel::SETTINGS_VERSION);
        assert!(!document.settings.tree_view);
        assert_eq!(document.settings.theme, tm_viewmodel::Theme::Dark);

        let map = merged_map(&document.settings, Some(&document.raw));
        let json = serde_json::to_string(&map).expect("serialize");
        let saved: serde_json::Value = serde_json::from_str(&json).expect("parse saved");
        assert_eq!(
            saved.get("version"),
            Some(&serde_json::json!(tm_viewmodel::SETTINGS_VERSION)),
            "old/versionless document must be migrated on save"
        );
        assert_eq!(saved.get("interval_ms"), Some(&serde_json::json!(1500)));
    }
}

#[test]
fn schema_policy_future_version_survives_repeated_save_cycles() {
    // Forward compatibility must not drift over repeated load/save cycles.
    let mut raw = r#"{"version":9,"interval_ms":1500,"future_flag":{"nested":[1,2]}}"#.to_string();
    for cycle in 0..3 {
        let document = parse_document(&raw).expect("parse document");
        assert_eq!(document.settings.version, 9, "cycle {cycle}");
        // The shell rebuilds a current-version Settings before saving.
        let shell = Settings {
            version: tm_viewmodel::SETTINGS_VERSION,
            ..document.settings.clone()
        };
        let map = merged_map(&shell, Some(&document.raw));
        raw = serde_json::to_string(&map).expect("serialize");
    }
    let final_document = parse_document(&raw).expect("final parse");
    assert_eq!(final_document.settings.version, 9);
    assert_eq!(
        final_document.raw.get("future_flag"),
        Some(&serde_json::json!({"nested": [1, 2]}))
    );
}

#[test]
fn schema_policy_opaque_version_forms_are_preserved_verbatim() {
    // A newer schema may change the version encoding. That is not corruption:
    // the value must survive a save unchanged so the newer build still
    // recognises its own file (R2X-D3).
    for raw_version in [
        serde_json::json!("9"),
        serde_json::json!(9.5),
        serde_json::json!(-1),
        serde_json::json!(u64::from(u32::MAX) + 1),
    ] {
        let mut raw = serde_json::json!({"interval_ms": 1500, "future_flag": 1});
        raw["version"] = raw_version.clone();
        let document = parse_document(&raw.to_string()).expect("opaque version must load");
        assert_eq!(document.settings.version, tm_viewmodel::SETTINGS_VERSION);

        let shell = Settings {
            version: tm_viewmodel::SETTINGS_VERSION,
            ..document.settings.clone()
        };
        let map = merged_map(&shell, Some(&document.raw));
        assert_eq!(
            map.get("version"),
            Some(&raw_version),
            "opaque version was rewritten"
        );
        assert_eq!(map.get("future_flag"), Some(&serde_json::json!(1)));
    }
}

#[test]
fn missing_known_field_is_restored_from_ours_on_save() {
    // HA-WEBMERGE now uses the same native merge policy: a known field that
    // the stored value dropped is written back when it still equals our
    // baseline (C2-SETTINGSSHARE).
    let initial = r#"{"version":9,"interval_ms":1500,"theme":"Light","future_flag":1}"#;
    let document = parse_document(initial).expect("load document");
    let mut dropped: serde_json::Value = serde_json::from_str(initial).expect("parse");
    dropped.as_object_mut().expect("object").remove("theme");
    let stored = dropped.to_string();

    let saved = merged_for_save_inner(&document.settings, Some(&stored), Some(&document.raw));
    assert_eq!(saved.get("theme"), Some(&serde_json::json!("Light")));
    assert_eq!(saved.get("interval_ms"), Some(&serde_json::json!(1_500)));
    assert_eq!(saved.get("version"), Some(&serde_json::json!(9)));
    assert_eq!(saved.get("future_flag"), Some(&serde_json::json!(1)));

    // A field another tab actually changed is still kept.
    dropped["theme"] = serde_json::json!("Dark");
    let kept = merged_for_save_inner(
        &document.settings,
        Some(&dropped.to_string()),
        Some(&document.raw),
    );
    assert_eq!(kept.get("theme"), Some(&serde_json::json!("Dark")));
}
