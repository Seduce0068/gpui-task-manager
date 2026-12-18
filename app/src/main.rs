//! GPUI Task Manager — native shell entry point.
//!
//! The binary crate forbids `unsafe` like every other crate in the workspace.
//!
//! Run with `cargo run -p gpui-task-manager` for live system data, or
//! `cargo run -p gpui-task-manager -- --demo` for deterministic demo data.
//!
//! `--export csv|json <path>` samples one snapshot, renders it with the pure
//! `tm_core::export` functions (redaction is always applied) and writes the
//! file with mode `0600`, then exits without opening a window. Failures are
//! reported through a classified exit status and a short stderr message.
//!
//! `--save-token` / `--clear-token` are headless keyring maintenance: the
//! token is read from stdin (never argv) and stored in the OS Secret Service
//! keyring on Linux, then the process exits without opening a window. Only
//! fixed messages are printed; the token value is never echoed.
//!
//! Window-visibility reporting is best-effort and cannot be fully verified at
//! runtime: the headless backend reports `Hidden` permanently and never fires
//! a visibility observer, so live changes are not observable there. Even on a
//! real backend the coverage is OS-dependent — Windows only reports the
//! minimised state (a fully covered window still reports `Visible`), while
//! Wayland depends on the `xdg_toplevel` `suspended` state from xdg-shell v6
//! and never reports `Hidden` on compositors that lack it. Tests therefore
//! check the pure variant mapping and the wiring, not live OS state.

#![forbid(unsafe_code)]

mod app;
mod app_icons;
mod private_dir;
mod settings;
mod theme;
mod ui;
mod updater;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Maps GPUI's window visibility to the core enum used by the sampling policy.
///
/// The two enums are distinct types with no `From` impl, so both variants are
/// matched explicitly and no wildcard arm is used: a new variant on either
/// side becomes a compile error instead of silently falling back to a default
/// (I4-R3B). The return type is fully qualified because `gpui_kit::*` also
/// re-exports a same-named enum and a glob import could otherwise shadow it.
fn core_visibility(visibility: WindowVisibility) -> tm_core::WindowVisibility {
    match visibility {
        WindowVisibility::Visible => tm_core::WindowVisibility::Visible,
        WindowVisibility::Hidden => tm_core::WindowVisibility::Hidden,
    }
}

fn main() {
    if handle_cli() {
        return;
    }
    // `args()` panics on non-UTF-8 arguments; use `args_os()` so a stray byte
    // in argv cannot abort the GUI before it starts (flags are plain ASCII).
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let flags = match parse_gui_flags(&arguments) {
        Ok(flags) => flags,
        Err(message) => {
            eprintln!("gpui-task-manager: {message}");
            std::process::exit(EXIT_USAGE);
        }
    };
    // `--export` is a headless mode: no GPUI window, no event loop. The pure
    // exporter always redacts, so `--redact` / `TM_REDACT` need not be passed.
    // Keyring maintenance is likewise headless and takes precedence over
    // `--export` when both are given (matching the previous implementation):
    // the token is read from stdin (never argv) and only fixed messages are
    // emitted.
    if let Some(action) = flags.token_action {
        let status = run_token_action(action);
        if status != EXIT_OK {
            std::process::exit(status);
        }
        return;
    }
    if let Some(request) = flags.export.as_ref() {
        let status = run_export(request, flags.demo);
        if status != EXIT_OK {
            std::process::exit(status);
        }
        return;
    }
    // A failed native probe is a classified error for every shell entry point:
    // demo data is only ever an explicit, validated `--demo` opt-in (R3-S02/S03).
    // Use the lightweight `preflight` check here instead of `NativeProbe::new`
    // so startup does not run a full process/disk/network/sensor scan only to
    // discard it before `TaskManagerApp::new` creates the live probe.
    let demo = match tm_core::demo::choose_backend(flags.demo, tm_platform::NativeProbe::preflight)
    {
        Ok(tm_core::demo::BackendChoice::Demo) => true,
        Ok(tm_core::demo::BackendChoice::Native(())) => false,
        Err(error) => {
            eprintln!(
                "gpui-task-manager: {}",
                tm_core::demo::probe_failure_message(&error)
            );
            std::process::exit(EXIT_PROBE);
        }
    };
    let redact = flags.redact || std::env::var("TM_REDACT").is_ok_and(|value| value == "1");

    let application = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets);
    application.run(move |cx: &mut App| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);

        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("GPUI Task Manager".into()),
                ..Default::default()
            }),
            focus: true,
            show: true,
            app_id: Some("gpui-task-manager".to_string()),
            ..Default::default()
        };

        // gpui-kit 0.13 made `open_window` asynchronous and returns a task;
        // log failures instead of panicking via `expect`.
        gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_rem_size(px(effective_rem_px(resolve_os_text_scale())));
            let view = cx.new(|cx| app::TaskManagerApp::new(cx, demo, redact));
            view.update(cx, |this, cx| this.start(cx));
            // I4-R3B: seed the probe and dashboard from the platform's initial
            // visibility before observing later changes. The value is read once
            // here; the observer below uses its own callback argument instead
            // of re-reading the window while a `&mut Window` is borrowed.
            let initial = core_visibility(window.visibility());
            view.update(cx, |this, cx| this.apply_window_visibility(initial, cx));
            let visibility_view = view.clone();
            window
                .observe_window_visibility(move |visibility, _window, cx| {
                    let converted = core_visibility(visibility);
                    visibility_view.update(cx, |this, cx| {
                        this.apply_window_visibility(converted, cx);
                    });
                })
                .detach();
            let focus_handle = view.read(cx).focus_handle().clone();
            focus_handle.focus(window, cx);
            view
        })
        .detach_and_log_err(cx);

        cx.activate(true);
    });
}

/// Parsed GUI flags (no GPUI dependency, so it is unit-testable).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
struct GuiFlags {
    demo: bool,
    redact: bool,
    /// Headless export request; `None` keeps the normal GUI startup path.
    export: Option<ExportRequest>,
    /// Headless keyring maintenance; `None` keeps the normal GUI startup path.
    token_action: Option<TokenAction>,
    /// Accepted and validated for parity with `tm-agent`. This GUI has no
    /// structured logging to configure, so the value is recorded only.
    #[allow(dead_code)]
    log_level: LogLevel,
}

/// Headless token-store maintenance requested on the command line.
///
/// The token itself is never accepted as an argument: it is read from stdin so
/// it cannot leak through argv, shell history or process listings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenAction {
    /// Read one line from stdin and store it in the OS keyring.
    Save,
    /// Remove the stored token (idempotent).
    Clear,
}

/// File format requested by `--export`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportFormat {
    Csv,
    Json,
}

impl ExportFormat {
    fn label(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }
}

/// A validated `--export <format> <path>` request.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ExportRequest {
    format: ExportFormat,
    path: std::path::PathBuf,
}

/// Exit status categories shared by `tm-agent` and this binary (help text).
const EXIT_OK: i32 = 0;
const EXIT_INTERNAL: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_PROBE: i32 = 4;

/// Severity accepted by `--log-level` (same accept set as `tm-agent`).
/// Matching is ASCII case-insensitive; the canonical spelling is lowercase.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

/// One-line identity printed by `--version` (`<binary> <version>`), the same
/// shape as `tm-agent --version`.
const VERSION_LINE: &str = concat!("gpui-task-manager ", env!("CARGO_PKG_VERSION"));

/// Help text. The `使い方 / オプション / 終了コード` layout mirrors the
/// agent's `USAGE` so both binaries present the same CLI contract.
fn help_text() -> String {
    format!(
        concat!(
            "gpui-task-manager {version} — ネイティブ GPUI シェル\n\n",
            "使い方:\n",
            "  gpui-task-manager [--demo] [--redact] [--log-level LEVEL]\n",
            "                    [--export csv|json PATH] [--save-token | --clear-token]\n",
            "                    [-V, --version] [-h, --help]\n\n",
            "オプション:\n",
            "  --demo            合成データで起動します（スクリーンショット・ブラウザ比較用）。\n",
            "                     probe 失敗時の暗黙切替は行いません（不正値は終了コード 2）\n",
            "  --redact          ホスト名・ユーザー名・ホームパスを表示時に伏せます（公開用スクリーンショット）\n",
            "  --log-level LEVEL ログレベル (error/warn/info/debug/trace、既定 info、受け付け・検証のみ)\n",
            "  --export csv|json PATH  スナップショットを 1 回取得し、伏せ字化した CSV/JSON を\n",
            "                         PATH へ 0600 で書き出して終了（ウィンドウは開きません）\n",
            "  --save-token           標準入力 1 行のトークンを OS キーリングへ保存して終了\n",
            "                         （Linux 限定、値は argv に出さず、stdout/stderr にも表示しません）\n",
            "  --clear-token          キーリング内のトークンを削除して終了（冪等、Linux 限定）\n",
            "  ネイティブ画面は保存済みトークンを読み込みません（エージェント接続設定は Web 側）\n",
            "  -V, --version     バージョンを 1 行で表示して終了 (tm-agent と同一形式)\n",
            "  -h, --help        このヘルプを表示\n\n",
            "主なキー: ↑↓ 選択 / Space 一時停止 / Ctrl+F 絞り込み /\n",
            "Ctrl+K 選択プロセスの終了 / F2 詳細パネル / F5 更新 / F1 ヘルプ\n\n",
            "終了コード (agent と共通の分類。gpui-task-manager は 0 / 1 / 2 / 4 を返します):\n",
            "  0 正常 (--help / --version を含む) / 1 内部エラー / 2 引数・設定エラー / 3 ネットワークエラー\n",
            "  4 プローブエラー / 5 認証・トークンエラー\n\n",
            "ライセンス: AGPL-3.0-or-later\n",
        ),
        version = env!("CARGO_PKG_VERSION")
    )
}

/// `--version` / `--help` short-circuit, like the agent's early exit.
///
/// Pure so the precedence can be regression-tested without touching argv.
/// Version wins over help, matching the previous implementation. Only exact
/// arguments count: `--version=1` is an unknown flag handled by the strict
/// parser below, not a version request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EarlyAction {
    Version,
    Help,
}

fn early_action(args: &[std::ffi::OsString]) -> Option<EarlyAction> {
    if args
        .iter()
        .any(|argument| argument == "--version" || argument == "-V")
    {
        Some(EarlyAction::Version)
    } else if args
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        Some(EarlyAction::Help)
    } else {
        None
    }
}

/// Handles `--version` / `--help` before GPUI starts.
///
/// Returns `true` when the process should exit without opening a window.
fn handle_cli() -> bool {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match early_action(&arguments) {
        Some(EarlyAction::Version) => {
            println!("{VERSION_LINE}");
            true
        }
        Some(EarlyAction::Help) => {
            print!("{}", help_text());
            true
        }
        None => false,
    }
}

/// Parses `--demo` / `--redact` / `--log-level` without panicking on non-UTF-8
/// argv.
///
/// A boolean `--flag=value` form is rejected rather than silently ignored:
/// someone asking for `--demo` by mistake must not end up showing real process
/// data. The raw argument is never echoed in an error, so a mistaken
/// `--demo=<secret>` cannot put the secret in stderr.
fn parse_gui_flags(args: &[std::ffi::OsString]) -> Result<GuiFlags, String> {
    let mut flags = GuiFlags::default();
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        let text = argument.to_string_lossy();
        let (flag, inline_value) = match text.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (text.as_ref(), None),
        };
        match flag {
            "--demo" => {
                reject_inline_value("--demo", inline_value)?;
                flags.demo = true;
            }
            "--redact" => {
                reject_inline_value("--redact", inline_value)?;
                flags.redact = true;
            }
            "--log-level" => {
                let value = match inline_value {
                    Some(value) => value.to_string(),
                    None => args
                        .next()
                        .map(|argument| argument.to_string_lossy().into_owned())
                        .ok_or_else(|| "--log-level には値が必要です".to_string())?,
                };
                flags.log_level = parse_log_level(&value)?;
            }
            "--save-token" => {
                reject_inline_value("--save-token", inline_value)?;
                if flags.token_action.is_some() {
                    return Err("--save-token と --clear-token は同時に指定できません".to_string());
                }
                flags.token_action = Some(TokenAction::Save);
            }
            "--clear-token" => {
                reject_inline_value("--clear-token", inline_value)?;
                if flags.token_action.is_some() {
                    return Err("--save-token と --clear-token は同時に指定できません".to_string());
                }
                flags.token_action = Some(TokenAction::Clear);
            }
            "--export" => {
                let format_value = match inline_value {
                    Some(value) => std::borrow::Cow::Borrowed(value),
                    None => args
                        .next()
                        .map(|argument| argument.to_string_lossy())
                        .ok_or_else(|| "--export には csv または json が必要です".to_string())?,
                };
                // A flag-looking value means the format was omitted. Reject it
                // instead of consuming e.g. `--demo` as a file name.
                if format_value.starts_with('-') {
                    return Err("--export には csv または json が必要です".to_string());
                }
                let format = parse_export_format(&format_value)?;
                let path_value = args
                    .next()
                    .ok_or_else(|| "--export には出力先パスが必要です".to_string())?;
                if path_value.to_string_lossy().starts_with('-') {
                    return Err("--export には出力先パスが必要です".to_string());
                }
                flags.export = Some(ExportRequest {
                    format,
                    path: std::path::PathBuf::from(path_value.as_os_str()),
                });
            }
            _ => {
                if flag.starts_with('-') {
                    // A typo such as `--redcat` must not silently disable
                    // redaction (SECURITY.md public-evidence hygiene). Echo
                    // only the fact that an unknown flag was seen, never its
                    // value.
                    return Err("不明なフラグがあります".to_string());
                }
                // Non-flag arguments were ignored before; keep that behaviour.
            }
        }
    }
    Ok(flags)
}

/// Rejects `--demo=...`-style values for boolean flags.
fn reject_inline_value(flag: &str, inline_value: Option<&str>) -> Result<(), String> {
    if inline_value.is_some() {
        Err(format!("{flag} に値は指定できません"))
    } else {
        Ok(())
    }
}

/// Parses `--log-level` with the same accept set, default and error text as
/// `tm-agent`. The raw value is never echoed in the error message.
fn parse_log_level(value: &str) -> Result<LogLevel, String> {
    let level = match value.trim().to_ascii_lowercase().as_str() {
        "error" => LogLevel::Error,
        "warn" => LogLevel::Warn,
        "info" => LogLevel::Info,
        "debug" => LogLevel::Debug,
        "trace" => LogLevel::Trace,
        _ => {
            return Err(
                "--log-level には error/warn/info/debug/trace のいずれかを指定してください"
                    .to_string(),
            );
        }
    };
    Ok(level)
}

/// Parses the `--export` format with a fixed accept set. As with
/// `--log-level`, the raw value is never echoed so a mistyped secret cannot
/// reach stderr.
fn parse_export_format(value: &str) -> Result<ExportFormat, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "csv" => Ok(ExportFormat::Csv),
        "json" => Ok(ExportFormat::Json),
        _ => Err("--export には csv または json を指定してください".to_string()),
    }
}

/// Renders one snapshot with the pure `tm_core::export` functions.
///
/// The identifiers used for masking are captured **before** any redaction:
/// the host name comes from the snapshot and home/user come from the
/// environment. `tm_core::export` re-applies redaction to a private clone, so
/// an unredacted snapshot cannot leak local identifiers even when the caller
/// did not pass `--redact`.
fn render_export(snapshot: &tm_core::SystemSnapshot, format: ExportFormat) -> String {
    let hostname = snapshot.hostname.as_deref().unwrap_or("");
    let (home, user) = crate::app::cached_redaction_env();
    let ids = tm_core::redact::RedactionIdentifiers {
        home,
        user,
        hostname,
    };
    match format {
        ExportFormat::Csv => tm_core::export::snapshot_to_csv(snapshot, &ids),
        ExportFormat::Json => tm_core::export::snapshot_to_json(snapshot, &ids),
    }
}

const MAX_STDIN_TOKEN_BYTES: u64 = 64 * 1024;
#[cfg(any(target_os = "linux", test))]
const MAX_KDEGLOBALS_BYTES: u64 = 64 * 1024;

fn is_virtual_fs_path(path: &std::path::Path) -> bool {
    path.components()
        .next()
        .is_some_and(|first| matches!(first, std::path::Component::RootDir))
        && path
            .components()
            .nth(1)
            .and_then(|second| second.as_os_str().to_str())
            .is_some_and(|top| matches!(top, "dev" | "proc" | "sys"))
}

/// Writes an export atomically to `path` with mode `0600` on Unix.
///
/// A PID/nonce/timestamp temporary file in the target directory is created
/// with `0600` from the start and renamed into place, so an existing file
/// cannot keep a permissive mode and a failed write leaves no partial output.
/// A failure to open, write or rename is returned with the path but never the
/// file contents.
fn write_export(path: &std::path::Path, contents: &str) -> Result<(), String> {
    use std::io::Write as _;

    if is_virtual_fs_path(path) {
        return Err(format!(
            "仮想ファイルシステム配下にはエクスポートできません: {}",
            path.display()
        ));
    }
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| format!("エクスポート先のファイル名が不正です: {}", path.display()))?;
    static EXPORT_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = EXPORT_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let temporary = parent.join(format!(
        ".{name}.export.tmp.{}.{:x}.{:x}",
        std::process::id(),
        nanos,
        nonce,
        name = name.to_string_lossy()
    ));
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // `create_new` + `mode(0600)` avoids a umask-dependent 0644 window
            // and refuses to reuse a stale/poisoned temporary file.
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        // `mode(0o600)` is still masked by the process umask (e.g. umask 0777
        // yields 0000). fchmod via set_permissions ignores umask, matching the
        // settings writer: the export must remain readable after rename.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(|error| {
        format!(
            "エクスポート先に書き込めません ({}): {error}",
            path.display()
        )
    })
}

fn read_token_from_reader<R: std::io::Read>(reader: R) -> Result<String, (i32, &'static str)> {
    use std::io::Read as _;

    let mut bytes = Vec::new();
    reader
        .take(MAX_STDIN_TOKEN_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| (EXIT_INTERNAL, "標準入力からトークンを読み取れませんでした"))?;
    if bytes.len() as u64 > MAX_STDIN_TOKEN_BYTES {
        return Err((
            EXIT_USAGE,
            "--save-token の入力が大きすぎます（64KiB 以下にしてください）",
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        (
            EXIT_USAGE,
            "--save-token には有効な UTF-8 文字列を入力してください",
        )
    })?;
    let token = text.trim();
    if token.is_empty() || token.lines().count() != 1 {
        return Err((
            EXIT_USAGE,
            "--save-token には空でない 1 行を入力してください",
        ));
    }
    Ok(token.to_string())
}

/// Runs a headless keyring action and returns a process exit status.
///
/// Only fixed messages are printed: the token value is read from stdin, never
/// from argv, and is never echoed to stdout/stderr or included in an error.
fn run_token_action(action: TokenAction) -> i32 {
    use crate::settings::keyring;

    let result = match action {
        TokenAction::Save => {
            let token = match read_token_from_reader(std::io::stdin().lock()) {
                Ok(token) => token,
                Err((status, message)) => {
                    eprintln!("gpui-task-manager: {message}");
                    return status;
                }
            };
            keyring::save_token(&token)
        }
        TokenAction::Clear => keyring::clear_token(),
    };
    match result {
        Ok(()) => {
            let message = match action {
                TokenAction::Save => "gpui-task-manager: トークンをキーリングに保存しました",
                TokenAction::Clear => "gpui-task-manager: キーリングのトークンを削除しました",
            };
            println!("{message}");
            EXIT_OK
        }
        Err(message) => {
            eprintln!("gpui-task-manager: {message}");
            EXIT_INTERNAL
        }
    }
}

/// Short baseline window for headless native `--export` so process CPU% and
/// `/proc/diskstats` throughput deltas are populated instead of returning 0 on
/// the first sample. Matches `sysinfo`'s minimum CPU update interval (~200 ms).
const NATIVE_EXPORT_WARMUP: std::time::Duration = std::time::Duration::from_millis(250);

/// Samples one snapshot and writes the requested format.
///
/// For native exports, takes a brief baseline sample followed by
/// [`NATIVE_EXPORT_WARMUP`] before capturing the exported snapshot so CPU% and
/// disk I/O rates reflect live activity rather than an initial zero delta.
///
/// Returns a classified exit status: `4` when the probe cannot be created or
/// sampled, `1` when the file cannot be written, `0` on success. As on the GUI
/// startup path, a failed native probe is an error here: silently exporting
/// demo data would produce misleading evidence (R3-S02).
fn run_export(request: &ExportRequest, demo: bool) -> i32 {
    // Same policy as the GUI startup: `--demo` is the only route to synthetic
    // data, and a native probe failure is an error rather than a silent switch.
    let (mut probe, is_native): (Box<dyn tm_core::SystemProbe>, bool) =
        match tm_core::demo::choose_backend(demo, tm_platform::NativeProbe::new) {
            Ok(tm_core::demo::BackendChoice::Demo) => {
                (Box::new(tm_core::demo::DemoProbe::new()), false)
            }
            Ok(tm_core::demo::BackendChoice::Native(probe)) => (Box::new(probe), true),
            Err(error) => {
                eprintln!(
                    "gpui-task-manager: {}",
                    tm_core::demo::probe_failure_message(&error)
                );
                return EXIT_PROBE;
            }
        };
    if is_native {
        if let Err(error) = probe.sample() {
            eprintln!("gpui-task-manager: スナップショット取得に失敗: {error}");
            return EXIT_PROBE;
        }
        std::thread::sleep(NATIVE_EXPORT_WARMUP);
    }
    let snapshot = match probe.sample() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("gpui-task-manager: スナップショット取得に失敗: {error}");
            return EXIT_PROBE;
        }
    };
    let contents = render_export(&snapshot, request.format);
    if let Err(error) = write_export(&request.path, &contents) {
        eprintln!("gpui-task-manager: {error}");
        return EXIT_INTERNAL;
    }
    eprintln!(
        "gpui-task-manager: {} を {} 形式でエクスポートしました",
        request.path.display(),
        request.format.label()
    );
    EXIT_OK
}

/// Base rem size used by GPUI typography helpers (`.text_xs()`, `.text_sm()`).
const DEFAULT_REM_PX: f32 = 16.0;
/// Lower bound for OS/environment text-scale factor to keep controls readable.
const MIN_TEXT_SCALE: f32 = 0.75;
/// Upper bound for OS/environment text-scale factor to avoid layout blow-up.
const MAX_TEXT_SCALE: f32 = 2.0;
/// Reference desktop font point size (KDE/Qt default 10pt -> scale 1.0).
const BASE_FONT_PT: f32 = 10.0;

/// Parses a positive finite text-scale factor and clamps it to the safe range.
fn parse_text_scale(raw: &str) -> Option<f32> {
    let parsed: f32 = raw.trim().parse().ok()?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return None;
    }
    Some(parsed.clamp(MIN_TEXT_SCALE, MAX_TEXT_SCALE))
}

/// Extracts the general UI font point size from a KDE `kdeglobals` file and
/// converts it to a scale factor relative to `BASE_FONT_PT` (10pt).
fn parse_kdeglobals_font_scale(contents: &str) -> Option<f32> {
    let mut in_general = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_general = trimmed.eq_ignore_ascii_case("[General]");
            continue;
        }
        if !in_general {
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("font=") {
            // Qt font string format: "Family,PointSize,..."
            let pt_str = value.split(',').nth(1)?.trim();
            let pt: f32 = pt_str.parse().ok()?;
            if !pt.is_finite() || pt <= 0.0 {
                return None;
            }
            return Some((pt / BASE_FONT_PT).clamp(MIN_TEXT_SCALE, MAX_TEXT_SCALE));
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn read_kdeglobals_bounded(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;

    let meta = std::fs::metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_KDEGLOBALS_BYTES {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_KDEGLOBALS_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_KDEGLOBALS_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Resolves the effective OS/environment text-scale factor.
///
/// Priority:
/// 1. Explicit `TM_TEXT_SCALE` environment variable (cross-platform override).
/// 2. Linux KDE Plasma `$XDG_CONFIG_HOME/kdeglobals` (or `~/.config/kdeglobals`)
///    `[General] font=` point size ratio.
/// 3. Fallback `1.0`.
fn resolve_os_text_scale() -> f32 {
    if let Ok(raw) = std::env::var("TM_TEXT_SCALE") {
        if let Some(scale) = parse_text_scale(&raw) {
            return scale;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let kdeglobals = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| std::path::PathBuf::from(h).join(".config"))
            })
            .map(|dir| dir.join("kdeglobals"));
        if let Some(path) = kdeglobals {
            if let Some(contents) = read_kdeglobals_bounded(&path) {
                if let Some(scale) = parse_kdeglobals_font_scale(&contents) {
                    return scale;
                }
            }
        }
    }
    1.0
}

/// Converts a text-scale factor into a clamped GPUI root rem size in pixels.
fn effective_rem_px(scale: f32) -> f32 {
    let safe = if scale.is_finite() && scale > 0.0 {
        scale.clamp(MIN_TEXT_SCALE, MAX_TEXT_SCALE)
    } else {
        1.0
    };
    DEFAULT_REM_PX * safe
}

#[cfg(test)]
mod tests {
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
        let inline =
            parse_gui_flags(&args(&["--export=JSON", "/tmp/out.json"])).expect("inline json");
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
        let sample = "[Other]\nfont=Mono,18,-1,5,50,0,0,0,0,0\n[General]\nfont=Noto Sans,12,-1,5,50,0,0,0,0,0\n";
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
}
