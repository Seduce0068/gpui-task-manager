//! Persistent user settings (native file storage).
//!
//! The **schema** lives in `tm-viewmodel::Settings` so the native and browser
//! shells stay compatible; this module only owns the storage medium: a JSON file
//! in the platform's per-user configuration directory.
//!
//! - Linux: `$XDG_CONFIG_HOME/gpui-task-manager/settings.json`
//!   (fallback `~/.config/gpui-task-manager/settings.json`)
//! - Windows: `%APPDATA%\gpui-task-manager\settings.json`
//! - macOS: `~/Library/Application Support/gpui-task-manager/settings.json`
//!
//! Writes are atomic (temporary file + rename) and, on Unix, the file is created
//! with mode `0600` even though the contents are not secret. Process data,
//! filters, host names and tokens are never written.
//!
//! Storage compatibility (R2-D01 / R5-D02 / R3-U01): a load keeps the raw JSON
//! object in memory. A later save merges known fields back into that object, so
//! a `version` newer than this build and fields written by a newer build survive
//! a load/save round-trip. Corrupt input is backed up before it is replaced and
//! produces a fixed, redacted [`SettingsNotice`] for the status bar; no path,
//! hostname, token or parser error text is ever put in the notice.
//!
//! Concurrent saves (HB-NATIVE) use a three-way merge: the known-field values
//! observed at the last load/save are the base, the caller's [`Settings`] is
//! "ours" and the object re-read from disk immediately before writing is
//! "theirs". A field this instance did not edit keeps the value found on disk,
//! so two instances editing *different* known fields no longer clobber each
//! other **when the writes are sequential**. Simultaneous writes are not
//! serialized across processes (see below) and reduce to last-writer-wins.
//! `version` still uses max() and unknown fields are still carried over
//! verbatim.
//!
//! Locking scope: the read-compare-write sequence is serialized in-process by
//! a `Mutex` and, across processes, by an advisory `fs4` lock on the sibling
//! `settings.json.lock` (the save paths require it; the startup load takes it
//! best-effort so a stuck lock never blocks launch). It is deliberately *not*
//! presented as a CAS: the temporary-file + rename write prevents torn files,
//! and the merge keeps both edits in the normal sequential case, but a
//! same-field conflict between two processes still stays last-writer-wins.
//!
//! Schema-version compatibility policy (R2X-D3), identical in the browser shell:
//!
//! - **Backward**: a file from an older build (or with no `version`) is read with
//!   `#[serde(default)]` fallbacks for fields that did not exist yet, and its
//!   in-memory version is raised to [`CURRENT_VERSION`]. The next save writes
//!   that current version, migrating the file forward.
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

use std::ffi::OsString;
use std::fs;
use std::io;
#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use fs4::FileExt;

pub use tm_viewmodel::SETTINGS_VERSION as CURRENT_VERSION;
// Re-exported so callers can use one canonical type from this module.
pub use tm_viewmodel::{Settings, SettingsNotice};
// The schema policy (size cap, backup limit, BOM handling, clamping, version
// interpretation, parsing, three-way merge and notice shape) has one definition
// in `tm_viewmodel::settings_policy`, shared with the browser shell. This module
// keeps only the I/O medium, the fixed notice wording and the storage guards.
use tm_viewmodel::{
    merged_map_with_baseline, parse_document, strip_bom, SettingsDocument, CORRUPT_BACKUP_LIMIT,
    MAX_SETTINGS_BYTES,
};

// C1-KEYRING: the OS keyring token store lives in its own file next to this
// one. Declaring it here with an explicit path keeps `main.rs` (outside this
// task's write scope) unchanged while still compiling the module and its tests.
// Tokens are deliberately NOT part of the settings schema stored by this file.
// The store is not consumed by the shell yet (wiring is a separate task), so
// keep dead-code warnings scoped to this declaration only.
#[allow(dead_code)]
#[path = "keyring.rs"]
pub mod keyring;

/// Directory name used under the platform configuration root.
const APP_DIR: &str = "gpui-task-manager";
/// Settings file name.
const FILE_NAME: &str = "settings.json";

/// Reads at most [`MAX_SETTINGS_BYTES`] + 1 bytes and validates UTF-8.
///
/// `fs::read_to_string` has no size limit, so it is deliberately not used here:
/// `Read::take` caps the allocation and an over-limit file is reported as
/// `InvalidData`, which `read_document` classifies as corrupt (backup + defaults
/// + fixed notice). Genuine I/O and encoding failures keep their old kinds.
fn read_bounded(path: &Path) -> io::Result<String> {
    use std::io::Read as _;
    let sym_meta = fs::symlink_metadata(path)?;
    if !sym_meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "settings path is not a regular file",
        ));
    }
    let file = fs::File::open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "settings path is not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "settings file exceeds the size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Fixed, redacted text shown when a corrupt file was moved aside successfully.
pub const NOTICE_BACKED_UP: &str =
    "保存された設定を読み込めませんでした。破損した設定はバックアップし、既定値で起動します。退避物には保持上限があり、復元手順は README.md または SECURITY.md を参照してください。";
/// Fixed, redacted text shown when the backup itself failed.
pub const NOTICE_BACKUP_FAILED: &str =
    "保存された設定を読み込めませんでした。バックアップにも失敗したため既定値で起動します。";
/// Fixed, redacted text shown when the settings file cannot be read at all.
pub const NOTICE_UNREADABLE: &str = "保存された設定を読み込めませんでした。既定値で起動します。";
/// Fixed, redacted text shown when persisting settings fails.
///
/// Shells put this on the status bar; it never contains a path, host name,
/// token or I/O error detail (C2-SETTINGS).
pub const NOTICE_SAVE_FAILED: &str =
    "設定を保存できませんでした。表示設定はこのセッション中のみ有効です。";
/// Fixed, redacted text shown when a concurrent save edited the same field.
pub const NOTICE_SAVE_CONFLICT: &str =
    "他のインスタンスでの設定変更と競合したため、この変更で上書きしました。";

fn corruption_notice(backed_up: bool) -> SettingsNotice {
    SettingsNotice::new(if backed_up {
        NOTICE_BACKED_UP
    } else {
        NOTICE_BACKUP_FAILED
    })
}

// Process-wide state for the load -> save sequence performed at startup. The
// notice is drained once by the shell; the raw object is refreshed after every
// successful save so repeated saves keep the same forward-compatible fields.
static LAST_LOADED: Mutex<Option<serde_json::Map<String, serde_json::Value>>> = Mutex::new(None);
static PENDING_NOTICE: Mutex<Option<SettingsNotice>> = Mutex::new(None);
// Serializes the whole read-compare-write-refresh sequence inside this process.
// See the locking-scope note in the module docs: std has no portable flock, so
// this is not a cross-process CAS (HB-NATIVE).
static SAVE_LOCK: Mutex<()> = Mutex::new(());
static SAVE_CONFLICT: AtomicBool = AtomicBool::new(false);

const LOCK_MAX_ATTEMPTS: u32 = 20;
const LOCK_MIN_BACKOFF_MS: u64 = 5;
const LOCK_MAX_BACKOFF_MS: u64 = 25;

/// Sibling advisory exclusive lock (`settings.json.lock`) held across a
/// read-merge-write or load-with-backup sequence (R3).
struct SettingsFileLock {
    file: fs::File,
}

impl Drop for SettingsFileLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| OsString::from(FILE_NAME));
    name.push(".lock");
    path.with_file_name(name)
}

fn acquire_file_lock(path: &Path) -> io::Result<SettingsFileLock> {
    if let Some(parent) = path.parent() {
        crate::private_dir::ensure_private_dir_chain(parent)?;
    }
    let lock_path = lock_path_for(path);
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "settings lock path is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "settings lock path is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    for attempt in 0..LOCK_MAX_ATTEMPTS {
        match FileExt::try_lock(&file) {
            Ok(()) => return Ok(SettingsFileLock { file }),
            Err(fs4::TryLockError::WouldBlock) => {
                if attempt + 1 == LOCK_MAX_ATTEMPTS {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "設定ファイルのロックを取得できませんでした",
                    ));
                }
                let delay = (LOCK_MIN_BACKOFF_MS + attempt as u64).min(LOCK_MAX_BACKOFF_MS);
                std::thread::sleep(Duration::from_millis(delay));
            }
            Err(fs4::TryLockError::Error(err)) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "設定ファイルのロックを取得できませんでした",
    ))
}

/// Returns and clears whether the last save overwrote a concurrent edit to the
/// same known field (`SAVE_CONFLICT`).
pub fn take_save_conflict() -> bool {
    SAVE_CONFLICT.swap(false, Ordering::AcqRel)
}

fn has_same_field_conflict(
    settings: &Settings,
    baseline: Option<&serde_json::Map<String, serde_json::Value>>,
    disk: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    let (Some(base), Some(disk)) = (baseline, disk) else {
        return false;
    };
    let mut effective = settings.clone();
    if effective.version <= CURRENT_VERSION {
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
        if let (Some(base_val), Some(disk_val)) = (base.get(&key), disk.get(&key)) {
            if &ours_val != base_val && disk_val != base_val && &ours_val != disk_val {
                return true;
            }
        }
    }
    false
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Returns the settings file path, if a configuration directory can be found.
///
/// Thin wrapper: read the three supported environment variables once and pass
/// them to the pure `config_path_from`. Keeping the environment read here is
/// what makes every selection branch testable without mutating process-global
/// state (the test runner is parallel).
pub fn config_path() -> Option<PathBuf> {
    config_path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("APPDATA"),
        std::env::var_os("HOME"),
    )
}

/// Pure counterpart of [`config_path`]: builds the settings file path from
/// explicit environment values so tests can pin each branch directly.
fn config_path_from(
    xdg: Option<OsString>,
    appdata: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    config_dir_from(xdg, appdata, home).map(|directory| directory.join(FILE_NAME))
}

/// Refuse to create persistent files on virtual filesystems, matching the
/// `--export` writer (R47 settings-I/O audit).
fn is_virtual_fs_root(path: &Path) -> bool {
    path.components()
        .next()
        .is_some_and(|first| matches!(first, std::path::Component::RootDir))
        && path
            .components()
            .nth(1)
            .and_then(|first| first.as_os_str().to_str())
            .is_some_and(|top| matches!(top, "dev" | "proc" | "sys"))
}

/// Shared validation for a configuration root.
///
/// A relative root resolves against `$CWD` (the repository during development)
/// and would write settings into the source tree; virtual FS roots cannot hold
/// a durable settings file. Both the XDG override and the HOME fallback go
/// through this predicate, mirroring `usable_state_root` on the agent side.
fn usable_config_root(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        // `..` を含む絶対パスは先頭 2 コンポーネントの仮想 FS 判定をすり抜け
        // （例: `/home/u/../../dev/shm`）、ホーム外へ設定 file を書き出せる。
        // `Path::components()` は `.` を除去するが `..` は残すので明示的に拒否し、
        // 呼び出し側の安全な HOME 既定へフォールバックさせる。
        .filter(|path| {
            path.is_absolute()
                && !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                && !is_virtual_fs_root(path)
        })
}

/// Pure core of the configuration-directory selection.
///
/// Precedence is unchanged: a usable absolute `XDG_CONFIG_HOME`, then the
/// platform-specific root (`%APPDATA%` on Windows, `$HOME/Library/Application
/// Support` on macOS), then the absolute non-virtual `$HOME/.config` fallback.
/// `None` means no safe directory exists and settings must not be persisted.
fn config_dir_from(
    xdg: Option<OsString>,
    appdata: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(path) = usable_config_root(xdg) {
        return Some(path.join(APP_DIR));
    }

    // `appdata` is consulted only on Windows; keep the signature uniform so
    // callers and tests can supply every root on any host.
    #[cfg(not(target_os = "windows"))]
    let _ = &appdata;

    #[cfg(target_os = "windows")]
    {
        if let Some(value) = appdata {
            if !value.is_empty() {
                return Some(PathBuf::from(value).join(APP_DIR));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = home.as_ref() {
            return Some(
                PathBuf::from(home)
                    .join("Library/Application Support")
                    .join(APP_DIR),
            );
        }
    }

    usable_config_root(home).map(|home| home.join(".config").join(APP_DIR))
}

/// Test-only shorthand for the overwrite-all case (no baseline available).
///
/// Production saves go through [`save_to_path_with_baseline`] so concurrent
/// known-field edits survive; regressions that exercise the older contract call
/// this wrapper directly.
#[cfg(test)]
fn merged_map(
    settings: &Settings,
    raw: Option<&serde_json::Map<String, serde_json::Value>>,
) -> serde_json::Map<String, serde_json::Value> {
    merged_map_with_baseline(settings, None, raw)
}

/// Outcome of reading the settings file, including the reason for a fallback.
enum ReadOutcome {
    Loaded(SettingsDocument),
    Missing,
    Corrupt { backed_up: bool },
    Io(io::Error),
}

/// Reads and classifies the settings file. Corrupt input is moved aside here
/// so the public loader and the regression tests share one backup path.
fn read_document(path: &Path) -> ReadOutcome {
    // A FIFO at the settings path blocks `read_to_string` forever waiting for
    // a writer. Treat every non-regular destination as corrupt and back it up
    // instead (R47 settings-I/O audit, same guard as the --export writer).
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_file() {
            return ReadOutcome::Corrupt {
                backed_up: backup_corrupt_file(path),
            };
        }
    }
    let text = match read_bounded(path) {
        Ok(text) => text,
        Err(error) => {
            // Invalid UTF-8 and over-limit files are both InvalidData; preserve
            // those bytes too.
            // A directory at the settings path gives IsADirectory (not
            // InvalidData); rename can move it aside just as well, otherwise
            // every later save would fail and leak temp files (R25 audit).
            if error.kind() == io::ErrorKind::InvalidData || path.is_dir() {
                return ReadOutcome::Corrupt {
                    backed_up: backup_corrupt_file(path),
                };
            }
            if error.kind() == io::ErrorKind::NotFound {
                return ReadOutcome::Missing;
            }
            return ReadOutcome::Io(error);
        }
    };
    match parse_document(&text) {
        Some(document) => ReadOutcome::Loaded(document),
        None => ReadOutcome::Corrupt {
            backed_up: backup_corrupt_file(path),
        },
    }
}

fn load_from_path(path: Option<&Path>) -> Settings {
    let Some(path) = path else {
        return Settings::default();
    };
    let _guard = lock(&SAVE_LOCK);
    // R3 §4: run initial read + corrupt backup inside the advisory file lock
    // when available, falling back gracefully so startup is never blocked.
    let _file_lock = acquire_file_lock(path).ok();
    match read_document(path) {
        ReadOutcome::Loaded(document) => {
            *lock(&LAST_LOADED) = Some(document.raw);
            *lock(&PENDING_NOTICE) = None;
            document.settings
        }
        ReadOutcome::Missing => {
            *lock(&LAST_LOADED) = None;
            *lock(&PENDING_NOTICE) = None;
            Settings::default()
        }
        ReadOutcome::Corrupt { backed_up } => {
            *lock(&LAST_LOADED) = None;
            let notice = corruption_notice(backed_up);
            *lock(&PENDING_NOTICE) = Some(notice.clone());
            // Log the fixed text only: the full path usually contains the
            // user's home directory and account name.
            eprintln!("gpui-task-manager: {}", notice.text);
            Settings::default()
        }
        ReadOutcome::Io(error) => {
            *lock(&LAST_LOADED) = None;
            *lock(&PENDING_NOTICE) = Some(SettingsNotice::new(NOTICE_UNREADABLE));
            eprintln!(
                "gpui-task-manager: 設定を読み込めません ({}): {error}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            Settings::default()
        }
    }
}

/// Loads settings and returns the pending configuration notice, if any.
///
/// Shells that show a persistent status should call this once at startup. The
/// notice is drained, so a later call returns `None` until the next corrupt
/// load. The same notice is also available through [`take_pending_notice`] for
/// shells that call [`load_with_notice`] directly.
pub fn load_with_notice() -> (Settings, Option<SettingsNotice>) {
    load_from_path_with_notice(config_path().as_deref())
}

/// Path-injected variant of [`load_with_notice`], also used by the tests.
fn load_from_path_with_notice(path: Option<&Path>) -> (Settings, Option<SettingsNotice>) {
    let settings = load_from_path(path);
    (settings, take_pending_notice())
}

/// Takes the redacted notice recorded by the last [`load_with_notice`], if any.
pub fn take_pending_notice() -> Option<SettingsNotice> {
    lock(&PENDING_NOTICE).take()
}

/// Reads the raw JSON object currently at `path` without interpreting it.
///
/// Unlike [`read_document`] this has no backup side effect and accepts any JSON
/// object, so a value written by a newer shell is usable as the merge base even
/// when a known field has a type this build cannot deserialize (C2-SETTINGS).
fn raw_from_path(path: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    // Apply the same cap and BOM handling as the load path: a BOM-prefixed file
    // must still act as the merge base so its unknown fields survive a save.
    let text = read_bounded(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(strip_bom(&text)).ok()?;
    value.as_object().cloned()
}

/// Writes a three-way-merged document to `path` and returns the saved object.
///
/// The destination is re-read immediately before merging so a parallel tab or
/// instance that wrote a newer `version` or extra fields after our load cannot
/// be silently rolled back by this save (C2-SETTINGS). The baseline is supplied
/// explicitly: production passes the snapshot from the last load/save, while
/// tests pass their own to simulate two instances without racing on
/// process-wide state. No global state is touched here.
#[cfg(test)]
fn save_to_path_with_baseline(
    path: &Path,
    settings: &Settings,
    baseline: Option<&serde_json::Map<String, serde_json::Value>>,
) -> io::Result<serde_json::Map<String, serde_json::Value>> {
    let disk = raw_from_path(path);
    let theirs = disk.as_ref().or(baseline);
    let map = merged_map_with_baseline(settings, baseline, theirs);
    let json = serde_json::to_string_pretty(&map)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    save_raw_to(path, &json)?;
    Ok(map)
}

/// Merges against the destination's latest raw object and writes it atomically.
///
/// Known fields unchanged since our last load/save keep the value another
/// instance just wrote (HB-NATIVE); the in-memory snapshot is used only when
/// the destination cannot be read at all. [`SAVE_LOCK`] serializes the whole
/// sequence in-process; see the module docs for why this is not a cross-process
/// CAS.
fn save_to_path(path: &Path, settings: &Settings) -> io::Result<()> {
    let _guard = lock(&SAVE_LOCK);
    let _file_lock = acquire_file_lock(path)?;
    let baseline = lock(&LAST_LOADED).clone();
    let disk = raw_from_path(path);
    if has_same_field_conflict(settings, baseline.as_ref(), disk.as_ref()) {
        SAVE_CONFLICT.store(true, Ordering::Release);
    }
    let theirs = disk.as_ref().or(baseline.as_ref());
    let map = merged_map_with_baseline(settings, baseline.as_ref(), theirs);
    let json = serde_json::to_string_pretty(&map)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    save_raw_to(path, &json)?;
    *lock(&LAST_LOADED) = Some(map);
    Ok(())
}

/// Inserts or updates a single unknown field under the same R3 cross-process
/// lock so concurrent writers preserve forward-compatible keys.
#[allow(dead_code)]
pub fn save_unknown_field(path: &Path, key: &str, value: serde_json::Value) -> io::Result<()> {
    let _guard = lock(&SAVE_LOCK);
    let _file_lock = acquire_file_lock(path)?;
    let mut map = raw_from_path(path).unwrap_or_default();
    map.insert(key.to_string(), value);
    let json = serde_json::to_string_pretty(&map)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    save_raw_to(path, &json)
}

/// Raises the persisted `version` monotonically under the R3 cross-process
/// lock without touching other fields or opaque future versions.
#[allow(dead_code)]
pub fn save_version(path: &Path, version: u32) -> io::Result<()> {
    let _guard = lock(&SAVE_LOCK);
    let _file_lock = acquire_file_lock(path)?;
    let mut map = raw_from_path(path).unwrap_or_default();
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
    let json = serde_json::to_string_pretty(&map)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    save_raw_to(path, &json)
}

/// Saves settings atomically to the platform configuration directory.
///
/// Unknown fields and a newer `version` written by any instance are preserved,
/// including values written since the last load in this process.
pub fn save(settings: &Settings) -> io::Result<()> {
    let path = config_path().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "設定ディレクトリを特定できません")
    })?;
    save_to_path(&path, settings)
}

/// Picks the first unused backup path for `stem`.
///
/// `exists` is injected so this stays testable without touching the disk. The
/// counter is unbounded: a finite range could exhaust and fall back to an
/// existing path, silently overwriting an earlier backup (R25 audit).
fn backup_candidate(stem: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let mut os = stem.as_os_str().to_os_string();
    for counter in 0..u64::MAX {
        if counter > 0 {
            os.push(format!("-{counter}"));
        }
        let candidate = PathBuf::from(&os);
        if !exists(&candidate) {
            return candidate;
        }
        if counter > 0 {
            // Drop the previous suffix before appending the next one.
            os = stem.as_os_str().to_os_string();
        }
    }
    // `u64::MAX` candidates exhausted: never overwrite an existing backup.
    // The caller will still move the corrupt file aside under this name only
    // if it does not exist; otherwise it logs and leaves the original in place.
    stem.with_file_name(format!(
        "{}-overflow",
        stem.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// Sort key for a corrupt backup file name: fixed-width timestamp, then the
/// numeric `-N` collision suffix.
///
/// The timestamp is 16 hex digits, so lexicographic order is oldest first. The
/// `-N` suffix must be compared numerically: string order would place `-10`
/// before `-2` and prune the wrong backup. Anything without the exact prefix
/// and timestamp shape (including the `-overflow` fallback) is rejected, so
/// the retention sweep cannot delete unrelated files.
fn backup_sort_key(name: &str, prefix: &str) -> Option<(String, u64)> {
    let rest = name.strip_prefix(prefix)?;
    let (timestamp, suffix) = match rest.split_once('-') {
        Some((timestamp, suffix)) => (timestamp, suffix.parse::<u64>().ok()?),
        None => (rest, 0),
    };
    if timestamp.len() != 16 || !timestamp.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((timestamp.to_string(), suffix))
}

/// Removes the oldest backups beyond [`CORRUPT_BACKUP_LIMIT`].
///
/// Listing or deletion failures are ignored: cleanup must never turn a backup
/// problem into a startup failure, matching the existing backup policy.
fn prune_corrupt_backups(parent: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let mut backups: Vec<(PathBuf, (String, u64))> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = backup_sort_key(&name, prefix)?;
            Some((entry.path(), key))
        })
        .collect();
    backups.sort_by(|left, right| left.1.cmp(&right.1));
    for (path, _) in backups.into_iter().rev().skip(CORRUPT_BACKUP_LIMIT) {
        let _ = fs::remove_file(path);
    }
}

/// Moves a corrupt settings file aside before the next save overwrites it.
///
/// Returns `true` only when the rename succeeded; failures are logged and
/// reported through a fixed notice, so a backup problem never turns into a
/// startup failure.
fn backup_corrupt_file(path: &Path) -> bool {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    backup_corrupt_file_at(path, nanos)
}

/// Timestamp-injected variant of [`backup_corrupt_file`].
///
/// Tests pin the retention order with explicit timestamps instead of relying
/// on wall-clock resolution between consecutive backups.
fn backup_corrupt_file_at(path: &Path, nanos: u128) -> bool {
    // Keep the path as OsString: `.display().to_string()` replaces non-UTF-8
    // bytes with U+FFFD, which could point `rename` at a different directory
    // and silently lose the corrupt data (R26 settings audit).
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from(FILE_NAME));
    let original = name.clone();
    name.push(format!(".corrupt-{nanos:016x}"));
    let stem = path.with_file_name(name);
    let candidate = backup_candidate(&stem, |candidate| candidate.exists());
    match fs::rename(path, &candidate) {
        Ok(()) => {
            // A non-UTF-8 file name conservatively matches nothing and leaves
            // older backups in place rather than guessing which ones to delete.
            let mut prefix = original.to_string_lossy().into_owned();
            prefix.push_str(".corrupt-");
            if let Some(parent) = candidate.parent() {
                prune_corrupt_backups(parent, &prefix);
            }
            true
        }
        Err(error) => {
            eprintln!(
                "gpui-task-manager: 破損設定のバックアップに失敗 ({}): {error}",
                candidate.file_name().unwrap_or_default().to_string_lossy()
            );
            false
        }
    }
}

/// Loads a settings document from an explicit path (regression tests only).
#[cfg(test)]
pub(crate) fn load_document_from(path: &Path) -> io::Result<SettingsDocument> {
    match read_document(path) {
        ReadOutcome::Loaded(document) => Ok(document),
        ReadOutcome::Missing => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "設定ファイルがありません",
        )),
        ReadOutcome::Corrupt { .. } => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "保存された設定を解析できません",
        )),
        ReadOutcome::Io(error) => Err(error),
    }
}

/// Loads settings from an explicit path (regression tests only).
#[cfg(test)]
pub(crate) fn load_from(path: &Path) -> io::Result<Settings> {
    load_document_from(path).map(|document| document.settings)
}

/// Writes settings atomically to an explicit path, without preserving any
/// document loaded elsewhere (regression tests only).
#[cfg(test)]
pub(crate) fn save_to(path: &Path, settings: &Settings) -> io::Result<()> {
    let map = merged_map(settings, None);
    let json = serde_json::to_string_pretty(&map)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    save_raw_to(path, &json)
}

/// Atomically writes an already-serialized JSON document.
fn save_raw_to(path: &Path, json: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        crate::private_dir::ensure_private_dir_chain(parent)?;
    }
    // PID + monotonic nonce: a recycled PID must not collide with a stale
    // temporary file left by an earlier process.
    static SAVE_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SAVE_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let temporary = path.with_extension(format!(
        "json.tmp.{}.{:x}.{:x}",
        std::process::id(),
        nanos,
        nonce
    ));
    let written = (|| {
        #[cfg(unix)]
        {
            // `.mode(0o600)` alone is still masked by the process umask (e.g.
            // `umask 0777` yields 0000). `set_permissions` uses fchmod, which
            // ignores umask, so the final file stays readable next launch.
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut file = fs::OpenOptions::new()
                .write(true)
                // Refuse to follow a pre-planted symlink at the temporary
                // path; a stale file must never be truncated (R47 audit).
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(json.as_bytes())?;
        }
        #[cfg(not(unix))]
        fs::write(&temporary, json)?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if written.is_err() {
        // Leave no half-written temp file behind on a failed save (R25 audit).
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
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
}
