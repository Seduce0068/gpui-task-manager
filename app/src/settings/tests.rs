use super::*;
use tm_core::{SortDirection, SortKey, SortSpec};

// Tests that touch the process-wide PENDING_NOTICE / LAST_LOADED must not
// interleave: the test runner is parallel and these globals must not race.
// Keep a dedicated lock (not SAVE_LOCK) so a test holding it may still call
// functions that take SAVE_LOCK without deadlocking.
static NOTICE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn backup_candidate_never_returns_an_existing_path() {
    let stem = "/cfg/settings.json.corrupt-0000";
    // All finite-range candidates are taken; the old loop fell through to
    // `-65535` (which was never checked) and overwrote it.
    let taken: std::collections::HashSet<PathBuf> = (0..=u16::MAX)
        .map(|n| {
            if n == 0 {
                PathBuf::from(stem)
            } else {
                PathBuf::from(format!("{stem}-{n}"))
            }
        })
        .collect();
    let candidate = backup_candidate(Path::new(stem), |path| taken.contains(path));
    assert!(!taken.contains(&candidate), "{candidate:?} must be unused");
    // The finite u16 range is exhausted at 65535; the unbounded counter
    // proceeds to 65536 instead of falling back onto an existing backup.
    assert_eq!(candidate, PathBuf::from(format!("{stem}-65536")));

    let fresh = backup_candidate(Path::new(stem), |_| false);
    assert_eq!(fresh, PathBuf::from(stem));
}

#[test]
fn backup_sort_key_orders_numeric_suffixes_and_rejects_unrelated_names() {
    let prefix = "settings.json.corrupt-";
    let two = backup_sort_key("settings.json.corrupt-0000000000001000-2", prefix);
    let ten = backup_sort_key("settings.json.corrupt-0000000000001000-10", prefix);
    assert!(two < ten, "-2 must sort before -10");
    assert_eq!(two, Some(("0000000000001000".to_string(), 2)));
    assert_eq!(
        backup_sort_key("settings.json.corrupt-0000000000001000", prefix),
        Some(("0000000000001000".to_string(), 0))
    );
    assert_eq!(
        backup_sort_key("settings.json.corrupt-0000000000001000-overflow", prefix),
        None
    );
    assert_eq!(backup_sort_key("settings.json.tmp.123", prefix), None);
}

#[test]
fn six_backups_keep_only_the_five_newest() {
    let path = temporary_path("backup-retention");
    let parent = path.parent().expect("parent").to_path_buf();
    fs::create_dir_all(&parent).expect("create parent");
    // The repeated timestamp exercises the `-1` collision suffix; the
    // remaining backups use increasing timestamps.
    let stamps = [0x1000, 0x1000, 0x1001, 0x1002, 0x1003, 0x1004];
    for (index, stamp) in stamps.into_iter().enumerate() {
        fs::write(&path, format!("{{ corrupt {index}")).expect("write corrupt file");
        assert!(
            backup_corrupt_file_at(&path, stamp),
            "backup {index} must succeed"
        );
    }
    let mut names: Vec<String> = fs::read_dir(&parent)
        .expect("read dir")
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.contains(".corrupt-").then_some(name)
        })
        .collect();
    names.sort();
    assert_eq!(
        names.len(),
        CORRUPT_BACKUP_LIMIT,
        "oldest backup must be pruned"
    );
    assert!(
        !names
            .iter()
            .any(|name| name.ends_with("corrupt-0000000000001000")),
        "oldest backup must be deleted: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name.ends_with("corrupt-0000000000001000-1")),
        "same-timestamp collision backup must survive: {names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name.ends_with("corrupt-0000000000001004")),
        "newest backup must survive: {names:?}"
    );
    let _ = fs::remove_dir_all(&parent);
}

fn temporary_path(name: &str) -> PathBuf {
    let unique = format!(
        "gpui-task-manager-settings-{}-{}-{}",
        std::process::id(),
        name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    );
    std::env::temp_dir().join(unique).join("settings.json")
}

#[test]
fn round_trips_settings_atomically() {
    let path = temporary_path("roundtrip");
    let settings = Settings {
        version: CURRENT_VERSION,
        interval_ms: 2_000,
        sort: SortSpec {
            key: SortKey::Memory,
            direction: SortDirection::Descending,
        },
        details_visible: false,
        tree_view: false,
        theme: tm_viewmodel::Theme::Dark,
        show_app_icons: false,
        group_by_type: false,
        chart_style: tm_viewmodel::ChartStyle::Pie,
    };
    save_to(&path, &settings).expect("save settings");
    assert!(path.is_file());
    // No temporary file may survive the rename, whatever nonce was used.
    let leftovers: Vec<_> = path
        .parent()
        .expect("parent")
        .read_dir()
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".json.tmp."))
        .collect();
    assert!(leftovers.is_empty(), "leftover temps: {leftovers:?}");
    assert_eq!(load_from(&path).expect("load settings"), settings);
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn directory_at_settings_path_is_backed_up_and_save_recovers() {
    let path = temporary_path("settings-dir");
    let parent = path.parent().expect("parent").to_path_buf();
    fs::create_dir_all(&path).expect("create directory at settings path");
    // `EISDIR` is not InvalidData; the path-is-dir check must still move
    // it aside so the next save can create a regular file.
    assert!(load_from(&path).is_err());
    assert!(!path.is_dir(), "directory must be renamed aside");
    save_to(&path, &Settings::default()).expect("save after recovery");
    assert!(path.is_file());

    let leftovers: Vec<_> = fs::read_dir(&parent)
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".json.tmp."))
        .collect();
    assert!(leftovers.is_empty(), "leftover temps: {leftovers:?}");
    let _ = fs::remove_file(&path);
    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn failed_save_does_not_leave_temporary_files() {
    // A directory at the target makes `rename` fail; no temp may survive.
    let path = temporary_path("save-fails");
    let parent = path.parent().expect("parent").to_path_buf();
    fs::create_dir_all(&path).expect("create directory at target");
    assert!(save_to(&path, &Settings::default()).is_err());
    let leftovers: Vec<_> = fs::read_dir(&parent)
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".json.tmp."))
        .collect();
    assert!(leftovers.is_empty(), "leftover temps: {leftovers:?}");
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn corrupt_settings_are_renamed_to_a_backup() {
    let path = temporary_path("corrupt-backup");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, "{ not json").expect("write corrupt file");

    let error = load_from(&path).expect_err("corrupt json");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!path.exists(), "corrupt file must be moved aside");

    let parent = path.parent().expect("parent");
    let backups: Vec<_> = fs::read_dir(parent)
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
        .collect();
    assert_eq!(backups.len(), 1, "exactly one backup expected");
    assert_eq!(
        fs::read(backups[0].path()).expect("read backup"),
        b"{ not json"
    );
    let _ = fs::remove_dir_all(parent);
}

#[test]
fn bom_prefixed_settings_load_without_backup_or_notice() {
    let _guard = lock(&NOTICE_TEST_LOCK);
    let path = temporary_path("bom");
    let parent = path.parent().expect("parent").to_path_buf();
    fs::create_dir_all(&parent).expect("create parent");
    let json = r#"{"version":9,"interval_ms":1500,"future_flag":42}"#;
    // Windows editors write EF BB BF (decoded as U+FEFF) before the JSON.
    fs::write(&path, format!("\u{feff}{json}")).expect("write BOM settings");

    let (settings, notice) = load_from_path_with_notice(Some(&path));
    assert_eq!(notice, None, "a BOM must not look like corruption");
    assert_eq!(settings.version, 9);
    assert_eq!(settings.interval_ms, 1_500);
    assert!(path.exists(), "a healthy BOM file must not be moved aside");
    let document = load_document_from(&path).expect("BOM document must load");
    assert_eq!(
        document.raw.get("future_flag"),
        Some(&serde_json::json!(42))
    );
    let backups: Vec<_> = fs::read_dir(&parent)
        .expect("read dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
        .collect();
    assert!(
        backups.is_empty(),
        "no corrupt backup expected: {backups:?}"
    );
    let _ = fs::remove_dir_all(&parent);
}

#[test]
fn oversized_settings_are_backed_up_and_defaults_returned() {
    let _guard = lock(&NOTICE_TEST_LOCK);
    let path = temporary_path("oversized");
    let parent = path.parent().expect("parent").to_path_buf();
    fs::create_dir_all(&parent).expect("create parent");
    // Valid JSON padded past the cap: it must be rejected on size, not
    // parsed into memory, and must follow the corrupt backup path.
    let mut text = r#"{"version":9,"interval_ms":1500,"pad":""#.to_string();
    text.push_str(&"x".repeat(MAX_SETTINGS_BYTES as usize + 1));
    text.push_str("\"}");
    fs::write(&path, &text).expect("write oversized settings");

    let (settings, notice) = load_from_path_with_notice(Some(&path));
    assert_eq!(
        settings,
        Settings::default(),
        "oversized file must not load"
    );
    let notice = notice.expect("corrupt notice");
    assert_eq!(notice.text, NOTICE_BACKED_UP);
    assert!(!path.exists(), "oversized file must be moved aside");
    let backups: Vec<_> = fs::read_dir(&parent)
        .expect("read dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
        .collect();
    assert_eq!(backups.len(), 1, "exactly one backup expected");
    let _ = fs::remove_dir_all(&parent);
}

#[cfg(unix)]
#[test]
fn saved_settings_are_readable_only_by_the_owner() {
    use std::os::unix::fs::PermissionsExt;
    let path = temporary_path("permissions");
    save_to(&path, &Settings::default()).expect("save settings");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "settings must not be world readable");
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn temporary_file_is_pid_scoped_and_removed_after_save() {
    let path = temporary_path("tmp-name");
    let parent = path.parent().expect("parent");
    save_to(&path, &Settings::default()).expect("save settings");
    let leftovers: Vec<_> = parent
        .read_dir()
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".json.tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "the temporary file must be renamed away, not left behind: {leftovers:?}"
    );
    assert!(path.exists(), "the final settings file must exist");
    let _ = fs::remove_dir_all(parent);
}

#[test]
fn missing_file_is_reported_as_not_found() {
    let path = temporary_path("missing");
    let error = load_from(&path).expect_err("missing file");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn invalid_json_is_reported_as_invalid_data() {
    let path = temporary_path("invalid");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, "{ not json").expect("write invalid file");
    let error = load_from(&path).expect_err("invalid json");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn loaded_values_are_clamped_to_the_supported_range() {
    let path = temporary_path("clamped");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, r#"{"version":0,"interval_ms":1}"#).expect("write settings");
    let settings = load_from(&path).expect("load settings");
    assert_eq!(
        settings.interval_ms,
        tm_viewmodel::MIN_REFRESH_INTERVAL.as_millis() as u64
    );
    assert_eq!(settings.version, CURRENT_VERSION);
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn virtual_fs_roots_are_rejected_for_persistent_settings() {
    assert!(is_virtual_fs_root(std::path::Path::new("/dev")));
    assert!(is_virtual_fs_root(std::path::Path::new("/proc/self")));
    assert!(is_virtual_fs_root(std::path::Path::new("/sys/kernel")));
    assert!(!is_virtual_fs_root(std::path::Path::new("/home/user")));
    assert!(!is_virtual_fs_root(std::path::Path::new("config")));
}

#[test]
fn non_regular_settings_paths_are_treated_as_corrupt() {
    // A FIFO would block `read_to_string` forever; it must be backed up
    // instead (R47 settings-I/O audit).
    let dir = std::env::temp_dir().join(format!("gtm-settings-special-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("settings.json");
    let _ = std::fs::write(&path, "{}");
    assert!(matches!(
        read_document(&path),
        ReadOutcome::Loaded(_) | ReadOutcome::Missing
    ));
    // A directory at the path is already handled via `path.is_dir()`.
    let dir_path = dir.join("as-dir");
    let _ = std::fs::create_dir(&dir_path);
    assert!(matches!(
        read_document(&dir_path),
        ReadOutcome::Corrupt { .. }
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// HOME-based settings path on this host, mirroring `config_dir_from`.
fn home_settings_path(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
            .join(APP_DIR)
            .join(FILE_NAME)
    } else {
        home.join(".config").join(APP_DIR).join(FILE_NAME)
    }
}

#[test]
fn config_path_from_prefers_an_absolute_xdg_config_home() {
    let xdg = PathBuf::from("/srv/user-config");
    let path = config_path_from(
        Some(xdg.clone().into_os_string()),
        None,
        Some(PathBuf::from("/home/user").into_os_string()),
    )
    .expect("an absolute, non-virtual XDG_CONFIG_HOME must be accepted");
    assert_eq!(path, xdg.join(APP_DIR).join(FILE_NAME));
}

#[test]
fn config_path_from_ignores_a_relative_xdg_config_home() {
    // A relative root resolves against $CWD (the repository during
    // development), so every relative spelling must fall back to HOME.
    let home = PathBuf::from("/home/user");
    let fallback = home_settings_path(&home);
    for relative in [".", "config", "../config", "./relative", ""] {
        let path = config_path_from(
            Some(std::ffi::OsString::from(relative)),
            None,
            Some(home.clone().into_os_string()),
        )
        .expect("a relative XDG_CONFIG_HOME must fall back to HOME");
        assert_eq!(path, fallback, "XDG_CONFIG_HOME={relative:?}");
    }
}

#[test]
fn config_path_from_ignores_a_virtual_fs_xdg_config_home() {
    // `/dev`, `/proc` and `/sys` cannot hold a durable settings file.
    let home = PathBuf::from("/home/user");
    let fallback = home_settings_path(&home);
    for virtual_root in ["/dev", "/proc/self", "/sys/kernel"] {
        let path = config_path_from(
            Some(std::ffi::OsString::from(virtual_root)),
            None,
            Some(home.clone().into_os_string()),
        )
        .expect("a virtual XDG_CONFIG_HOME must fall back to HOME");
        assert_eq!(path, fallback, "XDG_CONFIG_HOME={virtual_root}");
    }
}

#[test]
fn config_path_from_rejects_parent_dir_components_in_xdg_config_home() {
    // 先頭 2 コンポーネントだけを見ると `/home/u/../../dev/shm` は
    // 仮想 FS 判定をすり抜ける。'..' を含む絶対パスは一律拒否する。
    let home = PathBuf::from("/home/user");
    let fallback = home_settings_path(&home);
    for escape in [
        "/home/user/../../dev/shm",
        "/home/user/../..",
        "/tmp/..",
        "/var/tmp/../home/user",
    ] {
        let path = config_path_from(
            Some(std::ffi::OsString::from(escape)),
            None,
            Some(home.clone().into_os_string()),
        )
        .expect("an XDG path with '..' must fall back to HOME");
        assert_eq!(path, fallback, "XDG_CONFIG_HOME={escape}");
    }
}

#[test]
fn config_path_from_falls_back_to_home() {
    let home = PathBuf::from("/home/user");
    let path = config_path_from(None, None, Some(home.clone().into_os_string()))
        .expect("an absolute HOME must provide a fallback directory");
    assert_eq!(path, home_settings_path(&home));

    // The fallback applies the same root checks as the XDG override.
    #[cfg(not(target_os = "macos"))]
    for bad in ["relative-home", "/dev", "/proc/self", "/sys/kernel"] {
        assert_eq!(
            config_path_from(None, None, Some(std::ffi::OsString::from(bad))),
            None,
            "HOME={bad} must not anchor a settings path"
        );
    }
}

#[test]
fn config_path_from_is_none_when_no_root_is_available() {
    // `config_path()` is a thin wrapper that feeds these three values from
    // the environment into `config_path_from`, so this pins the "all unset"
    // case without mutating process-global env vars under parallel tests.
    assert_eq!(config_dir_from(None, None, None), None);
    assert_eq!(config_path_from(None, None, None), None);

    let from_env = config_path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("APPDATA"),
        std::env::var_os("HOME"),
    );
    assert_eq!(
        config_path(),
        from_env,
        "config_path must delegate to the pure selector"
    );
}

#[test]
fn future_schema_version_is_preserved_but_old_versions_are_upgraded() {
    let path = temporary_path("schema-version");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, r#"{"version":9,"interval_ms":1500}"#).expect("write settings");
    assert_eq!(load_from(&path).expect("future version").version, 9);
    fs::write(&path, r#"{"version":1,"interval_ms":1500}"#).expect("write settings");
    assert_eq!(
        load_from(&path).expect("old version").version,
        CURRENT_VERSION
    );
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn unknown_fields_and_future_version_survive_a_load_save_round_trip() {
    let path = temporary_path("forward-compat");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(
        &path,
        r#"{"version":9,"interval_ms":1500,"future_flag":42,"future_nested":{"a":[1,2]}}"#,
    )
    .expect("write settings");
    let document = load_document_from(&path).expect("load document");
    assert_eq!(document.settings.version, 9);

    // A caller builds a fresh Settings (with the current version) the way
    // the shells do; the loaded document must still win on version/extras.
    let caller = Settings {
        version: CURRENT_VERSION,
        ..document.settings.clone()
    };
    let map = merged_map(&caller, Some(&document.raw));
    let json = serde_json::to_string_pretty(&map).expect("serialize");
    save_raw_to(&path, &json).expect("write merged settings");

    let reloaded = load_document_from(&path).expect("reload document");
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
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn save_rereads_the_destination_before_merging() {
    let _guard = lock(&NOTICE_TEST_LOCK);
    // A parallel instance writes a newer schema and extra fields after our
    // load. Saving must merge against that fresh value, not the stale raw
    // captured at load time (C2-SETTINGS).
    let path = temporary_path("save-reread");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, r#"{"version":9,"interval_ms":1500,"loaded_only":1}"#)
        .expect("write initial settings");
    let _loaded = load_from_path(Some(&path));

    fs::write(
        &path,
        r#"{"version":11,"interval_ms":1500,"loaded_only":1,"newer_only":{"x":2}}"#,
    )
    .expect("write settings from the other instance");
    let caller = Settings {
        version: CURRENT_VERSION,
        interval_ms: 2_000,
        ..Settings::default()
    };
    save_to_path(&path, &caller).expect("save merged settings");

    let reloaded = load_document_from(&path).expect("reload document");
    assert_eq!(
        reloaded.settings.version, 11,
        "a stale load must not downgrade the newest stored version"
    );
    assert_eq!(reloaded.settings.interval_ms, 2_000);
    assert_eq!(
        reloaded.raw.get("newer_only"),
        Some(&serde_json::json!({"x": 2})),
        "fields written after our load must survive"
    );
    assert_eq!(reloaded.raw.get("loaded_only"), Some(&serde_json::json!(1)));
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn save_computes_max_version_against_the_latest_stored_value() {
    let _guard = lock(&NOTICE_TEST_LOCK);
    // The stale snapshot has a higher version than the destination now has.
    // `max(stored, current)` must use the freshly read `stored`, so the old
    // in-memory value is not resurrected (C2-SETTINGS).
    let path = temporary_path("save-latest-version");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, r#"{"version":9,"interval_ms":1500,"stale_only":1}"#)
        .expect("write initial settings");
    let _loaded = load_from_path(Some(&path));

    fs::write(&path, r#"{"version":1,"interval_ms":1500,"fresh_only":2}"#)
        .expect("write settings from the other instance");
    let caller = Settings {
        version: CURRENT_VERSION,
        ..Settings::default()
    };
    save_to_path(&path, &caller).expect("save merged settings");

    let reloaded = load_document_from(&path).expect("reload document");
    assert_eq!(
        reloaded.settings.version, CURRENT_VERSION,
        "max(1, current) must win over the stale version 9"
    );
    assert_eq!(reloaded.raw.get("fresh_only"), Some(&serde_json::json!(2)));
    assert_eq!(reloaded.raw.get("stale_only"), None);
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn corrupt_load_notice_is_redacted_drained_and_cleared() {
    // All assertions about the process-wide notice live in one test: the
    // test runner is parallel and these globals must not race.
    let _guard = lock(&NOTICE_TEST_LOCK);
    let path = temporary_path("notice");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(&path, "{ not json").expect("write corrupt file");

    // A corrupt load records the notice; the notice API drains it once.
    let (_settings, notice) = load_from_path_with_notice(Some(&path));
    let notice = notice.expect("pending notice");
    assert_eq!(notice.text, NOTICE_BACKED_UP);
    assert!(notice.is_error);
    assert!(notice.persistent, "startup notice must survive a sample");
    // Redaction contract: no path, host name, token or parser detail.
    assert!(!notice.text.contains('/'), "{}", notice.text);
    assert!(!notice.text.contains("not json"), "{}", notice.text);
    assert!(!notice.text.contains("settings.json"), "{}", notice.text);
    assert_eq!(take_pending_notice(), None, "notice must be drained once");

    // A failed backup still yields a fixed notice without any path detail.
    *lock(&PENDING_NOTICE) = Some(corruption_notice(false));
    let notice = take_pending_notice().expect("backup failure notice");
    assert_eq!(notice.text, NOTICE_BACKUP_FAILED);

    // A healthy load clears a stale notice on the next load.
    *lock(&PENDING_NOTICE) = Some(corruption_notice(true));
    save_to(&path, &Settings::default()).expect("save healthy settings");
    let settings = load_from_path(Some(&path));
    assert_eq!(settings.version, CURRENT_VERSION);
    assert_eq!(
        take_pending_notice(),
        None,
        "healthy load clears stale notice"
    );
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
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
        Some(&serde_json::json!(CURRENT_VERSION))
    );
    assert_eq!(map.get("interval_ms"), Some(&serde_json::json!(10_000)));
    // The out-of-range value was clamped, not stored verbatim.
    assert_ne!(map.get("interval_ms"), Some(&serde_json::json!(20_000)));
}

#[test]
fn schema_policy_upgrades_old_and_versionless_files_on_save() {
    // Backward compatibility: v1 predates tree_view/theme. serde defaults
    // fill them, and a save must record the current version.
    let path = temporary_path("schema-backward");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    for raw in [
        r#"{"version":1,"interval_ms":1500}"#,
        r#"{"interval_ms":1500}"#,
    ] {
        fs::write(&path, raw).expect("write settings");
        let document = load_document_from(&path).expect("load document");
        assert_eq!(document.settings.version, CURRENT_VERSION);
        assert!(!document.settings.tree_view);
        assert_eq!(document.settings.theme, tm_viewmodel::Theme::Dark);

        let map = merged_map(&document.settings, Some(&document.raw));
        let json = serde_json::to_string_pretty(&map).expect("serialize");
        fs::write(&path, json).expect("save settings");
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read saved"))
                .expect("parse saved");
        assert_eq!(
            saved.get("version"),
            Some(&serde_json::json!(CURRENT_VERSION)),
            "old/versionless file must be migrated on save"
        );
        assert_eq!(saved.get("interval_ms"), Some(&serde_json::json!(1500)));
    }
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn schema_policy_future_version_survives_repeated_save_cycles() {
    // Forward compatibility must not drift over repeated load/save cycles.
    let path = temporary_path("schema-repeat");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(
        &path,
        r#"{"version":9,"interval_ms":1500,"future_flag":{"nested":[1,2]}}"#,
    )
    .expect("write settings");

    for cycle in 0..3 {
        let document = load_document_from(&path).expect("load document");
        assert_eq!(document.settings.version, 9, "cycle {cycle}");
        // The shell rebuilds a current-version Settings before saving.
        let shell = Settings {
            version: CURRENT_VERSION,
            ..document.settings.clone()
        };
        let map = merged_map(&shell, Some(&document.raw));
        let json = serde_json::to_string_pretty(&map).expect("serialize");
        fs::write(&path, json).expect("save settings");
    }
    let final_document = load_document_from(&path).expect("final load");
    assert_eq!(final_document.settings.version, 9);
    assert_eq!(
        final_document.raw.get("future_flag"),
        Some(&serde_json::json!({"nested": [1, 2]}))
    );
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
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
        assert_eq!(document.settings.version, CURRENT_VERSION);

        let shell = Settings {
            version: CURRENT_VERSION,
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
fn three_way_merge_keeps_concurrent_edits_to_different_known_fields() {
    // Both instances load the same document, then edit different fields.
    // The second merge sees the first save's object as "theirs" and must
    // preserve both edits, the future version and the unknown field.
    let shared = Settings {
        version: CURRENT_VERSION,
        interval_ms: 1500,
        theme: tm_viewmodel::Theme::Light,
        ..Settings::default()
    };
    let serde_json::Value::Object(mut base) = serde_json::to_value(&shared).expect("serialize")
    else {
        panic!("Settings must serialize to an object")
    };
    base.insert("version".to_string(), serde_json::json!(9));
    base.insert(
        "future_flag".to_string(),
        serde_json::json!({"nested": [1, 2]}),
    );

    let instance_a = Settings {
        interval_ms: 2_000,
        ..shared.clone()
    };
    let after_a = merged_map_with_baseline(&instance_a, Some(&base), Some(&base));
    assert_eq!(after_a.get("interval_ms"), Some(&serde_json::json!(2_000)));

    let instance_b = Settings {
        theme: tm_viewmodel::Theme::Dark,
        ..shared
    };
    let after_b = merged_map_with_baseline(&instance_b, Some(&base), Some(&after_a));
    assert_eq!(
        after_b.get("interval_ms"),
        Some(&serde_json::json!(2_000)),
        "instance A's interval was clobbered"
    );
    assert_eq!(
        after_b.get("theme"),
        Some(&serde_json::json!("Dark")),
        "instance B's theme was clobbered"
    );
    assert_eq!(
        after_b.get("version"),
        Some(&serde_json::json!(9)),
        "future version was downgraded"
    );
    assert_eq!(
        after_b.get("future_flag"),
        Some(&serde_json::json!({"nested": [1, 2]})),
        "unknown field was dropped"
    );
}

#[test]
fn consecutive_instance_saves_keep_both_interval_and_theme() {
    // End-to-end through the real writer: two sequential saves with the
    // same load snapshot, each changing a different known field.
    let path = temporary_path("two-instances");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    let shared = Settings {
        version: CURRENT_VERSION,
        interval_ms: 1500,
        theme: tm_viewmodel::Theme::Light,
        ..Settings::default()
    };
    let serde_json::Value::Object(mut base) = serde_json::to_value(&shared).expect("serialize")
    else {
        panic!("Settings must serialize to an object")
    };
    base.insert("version".to_string(), serde_json::json!(9));
    base.insert(
        "future_flag".to_string(),
        serde_json::json!({"nested": [1, 2]}),
    );
    fs::write(
        &path,
        serde_json::to_string_pretty(&base).expect("serialize"),
    )
    .expect("write initial settings");

    let instance_a = Settings {
        interval_ms: 2_000,
        ..shared.clone()
    };
    let saved_a =
        save_to_path_with_baseline(&path, &instance_a, Some(&base)).expect("save instance A");
    assert_eq!(saved_a.get("interval_ms"), Some(&serde_json::json!(2_000)));

    // Instance B still holds the snapshot it loaded before A saved; the
    // writer re-reads the file so A's interval is visible during the merge.
    let instance_b = Settings {
        theme: tm_viewmodel::Theme::Dark,
        ..shared
    };
    let saved_b =
        save_to_path_with_baseline(&path, &instance_b, Some(&base)).expect("save instance B");
    assert_eq!(saved_b.get("interval_ms"), Some(&serde_json::json!(2_000)));
    assert_eq!(saved_b.get("theme"), Some(&serde_json::json!("Dark")));
    assert_eq!(saved_b.get("version"), Some(&serde_json::json!(9)));
    assert_eq!(
        saved_b.get("future_flag"),
        Some(&serde_json::json!({"nested": [1, 2]}))
    );

    let reloaded = load_document_from(&path).expect("reload document");
    assert_eq!(reloaded.settings.interval_ms, 2_000);
    assert_eq!(reloaded.settings.theme, tm_viewmodel::Theme::Dark);
    assert_eq!(reloaded.settings.version, 9);
    assert_eq!(
        reloaded.raw.get("future_flag"),
        Some(&serde_json::json!({"nested": [1, 2]}))
    );
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[test]
fn save_restores_a_known_field_dropped_by_the_destination() {
    // The shared merge writes our value back when a known field disappears
    // from the destination and still equals our last observed baseline
    // (C2-SETTINGSSHARE). Exercise it through the real writer.
    let path = temporary_path("missing-field-restore");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    let initial = r#"{"version":9,"interval_ms":1500,"theme":"Light","future_flag":1}"#;
    fs::write(&path, initial).expect("write settings");
    let document = load_document_from(&path).expect("load document");

    let mut dropped: serde_json::Value = serde_json::from_str(initial).expect("parse");
    dropped.as_object_mut().expect("object").remove("theme");
    fs::write(&path, dropped.to_string()).expect("write document with dropped field");

    // This instance never edited `theme`, so the dropped key is restored
    // from ours rather than silently resetting to the default.
    let saved = save_to_path_with_baseline(&path, &document.settings, Some(&document.raw))
        .expect("save merged settings");
    assert_eq!(saved.get("theme"), Some(&serde_json::json!("Light")));

    let reloaded = load_document_from(&path).expect("reload document");
    assert_eq!(reloaded.settings.theme, tm_viewmodel::Theme::Light);
    assert_eq!(reloaded.settings.version, 9);
    assert_eq!(reloaded.raw.get("future_flag"), Some(&serde_json::json!(1)));
    let _ = fs::remove_dir_all(path.parent().expect("parent"));
}

#[cfg(unix)]
#[test]
fn acquire_file_lock_rejects_symlink_and_fifo() {
    use std::os::unix::fs::symlink;
    use std::process::Command;

    let path = temporary_path("lock-guard");
    let parent = path.parent().expect("parent");
    fs::create_dir_all(parent).expect("create parent");
    let lock_path = lock_path_for(&path);

    let target = parent.join("victim.txt");
    fs::write(&target, "untouched").expect("write target");
    symlink(&target, &lock_path).expect("create lock symlink");
    let err = acquire_file_lock(&path)
        .err()
        .expect("symlink lock path must be rejected");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        fs::read_to_string(&target).expect("read target"),
        "untouched"
    );
    fs::remove_file(&lock_path).expect("remove symlink");

    let status = Command::new("mkfifo")
        .arg(&lock_path)
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo must succeed");
    let err = acquire_file_lock(&path)
        .err()
        .expect("FIFO lock path must be rejected without blocking");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    let _ = fs::remove_dir_all(parent);
}

#[cfg(unix)]
#[test]
fn raw_from_path_skips_fifo_without_blocking() {
    use std::process::Command;

    let path = temporary_path("raw-fifo");
    let parent = path.parent().expect("parent");
    fs::create_dir_all(parent).expect("create parent");

    let status = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
    assert!(status.success(), "mkfifo must succeed");
    assert!(
        raw_from_path(&path).is_none(),
        "FIFO settings path must return None instead of hanging"
    );

    let _ = fs::remove_dir_all(parent);
}
