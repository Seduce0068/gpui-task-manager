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
#[path = "settings/tests.rs"]
mod tests;
