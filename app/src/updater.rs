//! Zero-dependency GitHub Releases updater with SHA-256 verification and
//! atomic self-replacement.
//!
//! Uses `curl` with strict HTTPS / TLS 1.2 flags and an explicit host/path
//! allowlist so no extra HTTP crates are pulled into the dependency graph.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    url.starts_with(ALLOWED_DOWNLOAD_PREFIX)
        && !url.contains("..")
        && !url.chars().any(char::is_control)
        && !url.contains('\\')
}

/// Parses a `vX.Y.Z` or `X.Y.Z` semantic version triple (ignoring pre-release
/// or build metadata suffixes).
pub fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let trimmed = version.trim().trim_start_matches('v');
    let core = trimmed.split(['-', '+']).next().unwrap_or(trimmed);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `true` when `latest` is strictly newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Extracts the expected lowercase hex SHA-256 digest for `asset_name` from a
/// standard `SHA256SUMS` file (`<hex>  <filename>` or `<hex> *<filename>`).
pub fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let digest = parts.next()?;
        let file_token = parts.next()?.trim_start_matches('*');
        let file_base = file_token.rsplit('/').next().unwrap_or(file_token);
        if file_base == asset_name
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
    if !is_newer_version(current_version, tag) {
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
    let temp_path = temp_sibling_path(install_dir, ".gpui-task-manager.update");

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

    if let Err(err) = fs::rename(&temp_path, &exe_path) {
        let _ = fs::remove_file(&temp_path);
        return UpdateStatus::Error(format!("バイナリ置換失敗: {err}"));
    }

    UpdateStatus::Installed {
        version: version.to_string(),
    }
}

fn temp_sibling_path(dir: &Path, prefix: &str) -> PathBuf {
    let pid = std::process::id();
    dir.join(format!("{prefix}.{pid}.tmp"))
}

fn fetch_https_text(url: &str, max_bytes: u64) -> Result<String, String> {
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "15",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: gpui-task-manager-updater",
            url,
        ])
        .output()
        .map_err(|err| format!("curl 実行失敗: {err}"))?;
    if !output.status.success() {
        return Err(format!("HTTPS 取得失敗 (status {})", output.status));
    }
    if output.stdout.len() as u64 > max_bytes {
        return Err("レスポンスサイズが上限を超えています".to_string());
    }
    String::from_utf8(output.stdout).map_err(|err| format!("UTF-8 変換失敗: {err}"))
}

fn download_https_file(url: &str, dest: &Path, max_bytes: u64) -> Result<(), String> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| "一時ファイルパスが不正です".to_string())?;
    let status = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "120",
            "--max-filesize",
            &max_bytes.to_string(),
            "-o",
            dest_str,
            url,
        ])
        .status()
        .map_err(|err| format!("ダウンロード起動失敗: {err}"))?;
    if !status.success() {
        return Err(format!("ダウンロード失敗 (status {status})"));
    }
    let meta = fs::metadata(dest).map_err(|err| format!("ダウンロード検証失敗: {err}"))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes {
        return Err("ダウンロードファイルサイズが不正です".to_string());
    }
    Ok(())
}

fn compute_sha256(path: &Path) -> Result<String, String> {
    let path_str = path
        .to_str()
        .ok_or_else(|| "検証ファイルパスが不正です".to_string())?;
    let output = Command::new("sha256sum")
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
    // Sanity-read check to ensure file descriptor is readable before rename.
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
    fn semver_comparison_handles_v_prefix_and_suffix() {
        assert_eq!(parse_semver("v0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_semver("1.2.3-rc.1"), Some((1, 2, 3)));
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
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
    }

    #[test]
    fn parse_sha256sums_matches_expected_asset_name() {
        let digest = "a3fd18142c42054de38acffc4745035e8aaa6cfc2a48ffeac4d53310aafb0146";
        let sums = format!(
            "# generated checksums\n{digest}  gpui-task-manager-linux-x86_64\n0000000000000000000000000000000000000000000000000000000000000000  other\n"
        );
        assert_eq!(
            parse_sha256_for_asset(&sums, LINUX_ASSET_NAME).as_deref(),
            Some(digest)
        );
        assert_eq!(parse_sha256_for_asset(&sums, "missing"), None);
    }
}
