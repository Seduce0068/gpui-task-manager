//! Zero-dependency GitHub Releases updater with SHA-256 verification and
//! atomic self-replacement.
//!
//! Uses `curl` with strict HTTPS / TLS 1.2 flags (including redirect
//! enforcement) and an explicit host/path allowlist so no extra HTTP crates
//! are pulled into the dependency graph.

use std::cmp::Ordering;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Whether self-update is supported on the current OS and CPU architecture.
pub const PLATFORM_SUPPORTED: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));
/// GitHub Releases API endpoint for this repository.
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/Seduce0068/gpui-task-manager/releases/latest";
/// Allowed download URL prefix for release assets.
pub const ALLOWED_DOWNLOAD_PREFIX: &str =
    "https://github.com/Seduce0068/gpui-task-manager/releases/download/";
/// Release asset name for the Linux x86_64 binary.
pub const LINUX_ASSET_NAME: &str = "gpui-task-manager-linux-x86_64";
/// Release checksums manifest asset name.
pub const SHA256SUMS_ASSET_NAME: &str = "SHA256SUMS";
/// Maximum accepted metadata/checksum response size (1 MiB).
const MAX_META_BYTES: u64 = 1024 * 1024;
/// Maximum accepted binary download size (128 MiB).
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;

/// State of the in-app updater displayed in the settings modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateStatus {
    /// No check has been run in this session.
    Idle,
    /// Checking GitHub Releases API.
    Checking,
    /// Current binary is already up to date.
    UpToDate {
        /// Latest reported version tag.
        latest: String,
    },
    /// A newer verified release is available for installation.
    Available {
        /// Latest version tag (e.g. `v0.2.0`).
        version: String,
        /// Verified HTTPS download URL for the binary asset.
        asset_url: String,
        /// Expected lowercase hex SHA-256 digest from `SHA256SUMS`.
        sha256: String,
    },
    /// Downloading, verifying, and replacing the binary.
    Installing {
        /// Version tag being installed.
        version: String,
    },
    /// Update installed atomically; restart to run the new version.
    Installed {
        /// Installed version tag.
        version: String,
    },
    /// Check or installation failed.
    Error(String),
}

/// Validates that a download URL belongs strictly to this repository's
/// GitHub Releases download prefix over HTTPS.
pub fn is_allowed_download_url(url: &str) -> bool {
    let Some(suffix) = url.strip_prefix(ALLOWED_DOWNLOAD_PREFIX) else {
        return false;
    };
    if suffix.is_empty()
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
        || suffix.contains("..")
        || suffix.contains('\\')
        || suffix.contains('?')
        || suffix.contains('#')
        || suffix.contains('@')
    {
        return false;
    }
    let lower = suffix.to_ascii_lowercase();
    !lower.contains("%2e") && !lower.contains("%2f") && !lower.contains("%5c")
}

/// Parsed semantic version with optional pre-release identifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    /// Major version number.
    pub major: u64,
    /// Minor version number.
    pub minor: u64,
    /// Patch version number.
    pub patch: u64,
    /// Dot-separated pre-release identifiers (empty for stable releases).
    pub prerelease: Vec<String>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(
                || match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => {
                        for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                            let ord = match (a.parse::<u64>(), b.parse::<u64>()) {
                                (Ok(na), Ok(nb)) => na.cmp(&nb),
                                (Ok(_), Err(_)) => Ordering::Less,
                                (Err(_), Ok(_)) => Ordering::Greater,
                                (Err(_), Err(_)) => a.cmp(b),
                            };
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                        self.prerelease.len().cmp(&other.prerelease.len())
                    }
                },
            )
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a `vX.Y.Z` or `X.Y.Z` semantic version (with optional pre-release
/// and build metadata). Rejects repeated `v` prefixes such as `vv1.2.3`.
pub fn parse_semver(version: &str) -> Option<SemVer> {
    let trimmed = version.trim();
    let without_v = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let without_build = without_v.split('+').next().unwrap_or(without_v);
    let (core, pre_raw) = match without_build.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p)),
        Some(_) => return None,
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let prerelease = match pre_raw {
        Some(raw) => {
            let ids: Vec<String> = raw.split('.').map(str::to_string).collect();
            if ids.iter().any(String::is_empty) {
                return None;
            }
            ids
        }
        None => Vec::new(),
    };
    Some(SemVer {
        major,
        minor,
        patch,
        prerelease,
    })
}

/// Returns `true` when `latest` is strictly newer than `current`.
#[cfg(test)]
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Extracts the expected lowercase hex SHA-256 digest for `asset_name` from a
/// standard `SHA256SUMS` file (`<hex>  <filename>` or `<hex> *<filename>`).
///
/// Malformed lines are skipped; only exact filename matches are accepted.
pub fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(digest) = parts.next() else {
            continue;
        };
        let Some(raw_token) = parts.next() else {
            continue;
        };
        let file_token = raw_token.strip_prefix('*').unwrap_or(raw_token);
        if file_token == asset_name
            && digest.len() == 64
            && digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(digest.to_ascii_lowercase());
        }
    }
    None
}

/// Checks the latest GitHub Release and returns the resulting [`UpdateStatus`].
pub fn check_for_update(current_version: &str) -> UpdateStatus {
    if !PLATFORM_SUPPORTED {
        return UpdateStatus::Error("自動更新は Linux x86_64 のみ対応しています".to_string());
    }
    let body = match fetch_https_text(RELEASES_API_URL, MAX_META_BYTES) {
        Ok(text) => text,
        Err(err) => return UpdateStatus::Error(err),
    };
    let parsed: serde_json::Value = match serde_json::from_str(&body) {
        Ok(value) => value,
        Err(err) => return UpdateStatus::Error(format!("リリース情報解析失敗: {err}")),
    };
    let Some(tag) = parsed.get("tag_name").and_then(|v| v.as_str()) else {
        return UpdateStatus::Error("tag_name が見つかりません".to_string());
    };
    let Some(current_ver) = parse_semver(current_version) else {
        return UpdateStatus::Error(format!("現在バージョン形式が不正です: {current_version}"));
    };
    let Some(latest_ver) = parse_semver(tag) else {
        return UpdateStatus::Error(format!("最新タグ形式が不正です: {tag}"));
    };
    if latest_ver <= current_ver {
        return UpdateStatus::UpToDate {
            latest: tag.to_string(),
        };
    }

    let Some(assets) = parsed.get("assets").and_then(|v| v.as_array()) else {
        return UpdateStatus::Error("リリースアセットが見つかりません".to_string());
    };

    let find_url = |name: &str| {
        assets.iter().find_map(|asset| {
            if asset.get("name").and_then(|v| v.as_str()) == Some(name) {
                asset
                    .get("browser_download_url")
                    .and_then(|v| v.as_str())
                    .filter(|u| is_allowed_download_url(u))
                    .map(str::to_string)
            } else {
                None
            }
        })
    };

    let Some(asset_url) = find_url(LINUX_ASSET_NAME) else {
        return UpdateStatus::Error(format!("{LINUX_ASSET_NAME} がリリースにありません"));
    };
    let Some(sums_url) = find_url(SHA256SUMS_ASSET_NAME) else {
        return UpdateStatus::Error("SHA256SUMS がリリースにありません".to_string());
    };

    let sums_text = match fetch_https_text(&sums_url, MAX_META_BYTES) {
        Ok(text) => text,
        Err(err) => return UpdateStatus::Error(format!("SHA256SUMS 取得失敗: {err}")),
    };
    let Some(sha256) = parse_sha256_for_asset(&sums_text, LINUX_ASSET_NAME) else {
        return UpdateStatus::Error("対象バイナリの SHA-256 が見つかりません".to_string());
    };

    UpdateStatus::Available {
        version: tag.to_string(),
        asset_url,
        sha256,
    }
}

/// Downloads, verifies SHA-256, and atomically replaces the current executable.
pub fn install_update(version: &str, asset_url: &str, expected_sha256: &str) -> UpdateStatus {
    if !PLATFORM_SUPPORTED {
        return UpdateStatus::Error("自動更新は Linux x86_64 のみ対応しています".to_string());
    }
    if !is_allowed_download_url(asset_url) {
        return UpdateStatus::Error("許可されていないダウンロード URL です".to_string());
    }
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return UpdateStatus::Error("SHA-256 形式が不正です".to_string());
    }

    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => return UpdateStatus::Error(format!("実行パス取得失敗: {err}")),
    };
    let Some(install_dir) = exe_path.parent() else {
        return UpdateStatus::Error("設置先ディレクトリが不明です".to_string());
    };
    let temp_path = match create_exclusive_temp_path(install_dir, ".gpui-task-manager.update") {
        Ok(path) => path,
        Err(err) => return UpdateStatus::Error(err),
    };

    if let Err(err) = download_https_file(asset_url, &temp_path, MAX_BINARY_BYTES) {
        let _ = fs::remove_file(&temp_path);
        return UpdateStatus::Error(err);
    }

    let actual_sha = match compute_sha256(&temp_path) {
        Ok(digest) => digest,
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            return UpdateStatus::Error(err);
        }
    };
    if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(&temp_path);
        return UpdateStatus::Error("SHA-256 検証に失敗しました（更新中止）".to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&temp_path);
            return UpdateStatus::Error(format!("実行権限付与失敗: {err}"));
        }
    }

    if let Err(err) = File::open(&temp_path).and_then(|f| f.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return UpdateStatus::Error(format!("同期失敗: {err}"));
    }

    if let Err(err) = fs::rename(&temp_path, &exe_path) {
        let _ = fs::remove_file(&temp_path);
        return UpdateStatus::Error(format!("バイナリ置換失敗: {err}"));
    }

    UpdateStatus::Installed {
        version: version.to_string(),
    }
}

fn create_exclusive_temp_path(dir: &Path, prefix: &str) -> Result<PathBuf, String> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..8u32 {
        let candidate = dir.join(format!("{prefix}.{pid}.{nanos}.{attempt}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
                        let _ = fs::remove_file(&candidate);
                        return Err(format!("一時ファイル権限設定失敗: {err}"));
                    }
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("一時ファイル作成失敗: {err}")),
        }
    }
    Err("一時ファイルの作成に失敗しました".to_string())
}

fn truncate_stderr(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        String::new()
    } else {
        let clipped: String = line.chars().take(120).collect();
        format!(": {clipped}")
    }
}

fn fetch_https_text(url: &str, max_bytes: u64) -> Result<String, String> {
    let mut child = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "15",
            "--max-filesize",
            &max_bytes.to_string(),
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: gpui-task-manager-updater",
            "--",
            url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("curl 実行失敗: {err}"))?;

    let mut stdout_bytes = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut stdout_bytes)
            .map_err(|err| format!("curl 応答読込失敗: {err}"))?;
    }
    if stdout_bytes.len() as u64 > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return Err("レスポンスサイズが上限を超えています".to_string());
    }
    let mut stderr_bytes = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(4096).read_to_end(&mut stderr_bytes);
    }
    let status = child
        .wait()
        .map_err(|err| format!("curl 終了待機失敗: {err}"))?;
    if !status.success() {
        return Err(format!(
            "HTTPS 取得失敗 (status {}){}",
            status,
            truncate_stderr(&stderr_bytes)
        ));
    }
    String::from_utf8(stdout_bytes).map_err(|err| format!("UTF-8 変換失敗: {err}"))
}

fn download_https_file(url: &str, dest: &Path, max_bytes: u64) -> Result<(), String> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| "一時ファイルパスが不正です".to_string())?;
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "120",
            "--max-filesize",
            &max_bytes.to_string(),
            "-o",
            dest_str,
            "--",
            url,
        ])
        .output()
        .map_err(|err| format!("ダウンロード起動失敗: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "ダウンロード失敗 (status {}){}",
            output.status,
            truncate_stderr(&output.stderr)
        ));
    }
    let meta = fs::symlink_metadata(dest).map_err(|err| format!("ダウンロード検証失敗: {err}"))?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > max_bytes {
        return Err("ダウンロードファイルサイズが不正です".to_string());
    }
    Ok(())
}

fn compute_sha256(path: &Path) -> Result<String, String> {
    let path_str = path
        .to_str()
        .ok_or_else(|| "検証ファイルパスが不正です".to_string())?;
    let output = Command::new("sha256sum")
        .arg("--")
        .arg(path_str)
        .output()
        .map_err(|err| format!("sha256sum 実行失敗: {err}"))?;
    if !output.status.success() {
        return Err(format!("sha256sum 失敗 (status {})", output.status));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let digest = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| "sha256sum 出力が空です".to_string())?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("sha256sum 出力形式が不正です".to_string());
    }
    let mut file = File::open(path).map_err(|err| format!("再読込失敗: {err}"))?;
    let mut head = [0u8; 4];
    let _ = file
        .read(&mut head)
        .map_err(|err| format!("読込失敗: {err}"))?;
    Ok(digest.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert!(parse_semver("vv1.2.3").is_none());
        assert!(parse_semver("1.2.3-").is_none());
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.2.0-rc.1", "v0.2.0"));
        assert!(is_newer_version("0.2.0-rc.1", "v0.2.0-rc.2"));
        assert!(is_newer_version("0.2.0-alpha.2", "v0.2.0-alpha.10"));
        assert!(!is_newer_version("0.2.0", "v0.2.0-rc.1"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
        assert!(!is_newer_version("0.1.0", "v0.1.0"));
        assert!(!is_newer_version("0.1.0", "invalid"));
    }

    #[test]
    fn download_url_allowlist_blocks_untrusted_hosts_and_traversal() {
        assert!(is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/gpui-task-manager-linux-x86_64"
        ));
        assert!(!is_allowed_download_url(
            "http://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/a"
        ));
        assert!(!is_allowed_download_url(
            "https://evil.example/gpui-task-manager-linux-x86_64"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/../other"
        ));
        assert!(!is_allowed_download_url(ALLOWED_DOWNLOAD_PREFIX));
        assert!(!is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/a?foo=1"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/a#frag"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/%2e%2e/other"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/a%2Fb"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/a b"
        ));
        assert!(!is_allowed_download_url(
            "https://github.com/Seduce0068/gpui-task-manager/releases/download/v0.2.0/@evil"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn create_exclusive_temp_path_uses_private_0600_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "gtm-updater-tmp-mode-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = create_exclusive_temp_path(&dir, ".test-update").expect("create temp");
        let mode = fs::symlink_metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_sha256sums_skips_malformed_lines_and_requires_exact_name() {
        let digest = "a3fd18142c42054de38acffc4745035e8aaa6cfc2a48ffeac4d53310aafb0146";
        let upper = digest.to_ascii_uppercase();
        let sums = format!(
            "# generated checksums\nonly_one_token\n{upper}  subdir/gpui-task-manager-linux-x86_64\n{upper}  gpui-task-manager-linux-x86_64\n0000000000000000000000000000000000000000000000000000000000000000  other\n"
        );
        assert_eq!(
            parse_sha256_for_asset(&sums, LINUX_ASSET_NAME).as_deref(),
            Some(digest)
        );
        assert_eq!(parse_sha256_for_asset(&sums, "missing"), None);
    }
}
