//! Best-effort GPU telemetry reader (NVIDIA via `nvidia-smi`, AMD/Intel via Linux DRM sysfs).
//!
//! All OS-provided strings are sanitised at the probe boundary with
//! [`tm_core::sanitize::sanitize_display`], and no `unsafe` code or external
//! crates are used.

#[cfg(any(target_os = "linux", test))]
use tm_core::model::GpuSnapshot;
#[cfg(any(target_os = "linux", test))]
use tm_core::sanitize::{sanitize_display, MAX_NAME_CHARS};

#[cfg(target_os = "linux")]
use std::io::Read as _;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt as _;
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::thread::JoinHandle;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use crate::sysfs::read_bounded_text;

#[cfg(target_os = "linux")]
const MAX_GPU_SYSFS_BYTES: u64 = 4 * 1024;
#[cfg(target_os = "linux")]
const MAX_NVIDIA_SMI_OUTPUT_BYTES: usize = 64 * 1024;
#[cfg(target_os = "linux")]
const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(target_os = "linux")]
const NVIDIA_SMI_POLL_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(any(target_os = "linux", test))]
const BYTES_PER_MIB: u64 = 1_024 * 1_024;

/// Resolves the `nvidia-smi` executable once at probe startup so systems
/// without NVIDIA drivers never spawn subprocesses on each sample tick.
#[cfg(target_os = "linux")]
pub(crate) fn detect_nvidia_smi() -> Option<PathBuf> {
    for candidate in ["/usr/bin/nvidia-smi", "/usr/local/bin/nvidia-smi"] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("nvidia-smi");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Non-Linux placeholder: no `nvidia-smi` probing path is configured.
#[cfg(not(target_os = "linux"))]
pub(crate) fn detect_nvidia_smi() -> Option<std::path::PathBuf> {
    None
}

/// Collects point-in-time GPU metrics on Linux.
///
/// Prefers `nvidia-smi` when available (proprietary NVIDIA drivers do not
/// expose `gpu_busy_percent` under `/sys/class/drm`), and falls back to
/// reading `/sys/class/drm/card*/device/` sysfs attributes for AMD/Intel GPUs.
#[cfg(target_os = "linux")]
pub(crate) fn platform_gpu_snapshots(nvidia_smi: Option<&Path>) -> Vec<GpuSnapshot> {
    if let Some(bin) = nvidia_smi {
        let nvidia = query_nvidia_smi(bin);
        if !nvidia.is_empty() {
            return nvidia;
        }
    }
    read_drm_sysfs_gpus(Path::new("/sys/class/drm"))
}

/// Fallback for targets without a pinned zero-dependency GPU reader.
#[cfg(not(target_os = "linux"))]
pub(crate) fn platform_gpu_snapshots(
    _nvidia_smi: Option<&std::path::Path>,
) -> Vec<tm_core::model::GpuSnapshot> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn query_nvidia_smi(bin: &Path) -> Vec<GpuSnapshot> {
    let Some(text) = run_command_with_timeout(
        bin,
        &[
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu",
            "--format=csv,noheader,nounits",
        ],
        NVIDIA_SMI_TIMEOUT,
        MAX_NVIDIA_SMI_OUTPUT_BYTES,
    ) else {
        return Vec::new();
    };
    parse_nvidia_smi_csv(&text)
}

/// RAII guard ensuring a spawned subprocess group is terminated, reaped, and
/// its stdout reader thread is joined on every return path.
#[cfg(target_os = "linux")]
struct ProcessGroupGuard {
    child: Child,
    pgid: Option<rustix::process::Pid>,
    reaped: bool,
    stdout_eof: bool,
    reader: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl ProcessGroupGuard {
    fn new(child: Child) -> Self {
        let pgid = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        Self {
            child,
            pgid,
            reaped: false,
            stdout_eof: false,
            reader: None,
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if !self.reaped || !self.stdout_eof {
            if let Some(pgid) = self.pgid {
                let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
            }
            if !self.reaped {
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.reaped = true;
            }
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

/// Runs a subprocess with a wall-clock timeout and bounded stdout capture.
///
/// Stderr is sent to `/dev/null` so a verbose child can never block on a full
/// stderr pipe while we poll for exit. Stdout is drained concurrently on a
/// joinable helper thread and the child runs in its own process group so
/// timeout or error paths kill the entire process group (including any
/// grandchildren holding stdout open) and join the reader thread cleanly.
#[cfg(target_os = "linux")]
fn run_command_with_timeout(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Option<String> {
    let child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let mut guard = ProcessGroupGuard::new(child);

    let stdout = guard.child.stdout.take()?;
    let read_limit = (max_bytes as u64).saturating_add(1);
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("gpu-probe-stdout".into())
        .spawn(move || {
            let mut stdout = stdout;
            let mut bytes = Vec::new();
            let result = stdout
                .by_ref()
                .take(read_limit)
                .read_to_end(&mut bytes)
                .map(|_| bytes);
            let _ = tx.send(result);
        })
        .ok()?;
    guard.reader = Some(handle);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match guard.child.try_wait().ok()? {
            Some(status) => {
                guard.reaped = true;
                break status;
            }
            None if Instant::now() >= deadline => return None,
            None => std::thread::sleep(NVIDIA_SMI_POLL_INTERVAL),
        }
    };
    if !status.success() {
        return None;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let bytes = rx.recv_timeout(remaining).ok()?.ok()?;
    guard.stdout_eof = true;
    if bytes.len() > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Parses `nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_nvidia_smi_csv(raw: &str) -> Vec<GpuSnapshot> {
    let mut gpus = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Split from the right so a GPU name containing a comma stays intact.
        let mut parts = trimmed.rsplitn(5, ',');
        let Some(temp_raw) = parts.next() else {
            continue;
        };
        let Some(mem_total_raw) = parts.next() else {
            continue;
        };
        let Some(mem_used_raw) = parts.next() else {
            continue;
        };
        let Some(util_raw) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let name = sanitize_display(name_raw.trim(), MAX_NAME_CHARS);
        if name.is_empty() {
            continue;
        }
        let utilization_percent = parse_optional_f32(util_raw).map(|v| v.clamp(0.0, 100.0));
        let memory_used_bytes =
            parse_optional_u64(mem_used_raw).map(|mib| mib.saturating_mul(BYTES_PER_MIB));
        let memory_total_bytes =
            parse_optional_u64(mem_total_raw).map(|mib| mib.saturating_mul(BYTES_PER_MIB));
        let temperature_c = parse_optional_f32(temp_raw);
        gpus.push(GpuSnapshot {
            name,
            utilization_percent,
            memory_used_bytes,
            memory_total_bytes,
            temperature_c,
        });
    }
    gpus
}

#[cfg(any(target_os = "linux", test))]
fn parse_optional_f32(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('[') {
        return None;
    }
    trimmed.parse::<f32>().ok().filter(|v| v.is_finite())
}

#[cfg(any(target_os = "linux", test))]
fn parse_optional_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('[') {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

#[cfg(target_os = "linux")]
fn read_drm_sysfs_gpus(drm_root: &Path) -> Vec<GpuSnapshot> {
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return Vec::new();
    };
    let mut card_names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_drm_card_dir(&name) {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    card_names.sort();

    let mut gpus = Vec::new();
    for card_name in card_names {
        let device_dir = drm_root.join(&card_name).join("device");
        if !device_dir.is_dir() {
            continue;
        }
        let utilization_percent =
            read_sysfs_f32(&device_dir.join("gpu_busy_percent")).map(|v| v.clamp(0.0, 100.0));
        let memory_used_bytes = read_sysfs_u64(&device_dir.join("mem_info_vram_used"));
        let memory_total_bytes = read_sysfs_u64(&device_dir.join("mem_info_vram_total"));
        let temperature_c = read_drm_hwmon_temp_c(&device_dir);

        if utilization_percent.is_none() && memory_total_bytes.is_none() && temperature_c.is_none()
        {
            continue;
        }

        let name = drm_gpu_name(&card_name, &device_dir);
        gpus.push(GpuSnapshot {
            name,
            utilization_percent,
            memory_used_bytes,
            memory_total_bytes,
            temperature_c,
        });
    }
    gpus
}

#[cfg(any(target_os = "linux", test))]
fn is_drm_card_dir(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(target_os = "linux")]
fn read_sysfs_u64(path: &Path) -> Option<u64> {
    read_bounded_text(path, MAX_GPU_SYSFS_BYTES)?
        .trim()
        .parse::<u64>()
        .ok()
}

#[cfg(target_os = "linux")]
fn read_sysfs_f32(path: &Path) -> Option<f32> {
    read_bounded_text(path, MAX_GPU_SYSFS_BYTES)?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
}

#[cfg(target_os = "linux")]
fn read_drm_hwmon_temp_c(device_dir: &Path) -> Option<f32> {
    let hwmon_dir = device_dir.join("hwmon");
    let entries = std::fs::read_dir(hwmon_dir).ok()?;
    for entry in entries.flatten() {
        if let Some(milli_c) = read_sysfs_f32(&entry.path().join("temp1_input")) {
            return Some(milli_c / 1_000.0);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn drm_gpu_name(card_name: &str, device_dir: &Path) -> String {
    if let Some(product) = read_bounded_text(&device_dir.join("product_name"), MAX_GPU_SYSFS_BYTES)
    {
        let clean = sanitize_display(product.trim(), MAX_NAME_CHARS);
        if !clean.is_empty() {
            return clean;
        }
    }
    let vendor_label = read_bounded_text(&device_dir.join("vendor"), MAX_GPU_SYSFS_BYTES)
        .map(|raw| match raw.trim().to_ascii_lowercase().as_str() {
            "0x1002" => "AMD GPU",
            "0x10de" => "NVIDIA GPU",
            "0x8086" => "Intel GPU",
            _ => "GPU",
        })
        .unwrap_or("GPU");
    let driver = read_bounded_text(&device_dir.join("uevent"), MAX_GPU_SYSFS_BYTES)
        .and_then(|raw| {
            raw.lines()
                .find_map(|line| line.strip_prefix("DRIVER="))
                .map(|d| sanitize_display(d.trim(), 24))
        })
        .filter(|d| !d.is_empty());
    let raw_label = match driver {
        Some(driver) => format!("{vendor_label} ({driver})"),
        None => format!("{vendor_label} ({card_name})"),
    };
    sanitize_display(&raw_label, MAX_NAME_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_csv_with_valid_and_na_fields() {
        let raw = "\
NVIDIA GeForce RTX 4070, 42, 3072, 12288, 58\n\
NVIDIA Tesla, Inc. T4, [N/A], 512, 16384, [Not Supported]\n";
        let gpus = parse_nvidia_smi_csv(raw);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 4070");
        assert_eq!(gpus[0].utilization_percent, Some(42.0));
        assert_eq!(gpus[0].memory_used_bytes, Some(3072 * BYTES_PER_MIB));
        assert_eq!(gpus[0].memory_total_bytes, Some(12288 * BYTES_PER_MIB));
        assert_eq!(gpus[0].temperature_c, Some(58.0));

        assert_eq!(gpus[1].name, "NVIDIA Tesla, Inc. T4");
        assert_eq!(gpus[1].utilization_percent, None);
        assert_eq!(gpus[1].memory_used_bytes, Some(512 * BYTES_PER_MIB));
        assert_eq!(gpus[1].memory_total_bytes, Some(16384 * BYTES_PER_MIB));
        assert_eq!(gpus[1].temperature_c, None);
    }

    #[test]
    fn drm_card_dir_filter_excludes_connectors() {
        assert!(is_drm_card_dir("card0"));
        assert!(is_drm_card_dir("card12"));
        assert!(!is_drm_card_dir("card0-DP-1"));
        assert!(!is_drm_card_dir("renderD128"));
        assert!(!is_drm_card_dir("card"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_command_with_timeout_returns_output_and_kills_slow_child() {
        let ok = run_command_with_timeout(
            Path::new("/bin/echo"),
            &["gpu-ok"],
            Duration::from_secs(2),
            1024,
        );
        assert_eq!(ok.as_deref().map(str::trim), Some("gpu-ok"));

        let start = Instant::now();
        let timed_out = run_command_with_timeout(
            Path::new("/bin/sleep"),
            &["5"],
            Duration::from_millis(80),
            1024,
        );
        assert!(timed_out.is_none());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout did not terminate slow child promptly"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn run_command_with_timeout_bounds_grandchild_holding_stdout_open() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!(
            "tm-gpu-grandchild-{}-{unique}.pid",
            std::process::id()
        ));
        let script = format!(
            "sleep 5 & echo $! > '{}' && printf 'gpu-ok\\n'",
            pid_file.display()
        );

        let start = Instant::now();
        let timed_out = run_command_with_timeout(
            Path::new("/bin/sh"),
            &["-c", &script],
            Duration::from_millis(80),
            1024,
        );
        let elapsed = start.elapsed();
        assert!(timed_out.is_none());
        assert!(
            elapsed < Duration::from_secs(2),
            "grandchild keeping stdout open must not bypass timeout (elapsed={elapsed:?})"
        );

        // Non-vacuous proof: the shell actually spawned the grandchild and
        // ProcessGroupGuard terminated it instead of leaving it alive.
        let pid_text = std::fs::read_to_string(&pid_file)
            .expect("shell must have written grandchild pid before exiting");
        let _ = std::fs::remove_file(&pid_file);
        let grandchild_pid: i32 = pid_text
            .trim()
            .parse()
            .expect("grandchild pid must be a valid integer");
        let gone_or_zombie = |pid: i32| {
            let Some(pg_pid) = rustix::process::Pid::from_raw(pid) else {
                return true;
            };
            if rustix::process::test_kill_process(pg_pid).is_err() {
                return true;
            }
            std::fs::read_to_string(format!("/proc/{pid}/status"))
                .map(|s| s.lines().any(|line| line.starts_with("State:\tZ")))
                .unwrap_or(true)
        };
        let mut alive = true;
        for _ in 0..20 {
            if gone_or_zombie(grandchild_pid) {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !alive,
            "grandchild process {grandchild_pid} must be terminated on timeout"
        );
    }
}
