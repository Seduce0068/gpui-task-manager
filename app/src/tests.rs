use super::*;

fn args(values: &[&str]) -> Vec<std::ffi::OsString> {
    values.iter().map(std::ffi::OsString::from).collect()
}

// `use gpui_kit::*` imports GPUI's `test` macro, so name Rust's explicitly.
#[::core::prelude::v1::test]
fn version_line_uses_the_shared_binary_space_version_shape() {
    assert_eq!(
        VERSION_LINE,
        format!("gpui-task-manager {}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(VERSION_LINE.split_whitespace().count(), 2);
}

#[::core::prelude::v1::test]
fn early_action_short_circuits_version_before_help() {
    assert_eq!(
        early_action(&args(&["--version"])),
        Some(EarlyAction::Version)
    );
    assert_eq!(early_action(&args(&["-V"])), Some(EarlyAction::Version));
    assert_eq!(early_action(&args(&["--help"])), Some(EarlyAction::Help));
    assert_eq!(early_action(&args(&["-h"])), Some(EarlyAction::Help));
    assert_eq!(
        early_action(&args(&["--help", "--version"])),
        Some(EarlyAction::Version)
    );
    assert_eq!(early_action(&args(&[])), None);
    // Inline forms are not the short-circuit flags; the strict parser
    // rejects them instead of printing a version banner.
    assert_eq!(early_action(&args(&["--version=1"])), None);
    assert_eq!(early_action(&args(&["-V=1"])), None);
}

#[::core::prelude::v1::test]
fn help_text_documents_the_shared_cli_contract() {
    let help = help_text();
    assert!(help.starts_with("gpui-task-manager "), "{help}");
    for fragment in [
        "使い方:",
        "オプション:",
        "--demo",
        "--redact",
        "--log-level LEVEL",
        "--export csv|json PATH",
        "0600",
        "error/warn/info/debug/trace",
        "--version",
        "--help",
        "終了コード",
        "0 正常",
        "2 引数・設定エラー",
        "0 / 1 / 2 / 4",
        "暗黙切替は行いません",
    ] {
        assert!(help.contains(fragment), "missing {fragment:?}: {help}");
    }
}

#[::core::prelude::v1::test]
fn gui_flags_default_to_live_data_and_info_level() {
    let flags = parse_gui_flags(&args(&[])).expect("empty argv");
    assert!(!flags.demo);
    assert!(!flags.redact);
    assert_eq!(flags.log_level, LogLevel::Info);
}

#[::core::prelude::v1::test]
fn parses_all_gui_flags_and_log_level_forms() {
    let flags =
        parse_gui_flags(&args(&["--demo", "--redact", "--log-level", "trace"])).expect("flags");
    assert!(flags.demo);
    assert!(flags.redact);
    assert_eq!(flags.log_level, LogLevel::Trace);

    let inline = parse_gui_flags(&args(&["--log-level=WARN"])).expect("inline level");
    assert_eq!(inline.log_level, LogLevel::Warn);
    assert!(!inline.demo);

    for (value, expected) in [
        ("error", LogLevel::Error),
        ("warn", LogLevel::Warn),
        ("INFO", LogLevel::Info),
        ("Debug", LogLevel::Debug),
        (" trace ", LogLevel::Trace),
    ] {
        let flags = parse_gui_flags(&args(&["--log-level", value])).expect(value);
        assert_eq!(flags.log_level, expected, "{value}");
    }
}

#[::core::prelude::v1::test]
fn rejects_invalid_log_levels_without_echoing_the_value() {
    for value in ["", "   ", "verbose", "info=1", "SECRET-TOKEN"] {
        let error = parse_gui_flags(&args(&["--log-level", value])).expect_err("invalid level");
        assert!(error.contains("error/warn/info/debug/trace"), "{error}");
        if !value.trim().is_empty() {
            assert!(!error.contains(value), "value must not be echoed: {error}");
        }
    }
}

#[::core::prelude::v1::test]
fn status_markers_and_signal_notes_are_visible_to_the_native_shell() {
    // The status bar is rendered by `app::app`, but its contract is owned
    // by the viewmodel. Pin the colour-free severity markers and the
    // signal-specific note here so a viewmodel change cannot silently
    // regress the native shell (R3-U03 / R3-U04).
    use tm_viewmodel::{signal_confirmation_note, STATUS_PREFIX_ERROR, STATUS_PREFIX_INFO};
    assert_eq!(STATUS_PREFIX_INFO, "[情報]");
    assert_eq!(STATUS_PREFIX_ERROR, "[エラー]");
    assert!(signal_confirmation_note(tm_core::Signal::Kill).contains("取り消せません"));
    assert!(!signal_confirmation_note(tm_core::Signal::Stop).contains("取り消せません"));
}

#[::core::prelude::v1::test]
fn status_and_dialog_changes_leave_the_cli_contract_unchanged() {
    // These are GUI-only changes: help text, version output and flag
    // parsing must keep the shared agent/app CLI shape.
    let help = help_text();
    assert!(help.contains("Ctrl+K 選択プロセスの終了"));
    assert!(help.contains("error/warn/info/debug/trace"));
    assert_eq!(
        VERSION_LINE,
        format!("gpui-task-manager {}", env!("CARGO_PKG_VERSION"))
    );
    assert!(parse_gui_flags(&args(&["--log-level", "trace"])).is_ok());
}

#[::core::prelude::v1::test]
fn boolean_flags_still_reject_inline_values_and_typos() {
    assert!(parse_gui_flags(&args(&["--demo=yes"])).is_err());
    assert!(parse_gui_flags(&args(&["--redact=1"])).is_err());
    assert!(parse_gui_flags(&args(&["--redcat"])).is_err());
    assert!(parse_gui_flags(&args(&["--log-level"])).is_err());
    // Non-flag positional arguments remain ignored as before.
    assert!(parse_gui_flags(&args(&["some/path"])).is_ok());
}

#[::core::prelude::v1::test]
fn invalid_demo_values_keep_the_exit_2_contract() {
    // R3-S03: an invalid `--demo` must never be silently ignored and fall
    // back to live data. The strict parser rejects every inline form so
    // `main` exits with EXIT_USAGE before GPUI starts.
    for value in [
        "--demo=yes",
        "--demo=1",
        "--demo=0",
        "--demo=false",
        "--demo=",
    ] {
        let error = parse_gui_flags(&args(&[value])).expect_err("invalid demo value");
        assert!(error.contains("--demo"), "{error}");
        // The raw value is never echoed: `--demo=<secret>` must not leak.
        if let Some((_, payload)) = value.split_once('=') {
            if !payload.is_empty() {
                assert!(!error.contains(payload), "{error}");
            }
        }
    }
    assert!(parse_gui_flags(&args(&["--DEMO"])).is_err());
    assert!(parse_gui_flags(&args(&["--dem"])).is_err());
    // Valid forms still work, including when combined with other flags.
    assert!(parse_gui_flags(&args(&["--demo"])).expect("demo").demo);
    assert!(
        parse_gui_flags(&args(&["--demo", "--redact"]))
            .expect("demo + redact")
            .demo
    );
}

#[::core::prelude::v1::test]
fn export_flags_are_parsed_in_separate_and_inline_forms() {
    let csv = parse_gui_flags(&args(&["--export", "csv", "/tmp/out.csv"])).expect("csv");
    assert_eq!(
        csv.export,
        Some(ExportRequest {
            format: ExportFormat::Csv,
            path: std::path::PathBuf::from("/tmp/out.csv"),
        })
    );
    // Format matching is case-insensitive, like `--log-level`.
    let inline = parse_gui_flags(&args(&["--export=JSON", "/tmp/out.json"])).expect("inline json");
    assert_eq!(
        inline.export,
        Some(ExportRequest {
            format: ExportFormat::Json,
            path: std::path::PathBuf::from("/tmp/out.json"),
        })
    );
    // Combining with the existing flags must not change the GUI contract.
    let combined = parse_gui_flags(&args(&[
        "--demo",
        "--redact",
        "--log-level",
        "trace",
        "--export",
        "csv",
        "/tmp/out.csv",
    ]))
    .expect("combined");
    assert!(combined.demo);
    assert!(combined.redact);
    assert_eq!(combined.log_level, LogLevel::Trace);
    assert_eq!(combined.export, csv.export);
}

#[::core::prelude::v1::test]
fn export_rejects_missing_or_unknown_values_without_echoing_them() {
    for argv in [
        vec!["--export"],
        vec!["--export", "csv"],
        vec!["--export", "--demo", "/tmp/out.csv"],
        vec!["--export", "csv", "--demo"],
    ] {
        let error = parse_gui_flags(&args(&argv)).expect_err(&format!("{argv:?}"));
        assert!(error.contains("--export"), "{error}");
    }
    let error = parse_gui_flags(&args(&["--export", "SECRET-FORMAT", "/tmp/out"]))
        .expect_err("unknown format");
    assert!(error.contains("csv または json"), "{error}");
    assert!(
        !error.contains("SECRET-FORMAT"),
        "value must not be echoed: {error}"
    );
}

#[::core::prelude::v1::test]
fn render_export_redacts_local_identifiers_by_default() {
    let home = std::env::var("HOME").unwrap_or_default();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default();
    let hostname = "secret-test-host";
    let mut snapshot = tm_core::demo::demo_snapshot(0);
    snapshot.hostname = Some(hostname.to_string());
    snapshot.processes[0].user = Some(user.clone());
    snapshot.processes[0].command =
        format!("{home}/private/app --issuer=https://{hostname}.tail1234ab.ts.net:8443");
    snapshot.disks[0].mount_point = format!("{home}/work/project");

    for format in [ExportFormat::Csv, ExportFormat::Json] {
        let output = render_export(&snapshot, format);
        assert!(
            !output.contains(hostname),
            "{format:?} leaked hostname: {output}"
        );
        assert!(
            !output.contains("tail1234ab"),
            "{format:?} leaked tailnet id: {output}"
        );
        if !home.is_empty() {
            assert!(!output.contains(&home), "{format:?} leaked home: {output}");
        }
        if !user.is_empty() {
            assert!(!output.contains(&user), "{format:?} leaked user: {output}");
        }
    }
}

#[::core::prelude::v1::test]
fn export_write_is_atomic_0600_and_replaces_a_permissive_file() {
    let dir = std::env::temp_dir().join(format!("gtm-export-mode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("out.json");
    std::fs::write(&path, "old contents").expect("seed file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 0644");
    }
    write_export(&path, "new contents").expect("write export");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read export"),
        "new contents"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "export must not be world readable");
    }
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains("export.tmp"))
        .collect();
    assert!(leftovers.is_empty(), "no half-written temp file may remain");
    let _ = std::fs::remove_dir_all(&dir);
}

#[::core::prelude::v1::test]
fn export_write_reports_failure_without_leaving_output() {
    let dir = std::env::temp_dir().join(format!("gtm-export-fail-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("missing-parent").join("out.csv");
    let error = write_export(&path, "payload").expect_err("missing parent must fail");
    assert!(error.contains("エクスポート先に書き込めません"), "{error}");
    assert!(error.contains("out.csv"), "{error}");
    assert!(!path.exists(), "a failed export must not create output");
    let _ = std::fs::remove_dir_all(&dir);
}

#[::core::prelude::v1::test]
fn run_export_demo_writes_a_redacted_file_and_returns_success() {
    let dir = std::env::temp_dir().join(format!("gtm-export-demo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("snapshot.json");
    let request = ExportRequest {
        format: ExportFormat::Json,
        path: path.clone(),
    };
    assert_eq!(run_export(&request, true), EXIT_OK);
    let text = std::fs::read_to_string(&path).expect("export file");
    assert!(text.contains("\"schema_version\": 1"), "{text}");
    assert!(text.contains("\"total_process_count\""), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "export must not be world readable");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[::core::prelude::v1::test]
fn run_export_reports_write_failure_as_internal_error_status() {
    let dir = std::env::temp_dir().join(format!("gtm-export-status-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    // A directory cannot be replaced by a renamed file: exercise the
    // failure status promised by the CLI contract.
    let request = ExportRequest {
        format: ExportFormat::Csv,
        path: dir.clone(),
    };
    assert_eq!(run_export(&request, true), EXIT_INTERNAL);
    let _ = std::fs::remove_dir_all(&dir);
}

#[::core::prelude::v1::test]
fn probe_failure_is_reported_instead_of_switching_to_demo() {
    // R3-S02: both the GUI preflight and `--export` use this policy.
    // Without `--demo`, a failed native probe is an error (exit 4); with
    // `--demo`, synthetic data is used even when the native probe fails.
    use tm_core::demo::{choose_backend, probe_failure_message, BackendChoice};
    let failure = || Err::<(), _>(tm_core::ProbeError::Io("初期化失敗".to_string()));
    assert!(matches!(
        choose_backend(false, failure),
        Err(tm_core::ProbeError::Io(_))
    ));
    assert_eq!(choose_backend(true, failure), Ok(BackendChoice::Demo));
    assert_eq!(
        EXIT_PROBE, 4,
        "the classified probe status is part of the CLI contract"
    );
    assert!(
        probe_failure_message(&tm_core::ProbeError::Io("初期化失敗".to_string()))
            .contains("初期化失敗")
    );
}

/// I4-R3B: the GPUI and core enums have no `From` impl, so the explicit
/// two-arm match must cover both variants and no wildcard may hide a new
/// variant added later.
#[::core::prelude::v1::test]
fn gpui_visibility_maps_to_core_visibility_without_wildcard() {
    assert_eq!(
        core_visibility(WindowVisibility::Visible),
        tm_core::WindowVisibility::Visible
    );
    assert_eq!(
        core_visibility(WindowVisibility::Hidden),
        tm_core::WindowVisibility::Hidden
    );
    let source = include_str!("main.rs");
    let helper = source
        .split("fn core_visibility(")
        .nth(1)
        .expect("core_visibility must exist")
        .split("fn main() {")
        .next()
        .expect("core_visibility slice must end");
    // Split needles so the assertions cannot match themselves.
    assert!(!helper.contains(concat!("_", " =>")));
    assert!(helper.contains(concat!("WindowVisibility::", "Visible")));
    assert!(helper.contains(concat!("WindowVisibility::", "Hidden")));
}

/// I4-R3B: the initial value and every later observer event must travel
/// through the same `apply_window_visibility` path; inside the observer
/// the callback argument is used, never a second `window.visibility()`.
#[::core::prelude::v1::test]
fn open_window_wires_initial_and_observed_visibility() {
    let source = include_str!("main.rs");
    let open_window = source
        .split("gpui_kit::open_window(options, cx, move |window, cx| {")
        .nth(1)
        .expect("open_window closure must exist")
        .split(".detach_and_log_err(cx)")
        .next()
        .expect("open_window slice must end");
    let initial_needle = concat!("core_visibility(", "window.visibility())");
    let observer_needle = concat!(".observe_window_", "visibility(");
    for needle in [initial_needle, observer_needle, ".detach()"] {
        assert!(open_window.contains(needle), "missing: {needle}");
    }
    let initial = open_window.find(initial_needle).expect("initial value");
    let observer = open_window.find(observer_needle).expect("observer");
    assert!(initial < observer, "seed before registering the observer");
    let callback = open_window
        .split(observer_needle)
        .nth(1)
        .expect("observer callback")
        .split(".detach()")
        .next()
        .expect("observer callback slice must end");
    // The callback receives its value as an argument; re-reading the
    // mutably-borrowed window would race with the refresh path.
    assert!(!callback.contains(concat!("window.", "visibility()")));
}

#[::core::prelude::v1::test]
fn gui_startup_preflight_avoids_discarded_full_native_probe_init() {
    let source = include_str!("main.rs");
    let main_body = source
        .split("fn main() {")
        .nth(1)
        .expect("main must exist")
        .split("/// Parsed GUI flags")
        .next()
        .expect("main slice must end");
    let code_lines: String = main_body
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        code_lines.contains("NativeProbe::preflight"),
        "GUI preflight must use lightweight NativeProbe::preflight"
    );
    assert!(
        !code_lines.contains(concat!("NativeProbe::", "new")),
        "GUI startup must not construct and discard a full NativeProbe before TaskManagerApp::new"
    );
}

#[::core::prelude::v1::test]
fn text_scale_parsing_clamps_and_rejects_invalid_values() {
    assert_eq!(parse_text_scale("1.25"), Some(1.25));
    assert_eq!(parse_text_scale(" 0.5 "), Some(MIN_TEXT_SCALE));
    assert_eq!(parse_text_scale("3.5"), Some(MAX_TEXT_SCALE));
    assert_eq!(parse_text_scale("0"), None);
    assert_eq!(parse_text_scale("-1.0"), None);
    assert_eq!(parse_text_scale("NaN"), None);
    assert_eq!(parse_text_scale("inf"), None);
    assert_eq!(parse_text_scale("abc"), None);
    assert_eq!(effective_rem_px(1.25), 20.0);
    assert_eq!(effective_rem_px(f32::NAN), DEFAULT_REM_PX);
    assert_eq!(effective_rem_px(-2.0), DEFAULT_REM_PX);
}

#[::core::prelude::v1::test]
fn kdeglobals_font_scale_extracts_general_section_point_size() {
    let sample =
        "[Other]\nfont=Mono,18,-1,5,50,0,0,0,0,0\n[General]\nfont=Noto Sans,12,-1,5,50,0,0,0,0,0\n";
    assert_eq!(parse_kdeglobals_font_scale(sample), Some(1.2));
    let huge = "[General]\nfont=Noto Sans,30,-1,5,50,0,0,0,0,0\n";
    assert_eq!(parse_kdeglobals_font_scale(huge), Some(MAX_TEXT_SCALE));
    let invalid = "[General]\nfont=Noto Sans,notanumber\n";
    assert_eq!(parse_kdeglobals_font_scale(invalid), None);
    let missing = "[Icons]\nTheme=breeze\n";
    assert_eq!(parse_kdeglobals_font_scale(missing), None);
}

#[::core::prelude::v1::test]
fn write_export_rejects_virtual_fs_paths() {
    for path in [
        std::path::Path::new("/dev/null"),
        std::path::Path::new("/proc/self/environ"),
        std::path::Path::new("/sys/class/power_supply/out.json"),
    ] {
        let err = write_export(path, "{}").expect_err("virtual fs path must be rejected");
        assert!(err.contains("仮想ファイルシステム"), "{err}");
    }
}

#[::core::prelude::v1::test]
fn read_token_from_reader_enforces_size_and_single_line_bounds() {
    assert_eq!(
        read_token_from_reader("my-token\n".as_bytes()).as_deref(),
        Ok("my-token")
    );
    assert_eq!(
        read_token_from_reader("   \n".as_bytes()).unwrap_err().0,
        EXIT_USAGE
    );
    assert_eq!(
        read_token_from_reader("line1\nline2\n".as_bytes())
            .unwrap_err()
            .0,
        EXIT_USAGE
    );
    let oversized = vec![b'x'; (MAX_STDIN_TOKEN_BYTES as usize) + 1];
    assert_eq!(
        read_token_from_reader(oversized.as_slice()).unwrap_err().0,
        EXIT_USAGE
    );
}

#[::core::prelude::v1::test]
fn read_kdeglobals_bounded_rejects_oversized_and_fifo() {
    let dir = std::env::temp_dir().join(format!(
        "gtm-kdeglobals-guard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create dir");

    let ok = dir.join("kdeglobals");
    std::fs::write(&ok, "[General]\nfont=Noto Sans,12\n").expect("write ok");
    assert!(read_kdeglobals_bounded(&ok).is_some());

    let over = dir.join("kdeglobals-over");
    std::fs::write(&over, vec![b'a'; (MAX_KDEGLOBALS_BYTES as usize) + 1]).expect("write over");
    assert_eq!(read_kdeglobals_bounded(&over), None);

    #[cfg(unix)]
    {
        let fifo = dir.join("kdeglobals-fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo must succeed");
        assert_eq!(read_kdeglobals_bounded(&fifo), None);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
