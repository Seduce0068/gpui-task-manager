use std::path::Path;

const MAX_TOKEN_FILE_BYTES: u64 = 64 * 1024;

#[cfg(unix)]
fn open_token_file(path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                format!(
                    "トークンファイルは通常のファイルにしてください ({})",
                    path.display()
                )
            } else {
                format!("トークンファイルを読めません ({}): {err}", path.display())
            }
        })
}

#[cfg(not(unix))]
fn open_token_file(path: &Path) -> Result<std::fs::File, String> {
    let sym_meta = std::fs::symlink_metadata(path)
        .map_err(|err| format!("トークンファイルを読めません ({}): {err}", path.display()))?;
    if !sym_meta.file_type().is_file() {
        return Err(format!(
            "トークンファイルは通常のファイルにしてください ({})",
            path.display()
        ));
    }
    std::fs::File::open(path)
        .map_err(|err| format!("トークンファイルを読めません ({}): {err}", path.display()))
}

/// Reads a bearer token from a file, trimming the trailing newline.
///
/// Preferred over `--token`: file contents are not exposed through
/// `/proc/<pid>/cmdline`. Empty files, symlinks, non-regular files (such as
/// FIFOs), and files larger than 64 KiB are rejected.
pub(crate) fn read_token_file(path: &Path) -> Result<String, String> {
    use std::io::Read;

    // On Unix the file is opened with O_NOFOLLOW | O_NONBLOCK first and its
    // metadata comes from the opened descriptor, so a symlink swapped in after
    // a pre-check cannot redirect the read and a FIFO cannot block. The fd
    // checks below reject anything that is not a regular file.
    let file = open_token_file(path)?;
    let meta = file.metadata().map_err(|err| {
        format!(
            "トークンファイルの属性を読めません ({}): {err}",
            path.display()
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "トークンファイルは通常のファイルにしてください ({})",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "トークンファイルの権限が緩すぎます ({}): 0600 にしてください (現在 {:04o})",
                path.display(),
                mode & 0o777
            ));
        }
    }
    let mut contents = String::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(|err| format!("トークンファイルを読めません ({}): {err}", path.display()))?;
    if contents.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(format!(
            "トークンファイルが大きすぎます ({}): 64KiB 以下にしてください",
            path.display()
        ));
    }
    let token = contents.trim();
    if token.is_empty() {
        return Err(format!("トークンファイルが空です: {}", path.display()));
    }
    Ok(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_file_is_trimmed_and_empty_files_are_rejected() {
        let path =
            std::env::temp_dir().join(format!("tm-agent-token-{}-{}", std::process::id(), "read"));
        std::fs::write(&path, "secret-token\n").expect("write token file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("set 0600");
        }
        assert_eq!(read_token_file(&path).expect("read token"), "secret-token");
        std::fs::write(&path, "   \n").expect("write empty token file");
        assert!(read_token_file(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn unix_open_uses_nofollow_and_nonblock_before_validating_the_fd() {
        let production = include_str!("token_file.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production section");
        assert!(
            production.contains("custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)"),
            "token files must be opened with O_NOFOLLOW | O_NONBLOCK"
        );
        assert!(
            production.contains("file.metadata()"),
            "regular-file validation must use the opened descriptor"
        );
    }

    #[test]
    #[cfg(unix)]
    fn token_file_rejects_group_or_other_readability() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("tm-agent-token-{}-mode", std::process::id()));
        std::fs::write(&path, "secret-token\n").expect("write token file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("set 0644");
        let error = read_token_file(&path).expect_err("0644 must be rejected");
        assert!(error.contains("0600"), "{error}");
        for mode in [0o620, 0o602] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .expect("set group/other writable mode");
            let error = read_token_file(&path).expect_err("group/other writable must be rejected");
            assert!(error.contains("0600"), "{error}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn read_token_file_rejects_fifo_symlink_and_oversized_file() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!(
            "tm-agent-token-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let real = dir.join("real.token");
        std::fs::write(&real, "secret-token\n").expect("write real token");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert_eq!(read_token_file(&real).as_deref(), Ok("secret-token"));

        let link = dir.join("link.token");
        symlink(&real, &link).expect("create symlink");
        let err = read_token_file(&link).expect_err("symlink must be rejected");
        assert!(err.contains("通常のファイル"), "{err}");

        let fifo = dir.join("pipe.token");
        let status = Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo must succeed");
        let err = read_token_file(&fifo).expect_err("FIFO must be rejected without blocking");
        assert!(err.contains("通常のファイル"), "{err}");

        let huge = dir.join("huge.token");
        std::fs::write(&huge, vec![b'a'; (MAX_TOKEN_FILE_BYTES as usize) + 1])
            .expect("write oversized token");
        std::fs::set_permissions(&huge, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let err = read_token_file(&huge).expect_err("oversized file must be rejected");
        assert!(err.contains("大きすぎます"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
