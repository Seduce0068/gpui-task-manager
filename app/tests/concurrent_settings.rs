// SPDX-License-Identifier: AGPL-3.0-or-later
//! Cross-process settings-lock coverage for the R3 protocol (R2-D / R3).
//!
//! The parent starts nine child processes of this same test binary with
//! `--exact child_saves_assigned_field`. Each child loads the shared document
//! (capturing the baseline), signals readiness, waits on a file barrier, then
//! saves exactly one field. One child contributes an unknown field through the
//! same lock/read/merge helpers, one raises `version` above the seeded 9, and
//! two writers touch `interval_ms` with different values so the same-field
//! conflict (`SAVE_CONFLICT`) path is exercised. The parent checks that the
//! final JSON still holds every field, that the staggered round produced the
//! conflict marker, and that no temporary or corrupt backup file survived.
//!
//! Children get their own `XDG_CONFIG_HOME` path inside the case directory but
//! share one settings file, so the file lock — not an in-process mutex — is the
//! only thing serialising them. In the staggered control round each child
//! sleeps `index * stagger_ms` after the barrier, which actually orders the
//! saves; the zero-stagger rounds still exercise raw lock contention.

#![forbid(unsafe_code)]
#![allow(dead_code)] // settings.rs is included via #[path]; production-only helpers are unused here

#[path = "../src/private_dir.rs"]
mod private_dir;
#[path = "../src/settings.rs"]
mod settings;

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tm_core::{SortDirection, SortKey, SortSpec};
use tm_viewmodel::{Settings, Theme};

const ROLE_ENV: &str = "GTM_CONCURRENT_ROLE";
const DIR_ENV: &str = "GTM_CONCURRENT_DIR";
const SETTINGS_ENV: &str = "GTM_CONCURRENT_SETTINGS";
const READY_ENV: &str = "GTM_CONCURRENT_READY";
const GO_ENV: &str = "GTM_CONCURRENT_GO";
const FIELD_ENV: &str = "GTM_CONCURRENT_FIELD";
const STAGGER_ENV: &str = "GTM_CONCURRENT_STAGGER";
const CONFLICT_DIR_ENV: &str = "GTM_CONCURRENT_CONFLICT_DIR";

/// Nine cooperating writers: five presentation fields, `version`, an unknown
/// field, a second theme writer (opposite value, so the field really changes
/// twice), and a second `interval_ms` writer so the same-field conflict path is
/// genuinely exercised in the staggered round.
const ROLES: [&str; 9] = [
    "theme",
    "sort",
    "details_visible",
    "tree_view",
    "interval_ms",
    "version",
    "unknown",
    "theme_again",
    "interval_again",
];

/// Child entry point. A no-op unless the parent set the dedicated role env var,
/// so it is safe in an ordinary `cargo test` run.
#[test]
fn child_saves_assigned_field() {
    if std::env::var(ROLE_ENV).as_deref() != Ok("child") {
        return;
    }

    let dir = PathBuf::from(std::env::var(DIR_ENV).expect("case dir"));
    let settings_path = PathBuf::from(std::env::var(SETTINGS_ENV).expect("settings path"));
    let ready = PathBuf::from(std::env::var(READY_ENV).expect("ready marker"));
    let go = PathBuf::from(std::env::var(GO_ENV).expect("go marker"));
    let role = std::env::var(FIELD_ENV).expect("child role");
    let conflict_dir = PathBuf::from(std::env::var(CONFLICT_DIR_ENV).expect("conflict dir"));
    let stagger_ms: u64 = std::env::var(STAGGER_ENV)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    let config_home = dir.join("config");
    std::env::set_var("XDG_CONFIG_HOME", &config_home);

    // Capture the baseline before the barrier, then announce readiness.
    let (mut current, _notice) = settings::load_with_notice();
    fs::write(&ready, b"1").expect("write ready marker");

    let deadline = Instant::now() + Duration::from_secs(20);
    while !go.exists() {
        assert!(Instant::now() < deadline, "barrier timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    if stagger_ms > 0 {
        std::thread::sleep(Duration::from_millis(stagger_ms));
    }

    match role.as_str() {
        "theme" => current.theme = Theme::Light,
        "theme_again" => current.theme = Theme::Dark,
        "sort" => {
            current.sort = SortSpec {
                key: SortKey::Name,
                direction: SortDirection::Ascending,
            }
        }
        "details_visible" => current.details_visible = true,
        "tree_view" => current.tree_view = true,
        "interval_ms" => current.interval_ms = 7_777,
        // The seeded version is 9; writing 9 again would be a no-op.
        "version" => current.version = 11,
        // A third value for the field the `interval_ms` role writes: with the
        // staggered order this makes both edits differ from the baseline and
        // from each other, which is what raises SAVE_CONFLICT.
        "interval_again" => current.interval_ms = 8_888,
        "unknown" => {
            let mut saved = false;
            for _ in 0..5 {
                match settings::save_unknown_field(&settings_path, "child_only_flag", json!(42)) {
                    Ok(()) => {
                        saved = true;
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) => panic!("unknown-field save failed: {error}"),
                }
            }
            assert!(saved, "unknown-field child could not acquire the lock");
            return;
        }
        other => panic!("unknown child role: {other}"),
    }
    let mut saved = false;
    for _ in 0..5 {
        match settings::save(&current) {
            Ok(()) => {
                saved = true;
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("child save failed: {error}"),
        }
    }
    assert!(saved, "child could not acquire the lock");
    // Report the process-local flag to the parent so the SAVE_CONFLICT path is
    // verified, not just the merged document. The marker file name is a plain
    // role label (no temp/backup suffix), so `assert_no_leftovers` ignores it.
    if settings::take_save_conflict() {
        fs::write(conflict_dir.join(role.as_str()), b"1").expect("write conflict marker");
    }
}

fn case_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "gtm-concurrent-{}-{tag}-{nanos}",
        std::process::id()
    ));
    if dir.is_absolute() {
        dir
    } else {
        // Children receive this path via XDG_CONFIG_HOME, which settings.rs
        // intentionally requires to be absolute; resolve a relative TMPDIR
        // against the current directory before spawning them.
        std::env::current_dir().expect("current dir").join(dir)
    }
}

fn wait_for_markers(paths: &[PathBuf]) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !paths.iter().all(|path| path.exists()) {
        assert!(Instant::now() < deadline, "ready markers timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_children(children: &mut [Child]) {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let mut all_done = true;
        for child in children.iter_mut() {
            match child.try_wait().expect("try_wait") {
                Some(status) => assert!(status.success(), "child failed: {status}"),
                None => all_done = false,
            }
        }
        if all_done {
            return;
        }
        if Instant::now() >= deadline {
            for child in children.iter_mut() {
                let _ = child.kill();
            }
            panic!("children timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_no_leftovers(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".json.tmp."), "temp file survived: {path:?}");
        assert!(!name.contains(".corrupt-"), "backup survived: {path:?}");
        if path.is_dir() {
            assert_no_leftovers(&path);
        }
    }
}

fn run_case(round: u32, stagger_ms: u64) {
    let dir = case_dir(&format!("round-{round}"));
    let config_home = dir.join("config");
    let settings_path = config_home.join("gpui-task-manager").join("settings.json");
    fs::create_dir_all(settings_path.parent().expect("settings parent"))
        .expect("create config dir");

    // Seed all known fields plus fields only a newer shell would know. Every
    // child loads this document, so the three-way merge has a shared baseline.
    let mut initial = serde_json::to_value(Settings::default()).expect("serialize settings");
    let object = initial.as_object_mut().expect("settings object");
    object.insert("version".to_string(), json!(9));
    object.insert("future_flag".to_string(), json!("keep"));
    object.insert("future_nested".to_string(), json!({"a": [1, 2]}));
    fs::write(
        &settings_path,
        serde_json::to_string_pretty(&initial).expect("serialize initial"),
    )
    .expect("write initial settings");

    let exe = std::env::current_exe().expect("current_exe");
    let go = dir.join("go");
    let conflict_dir = dir.join("conflicts");
    fs::create_dir_all(&conflict_dir).expect("create conflict marker dir");
    let mut ready = Vec::new();
    let mut children: Vec<Child> = Vec::new();
    for (index, role) in ROLES.iter().enumerate() {
        let ready_path = dir.join(format!("ready-{index}"));
        ready.push(ready_path.clone());
        // An equal sleep for every child only delays the whole herd; scale it
        // by the role index so the staggered round really saves in ROLES order.
        let child_stagger = index as u64 * stagger_ms;
        let child = Command::new(&exe)
            .args(["--exact", "child_saves_assigned_field"])
            .env(ROLE_ENV, "child")
            .env(DIR_ENV, &dir)
            .env(SETTINGS_ENV, &settings_path)
            .env(READY_ENV, &ready_path)
            .env(GO_ENV, &go)
            .env(FIELD_ENV, role)
            .env(STAGGER_ENV, child_stagger.to_string())
            .env(CONFLICT_DIR_ENV, &conflict_dir)
            .env("XDG_CONFIG_HOME", &config_home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");
        children.push(child);
    }

    wait_for_markers(&ready);
    fs::write(&go, b"1").expect("open barrier");
    wait_for_children(&mut children);

    let text = fs::read_to_string(&settings_path).expect("read final settings");
    let final_doc: Value = serde_json::from_str(&text).expect("parse final settings");
    assert_eq!(
        final_doc.get("version"),
        Some(&json!(11)),
        "version was a no-op"
    );
    // Only the first theme writer's Light differs from the shared baseline;
    // `theme_again` writes the baseline value Dark, which the three-way merge
    // deliberately treats as "not edited" and keeps the concurrent Light.
    assert_eq!(final_doc.get("theme"), Some(&json!("Light")));
    assert_eq!(
        final_doc.get("sort"),
        Some(&json!({"key": "Name", "direction": "Ascending"}))
    );
    assert_eq!(final_doc.get("details_visible"), Some(&json!(true)));
    assert_eq!(final_doc.get("tree_view"), Some(&json!(true)));
    assert_eq!(final_doc.get("future_flag"), Some(&json!("keep")));
    assert_eq!(final_doc.get("future_nested"), Some(&json!({"a": [1, 2]})));
    assert_eq!(final_doc.get("child_only_flag"), Some(&json!(42)));

    if stagger_ms > 0 {
        // Ordered saves: the second interval writer sees the first one's 7777
        // as "theirs" and writes its own 8888 on top.
        assert_eq!(final_doc.get("interval_ms"), Some(&json!(8_888)));
        let markers: Vec<String> = fs::read_dir(&conflict_dir)
            .expect("read conflict dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            markers,
            vec!["interval_again".to_string()],
            "only the second interval writer may raise SAVE_CONFLICT: {markers:?}"
        );
    } else {
        // Raw contention: whichever of the two interval writers lands last
        // wins, but one of the two new values must still be present.
        let interval = final_doc
            .get("interval_ms")
            .and_then(Value::as_u64)
            .expect("interval_ms");
        assert!(
            matches!(interval, 7_777 | 8_888),
            "unexpected interval: {interval}"
        );
    }

    assert_no_leftovers(&dir);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nine_children_keep_every_field_across_twenty_rounds() {
    if std::env::var(ROLE_ENV).as_deref() == Ok("child") {
        return;
    }
    for round in 0..20 {
        run_case(round, 0);
    }
    // Control: each child sleeps index * 120 ms, so the saves really are
    // sequential and the same-field conflict path is deterministic.
    run_case(99, 120);
}
