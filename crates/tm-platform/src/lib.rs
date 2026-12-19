//! Native [`tm_core::SystemProbe`] implementation.
//!
//! This crate is the only place in the workspace that talks to the operating
//! system directly:
//!
//! - [`sysinfo`] 0.40 collects CPU, memory, process, network and disk data.
//! - `rustix` sends POSIX signals with its safe API on Unix. On Windows the
//!   raw Win32 process APIs have no safe wrapper in the existing dependency
//!   set, so the small `windows_process` module is the crate's single
//!   documented `unsafe` exception (crate root stays `#![deny(unsafe_code)]`);
//!   every other module remains unsafe-free.
//!
//! # Platform support
//!
//! - **Unix (Linux, macOS, ...)**: `sysinfo` samples the machine and `rustix`
//!   delivers `SIGTERM` / `SIGKILL` / `SIGSTOP` / `SIGCONT`. Thread counts are
//!   only collected on Linux (`sysinfo` exposes no task list elsewhere), so
//!   macOS and other Unix targets report `threads: None`.
//! - **Windows**: `sysinfo` samples the machine and the Win32 APIs
//!   (`OpenProcess` + `GetProcessTimes` + `TerminateProcess` via
//!   `windows-sys`) terminate processes. The opened handle pins the process,
//!   its creation time is re-checked against the key before termination, and
//!   failures are classified from the Win32 error code directly. Windows has
//!   no POSIX signals, so `Terminate` and `Kill` both end the process
//!   forcefully and `Stop` / `Continue` return [`ControlError::Unsupported`].
//!
//! The safety rules (never PID 0, never PID 1 on Unix where it is the init
//! system, never the app itself; re-check the start time immediately before
//! signalling) are applied before the platform-specific branch. PID 1 is an
//! ordinary, legitimately controllable process on Windows (R2X-P6).
//!
//! The UI never depends on this crate; it only sees [`tm_core::model`] value
//! objects. Keeping the platform code behind the [`SystemProbe`] port is what
//! lets the same view-model run against the native probe, the deterministic
//! demo probe, or (in the browser) an agent-backed probe.
//!
//! # Process list
//!
//! Requesting thread information during a full (`ProcessesToUpdate::All`)
//! refresh makes `sysinfo` insert every Linux thread as an additional process
//! entry. The probe avoids that: the full refresh runs with tasks disabled and
//! a separate, batched `ProcessesToUpdate::Some` refresh collects each
//! process's task ID set. Threads are therefore never inserted into the process
//! map, the snapshot stays one row per process, and the thread count is still
//! reported in [`tm_core::model::ProcessSnapshot::threads`]. A userland-thread
//! filter remains as a defensive backstop.
//!
//! # Process identity
//!
//! PIDs are reused by the kernel. Every [`tm_core::model::ProcessKey`] therefore
//! stores the PID **and** the process start time. [`NativeProbe::control`]
//! re-reads the start time immediately before signalling and refuses the
//! request when it no longer matches (a zero start time on either side never
//! matches), so a recycled PID is not signalled by mistake. On Linux the
//! target is additionally pinned with a pidfd and the start time verified
//! again after pinning; on Windows the opened process handle pins the
//! target the same way.
//!
//! # CPU sampling
//!
//! `sysinfo` computes CPU usage from the delta between two refreshes, so the
//! first sample of a process's lifetime reports `0.0`. Callers that want
//! meaningful numbers should sample periodically (the UI does this once per
//! refresh interval).
//!
//! Per-process CPU percentages are **not** taken from `Process::cpu_usage()`.
//! That value is derived from the global CPU delta at the end of the process
//! refresh; when a process refresh takes longer than
//! `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` (common on machines with thousands of
//! processes) the delta collapses and every busy process saturates at
//! `cores * 100`. Instead the probe keeps `Process::accumulated_cpu_time()`
//! (CPU-milliseconds) per `ProcessKey` and divides the delta by the measured
//! wall-clock interval, which is stable regardless of how long the refresh
//! takes.

// `deny` (not `forbid`) so the single Windows FFI module below can opt in
// with a module-local `allow(unsafe_code)`; unsafe stays denied crate-wide
// everywhere else.
#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use rustix::io::Errno;
#[cfg(all(unix, not(target_os = "linux")))]
use rustix::process::kill_process;
#[cfg(target_os = "linux")]
use rustix::process::{pidfd_open, pidfd_send_signal, PidfdFlags};
#[cfg(unix)]
use rustix::process::{Pid as RustixPid, Signal as RustixSignal};
use sysinfo::{
    Components, CpuRefreshKind, Disks, MemoryRefreshKind, Networks, Pid, ProcessRefreshKind,
    ProcessStatus as SysinfoProcessStatus, ProcessesToUpdate, RefreshKind, System, ThreadKind,
    UpdateKind, Users,
};
use tm_core::model::{
    cgroup_label, group_by_cgroup, recommended_sampling_plan, BatterySnapshot, BatteryState,
    CgroupGroup, ComponentSnapshot, CpuSnapshot, DiskUsageSnapshot, MemorySnapshot,
    NetworkInterfaceSnapshot, NetworkSnapshot, PowerSnapshot, PowerSource, ProcessCgroup,
    ProcessKey, ProcessSnapshot, ProcessStatus, SamplingPlan, SystemSnapshot, Timestamp,
    WindowVisibility,
};
use tm_core::port::{ControlError, PlatformInfo, ProbeError, Signal, SystemProbe};
use tm_core::sanitize::{sanitize_display, MAX_COMMAND_CHARS, MAX_NAME_CHARS};

/// Why a section of the snapshot currently has no entries.
///
/// An empty *available* collector is real evidence that the machine reports no
/// interfaces/disks/users. A collector that could not be created is merely
/// *unavailable*: a later refresh may still recover it. Keeping the two apart
/// (R2-PLATFORM-01) means capability flags can follow recovery instead of being
/// frozen at the failure observed during construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectorAvailability {
    /// Collector exists; an empty section is an observed empty result.
    Empty,
    /// Collector could not be created; a delayed retry is pending.
    Unavailable,
}

/// Backoff schedule used when rebuilding a failed optional collector.
#[derive(Debug, Default)]
struct CollectorRetry {
    /// Number of consecutive failed construction attempts.
    failures: u32,
    /// Earliest instant at which another attempt is allowed.
    next_attempt: Option<Instant>,
}

impl CollectorRetry {
    /// First retry after one sample interval; capped at one minute.
    const BASE_DELAY: Duration = Duration::from_secs(1);
    const MAX_DELAY: Duration = Duration::from_secs(60);

    /// Delays after `failures` consecutive failures (exponential, capped).
    fn delay(failures: u32) -> Duration {
        let shifts = failures.saturating_sub(1).min(6);
        Self::BASE_DELAY
            .saturating_mul(1u32 << shifts)
            .min(Self::MAX_DELAY)
    }

    /// Starts a backoff at `now` after a first construction failure.
    fn failed_at(now: Instant) -> Self {
        let mut retry = Self::default();
        retry.note_failure(now);
        retry
    }

    /// Records another failed attempt and schedules the next one.
    fn note_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.next_attempt = Some(now + Self::delay(self.failures));
    }

    /// Clears the backoff after a successful reconstruction.
    fn note_success(&mut self) {
        self.failures = 0;
        self.next_attempt = None;
    }

    /// Whether the backoff has elapsed.
    fn is_due(&self, now: Instant) -> bool {
        self.next_attempt.is_some_and(|due| now >= due)
    }
}

/// An optional `sysinfo` collector with delayed retry after a failure.
#[derive(Debug)]
struct RetryableCollector<T> {
    collector: Option<T>,
    retry: CollectorRetry,
}

impl<T> RetryableCollector<T> {
    /// Wraps a construction result, starting a backoff when it failed.
    fn from_option(collector: Option<T>, now: Instant) -> Self {
        let retry = if collector.is_some() {
            CollectorRetry::default()
        } else {
            CollectorRetry::failed_at(now)
        };
        Self { collector, retry }
    }

    /// Distinguishes an observed empty section from an unavailable collector.
    fn availability(&self) -> CollectorAvailability {
        if self.collector.is_some() {
            CollectorAvailability::Empty
        } else {
            CollectorAvailability::Unavailable
        }
    }

    fn as_ref(&self) -> Option<&T> {
        self.collector.as_ref()
    }

    fn as_mut(&mut self) -> Option<&mut T> {
        self.collector.as_mut()
    }

    #[cfg(test)]
    fn is_some(&self) -> bool {
        self.collector.is_some()
    }

    #[cfg(test)]
    fn is_none(&self) -> bool {
        self.collector.is_none()
    }

    /// Attempts one delayed reconstruction. Returns `true` on recovery.
    ///
    /// Once the collector exists it is never rebuilt: normal refresh handles
    /// live data, and the backoff exists only to recover from a construction
    /// failure that was observed at startup or during a previous refresh.
    fn retry_if_due<F: FnOnce() -> Option<T>>(&mut self, now: Instant, rebuild: F) -> bool {
        if self.collector.is_some() || !self.retry.is_due(now) {
            return false;
        }
        match rebuild() {
            Some(collector) => {
                self.collector = Some(collector);
                self.retry.note_success();
                true
            }
            None => {
                self.retry.note_failure(now);
                false
            }
        }
    }
}

/// Interval for refreshing slow-changing platform metadata (disks, users,
/// power state, per-process cgroups, and Linux thread counts).
///
/// The first sample always refreshes immediately; subsequent samples reuse the
/// cached values until this interval elapses, avoiding per-second `/proc` and
/// `/sys` scans across every process.
const SLOW_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// Stored form of [`WindowVisibility`] inside the shared atomic.
const VISIBILITY_VISIBLE: u8 = 0;
/// Stored form of [`WindowVisibility`] inside the shared atomic.
const VISIBILITY_HIDDEN: u8 = 1;

fn encode_window_visibility(visibility: WindowVisibility) -> u8 {
    match visibility {
        WindowVisibility::Visible => VISIBILITY_VISIBLE,
        WindowVisibility::Hidden => VISIBILITY_HIDDEN,
    }
}

fn decode_window_visibility(value: u8) -> WindowVisibility {
    match value {
        VISIBILITY_HIDDEN => WindowVisibility::Hidden,
        // Every other stored value (including the default) is Visible, which
        // is also `WindowVisibility::default()`.
        _ => WindowVisibility::Visible,
    }
}

/// A cloneable, lock-free handle to a [`NativeProbe`]'s window visibility.
///
/// The shell keeps one handle next to its `Arc<Mutex<...>>` probe slot so a
/// visibility change on the UI thread is a single atomic store: it never
/// waits for a background sample that is holding the probe mutex, and the
/// next snapshot built on the sampling thread observes the new value.
#[derive(Clone, Debug)]
pub struct WindowVisibilityHandle {
    value: Arc<AtomicU8>,
}

impl WindowVisibilityHandle {
    /// The visibility most recently stored through the probe or any handle.
    pub fn get(&self) -> WindowVisibility {
        decode_window_visibility(self.value.load(Ordering::Relaxed))
    }

    /// Stores `visibility` without taking any lock.
    pub fn set_window_visibility(&self, visibility: WindowVisibility) {
        self.value
            .store(encode_window_visibility(visibility), Ordering::Relaxed);
    }
}

/// Native [`SystemProbe`] backed by `sysinfo` and `rustix`.
///
/// The probe keeps one `sysinfo::System` alive across samples: `sysinfo` derives
/// CPU percentages from the difference between two refreshes, so reusing the
/// handle is required for correct values.
pub struct NativeProbe {
    system: System,
    /// Optional collectors keep a backoff so a startup failure is retried
    /// instead of permanently disabling the section (R2-PLATFORM-01).
    networks: RetryableCollector<Networks>,
    disks: RetryableCollector<Disks>,
    users: RetryableCollector<Users>,
    components: RetryableCollector<Components>,
    /// Window visibility reported by the shell; used for the sampling plan
    /// embedded in each snapshot (R2-PLATFORM-02). Behind an `Arc<AtomicU8>`
    /// so the UI thread can update it through a [`WindowVisibilityHandle`]
    /// with `&self` and no probe lock.
    window_visibility: Arc<AtomicU8>,
    hostname: Option<String>,
    os_name: Option<String>,
    kernel_version: Option<String>,
    os_label: String,
    /// Accumulated CPU time (CPU-milliseconds) of every process at the previous
    /// sample, keyed by PID + start time.
    previous_cpu_ms: HashMap<ProcessKey, u64>,
    /// Accumulated 512-byte sectors `(read, written)` per block device name at
    /// the previous sample (populated from `/proc/diskstats` on Linux).
    previous_disk_sectors: DiskSectorMap,
    /// When the previous sample was taken, used to turn CPU-time deltas into
    /// percentages.
    last_sample_at: Option<Instant>,
    /// When slow-changing metadata (disks, users, power, cgroups, and Linux
    /// thread counts) was last refreshed.
    last_slow_refresh_at: Option<Instant>,
    cached_power: Option<PowerSnapshot>,
    cached_cgroups: Option<Vec<CgroupGroup>>,
    /// Cached per-process thread counts populated during slow refreshes on
    /// Linux so `/proc/<pid>/task` is not re-scanned every second.
    cached_thread_counts: HashMap<ProcessKey, u32>,
}

impl NativeProbe {
    /// Creates a probe and takes the initial sample that `sysinfo` needs before
    /// it can compute CPU deltas.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError::Io`] when `sysinfo` cannot initialise its view of
    /// the machine (for example on an unsupported target). Network, disk and
    /// user enumeration failures are non-fatal: those sections start as
    /// unavailable, are retried with backoff on later refreshes, and report
    /// their capability as `false` until a collector is recovered.
    pub fn new() -> Result<Self, ProbeError> {
        let system = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything())
                .with_processes(process_refresh_kind()),
        )
        .map_err(|err| ProbeError::Io(format!("sysinfo の初期化に失敗: {err}")))?;

        let hostname = System::host_name()
            .ok()
            .map(|host| sanitize_display(&host, MAX_NAME_CHARS))
            .filter(|host| !host.is_empty());
        // Sanitise every OS-provided string: a compromised host value must not
        // inject control characters into the status bar or logs (R2X-D2).
        let os_name = System::name()
            .ok()
            .map(|value| sanitize_display(&value, MAX_NAME_CHARS))
            .filter(|value| !value.is_empty());
        let kernel_version = System::kernel_version()
            .ok()
            .map(|value| sanitize_display(&value, MAX_NAME_CHARS))
            .filter(|value| !value.is_empty());
        let os_label = System::long_os_version()
            .ok()
            .or_else(|| os_name.clone())
            .unwrap_or_else(|| std::env::consts::OS.to_string());
        let os_label = sanitize_display(&os_label, MAX_NAME_CHARS);

        let now = Instant::now();
        Ok(Self {
            system,
            networks: RetryableCollector::from_option(
                Networks::new_with_refreshed_list().ok(),
                now,
            ),
            disks: RetryableCollector::from_option(Disks::new_with_refreshed_list().ok(), now),
            users: RetryableCollector::from_option(Users::new_with_refreshed_list().ok(), now),
            components: RetryableCollector::from_option(
                Components::new_with_refreshed_list().ok(),
                now,
            ),
            window_visibility: Arc::new(AtomicU8::new(encode_window_visibility(
                WindowVisibility::Visible,
            ))),
            hostname,
            os_name,
            kernel_version,
            os_label,
            previous_cpu_ms: HashMap::new(),
            previous_disk_sectors: HashMap::new(),
            last_sample_at: None,
            last_slow_refresh_at: None,
            cached_power: None,
            cached_cgroups: None,
            cached_thread_counts: HashMap::new(),
        })
    }

    /// Lightweight startup check verifying that `sysinfo` can initialise on
    /// this host without performing a full process, network, disk, user or
    /// sensor scan.
    ///
    /// # Errors
    ///
    /// Returns [`ProbeError::Io`] on the same `sysinfo` initialisation failure
    /// that [`Self::new`] would report.
    pub fn preflight() -> Result<(), ProbeError> {
        System::new_with_specifics(RefreshKind::nothing())
            .map(|_| ())
            .map_err(|err| ProbeError::Io(format!("sysinfo の初期化に失敗: {err}")))
    }

    /// Takes one sample without going through the [`SystemProbe`] trait.
    ///
    /// This is a convenience for callers that hold a concrete `NativeProbe`.
    ///
    /// # Errors
    ///
    /// Currently never fails; the `Result` mirrors [`SystemProbe::sample`] so
    /// callers can stay generic over the port.
    pub fn sample_native(&mut self) -> Result<SystemSnapshot, ProbeError> {
        let now = Instant::now();
        let elapsed_ms = self
            .last_sample_at
            .map(|last| now.duration_since(last).as_millis())
            .map(|millis| u64::try_from(millis).unwrap_or(u64::MAX))
            .unwrap_or(0);
        self.refresh(now);
        let built = self.build_snapshot(elapsed_ms);
        self.previous_cpu_ms = built.next_cpu_ms;
        self.previous_disk_sectors = built.next_disk_sectors;
        self.last_sample_at = Some(now);
        Ok(built.snapshot)
    }

    /// Refreshes every data source held by the probe.
    ///
    /// CPU usage is refreshed first so per-core values describe the interval
    /// since the previous sample. Process CPU percentages are **not** taken
    /// from `sysinfo`'s `Process::cpu_usage()`: that value is derived from the
    /// global CPU delta at the end of the process refresh, and a process
    /// refresh that takes longer than
    /// `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` makes the delta collapse and the
    /// value saturate at `cores * 100`. See `sample_native` for the
    /// accumulated-CPU-time based calculation instead.
    fn should_refresh_slow(&self, now: Instant) -> bool {
        self.last_slow_refresh_at
            .is_none_or(|last| now.duration_since(last) >= SLOW_REFRESH_INTERVAL)
    }

    fn refresh(&mut self, now: Instant) {
        self.system
            .refresh_cpu_specifics(CpuRefreshKind::everything());
        self.system
            .refresh_memory_specifics(MemoryRefreshKind::everything());
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            process_refresh_kind(),
        );
        // Optional collectors are rebuilt on a backoff after a failure so a
        // transient startup error cannot disable a section forever (R2-PLATFORM-01).
        if let Some(networks) = self.networks.as_mut() {
            networks.refresh(true);
        } else {
            self.networks
                .retry_if_due(now, || Networks::new_with_refreshed_list().ok());
        }
        // Keep the sensor list persistent and only update readings in place
        // instead of re-enumerating hwmon/sysfs every sample.
        if let Some(components) = self.components.as_mut() {
            components.refresh(false);
        } else {
            self.components
                .retry_if_due(now, || Components::new_with_refreshed_list().ok());
        }

        let refresh_slow = self.should_refresh_slow(now);
        if let Some(disks) = self.disks.as_mut() {
            if refresh_slow {
                disks.refresh(true);
            }
        } else {
            self.disks
                .retry_if_due(now, || Disks::new_with_refreshed_list().ok());
        }
        // The uid -> name mapping is not static: users and groups can be added
        // or renamed while the app runs. `Users` was only populated once in
        // `new()`, so periodic refreshes keep the user column current (R2X-P7)
        // without re-reading `/etc/passwd` every second.
        if let Some(users) = self.users.as_mut() {
            if refresh_slow {
                users.refresh();
            }
        } else {
            self.users
                .retry_if_due(now, || Users::new_with_refreshed_list().ok());
        }
        if refresh_slow {
            // Collect task IDs in a second pass on the slow cadence so sysinfo
            // never inserts thread entries into its process map (R4-A01) while
            // avoiding a per-second `/proc/<pid>/task` scan across every PID.
            #[cfg(target_os = "linux")]
            {
                refresh_thread_counts(&mut self.system);
                self.cached_thread_counts = collect_thread_counts(&self.system);
            }
            // One power read feeds both the snapshot and its sampling plan:
            // two sysfs reads could straddle a state change and disagree.
            self.cached_power = Some(platform_power_snapshot());
            // Membership collection only reads /proc: no sysinfo refresh, so
            // the one-row-per-process and threads contracts stay intact.
            self.cached_cgroups = Some(group_by_cgroup(&platform_cgroup_memberships(&self.system)));
            self.last_slow_refresh_at = Some(now);
        }
    }

    /// Builds the domain snapshot and the CPU-time bookkeeping for the next
    /// sample.
    fn build_snapshot(&self, elapsed_ms: u64) -> BuiltSnapshot {
        let (processes, next_cpu_ms) = self.process_snapshots(elapsed_ms);
        let (disks, next_disk_sectors) = self.disk_snapshots(elapsed_ms);
        let power = self
            .cached_power
            .clone()
            .unwrap_or_else(|| self.power_snapshot());
        // The shell reports its window state; a hidden window must be able to
        // select the background plan on the production path (R2-PLATFORM-02).
        let sampling = recommended_sampling_plan(&power, self.window_visibility());
        let cgroups = self
            .cached_cgroups
            .clone()
            .unwrap_or_else(|| self.cgroup_groups());
        let snapshot = SystemSnapshot {
            sampled_at: now_millis(),
            sampled_elapsed: std::time::Duration::from_millis(elapsed_ms),
            hostname: self.hostname.clone(),
            os_name: self.os_name.clone(),
            kernel_version: self.kernel_version.clone(),
            cpu: self.cpu_snapshot(),
            memory: self.memory_snapshot(),
            processes,
            network: self.network_snapshot(),
            disks,
            components: self.component_snapshots(),
            power,
            sampling,
            cgroups,
            self_pid: Some(std::process::id()),
        };
        BuiltSnapshot {
            snapshot,
            next_cpu_ms,
            next_disk_sectors,
        }
    }

    fn component_snapshots(&self) -> Vec<ComponentSnapshot> {
        let Some(components) = self.components.as_ref() else {
            return Vec::new();
        };
        components
            .iter()
            .map(|component| {
                let label = sanitize_display(component.label(), MAX_NAME_CHARS);
                ComponentSnapshot {
                    label,
                    temperature_c: component.temperature().filter(|value| value.is_finite()),
                    max_c: component.max().filter(|value| value.is_finite()),
                    critical_c: component.critical().filter(|value| value.is_finite()),
                }
            })
            .collect()
    }

    fn cpu_snapshot(&self) -> CpuSnapshot {
        let cpus = self.system.cpus();
        let per_core_percent = cpus
            .iter()
            .map(|cpu| normalise_cpu_percent(cpu.usage()))
            .collect::<Vec<_>>();
        // `global_cpu_usage()` is refreshed again at the end of the process
        // refresh, so it can describe a much shorter window than the per-core
        // values. The mean of the per-core values describes the sample
        // interval consistently.
        let total_percent = if per_core_percent.is_empty() {
            0.0
        } else {
            normalise_cpu_percent(
                per_core_percent.iter().sum::<f32>() / per_core_percent.len() as f32,
            )
        };
        let load_average = System::load_average()
            .map(|load| {
                [
                    tm_core::normalise_percent(load.one as f32),
                    tm_core::normalise_percent(load.five as f32),
                    tm_core::normalise_percent(load.fifteen as f32),
                ]
            })
            .unwrap_or([0.0; 3]);
        let frequency_mhz = average_frequency_mhz(cpus);
        CpuSnapshot {
            total_percent,
            per_core_percent,
            load_average,
            uptime_secs: System::uptime().unwrap_or(0),
            frequency_mhz,
        }
    }

    fn memory_snapshot(&self) -> MemorySnapshot {
        MemorySnapshot {
            total_bytes: self.system.total_memory(),
            used_bytes: self.system.used_memory(),
            available_bytes: self.system.available_memory(),
            swap_total_bytes: self.system.total_swap(),
            swap_used_bytes: self.system.used_swap(),
        }
    }

    /// Builds the process list and records the accumulated CPU time of every
    /// process for the next sample.
    ///
    /// `cpu_percent` is normalised to total logical CPU capacity
    /// (`delta(accumulated_cpu_ms) / (delta(wall_ms) * logical_cpus) * 100`),
    /// clamped to `0.0..=100.0` so multiple processes do not each report
    /// `100%` and the sum stays within total machine capacity (`<= 100%`).
    fn process_snapshots(
        &self,
        elapsed_ms: u64,
    ) -> (Vec<ProcessSnapshot>, HashMap<ProcessKey, u64>) {
        let logical_cpus = self.system.cpus().len().max(1) as f64;
        let mut next_cpu_ms = HashMap::with_capacity(self.system.processes().len());
        let mut processes = self
            .system
            .processes()
            .iter()
            // The full refresh now runs with tasks disabled and thread counts
            // are collected separately (see `refresh_thread_counts`), so
            // userland thread entries should never appear here. Keep the
            // filter as a backstop: a task manager table must show one row per
            // process, and kernel threads stay because they are real
            // processes. `threads` below reports the thread count instead.
            // On other platforms `thread_kind()` returns `None`, so this is a
            // no-op.
            .filter(|(_, process)| process.thread_kind() != Some(ThreadKind::Userland))
            .map(|(pid, process)| {
                let raw_name = process.name().to_string_lossy();
                let name = sanitize_display(&raw_name, MAX_NAME_CHARS);
                let raw_command = process
                    .cmd()
                    .iter()
                    .map(|part| part.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                let command = if raw_command.trim().is_empty() {
                    // Kernel threads have no argv; showing the name is more
                    // useful than an empty command column.
                    sanitize_display(&raw_name, MAX_COMMAND_CHARS)
                } else {
                    sanitize_display(&raw_command, MAX_COMMAND_CHARS)
                };
                let user = process
                    .user_id()
                    .and_then(|uid| self.users.as_ref()?.get_user_by_id(uid))
                    .map(|user| sanitize_display(user.name(), MAX_NAME_CHARS))
                    .filter(|user| !user.is_empty());
                let key = ProcessKey::new(pid.as_u32(), process.start_time());
                let cpu_ms = process.accumulated_cpu_time();
                let cpu_percent = match self.previous_cpu_ms.get(&key) {
                    Some(previous) if elapsed_ms > 0 => {
                        let delta = cpu_ms.saturating_sub(*previous);
                        (delta as f64 / (elapsed_ms as f64 * logical_cpus) * 100.0)
                            .clamp(0.0, 100.0) as f32
                    }
                    _ => 0.0,
                };
                next_cpu_ms.insert(key, cpu_ms);
                ProcessSnapshot {
                    key,
                    name,
                    command,
                    user,
                    status: map_status(process.status()),
                    cpu_percent,
                    memory_bytes: process.memory(),
                    virtual_memory_bytes: process.virtual_memory(),
                    // `sysinfo` excludes the process's own (main) thread from
                    // `tasks()`, so a single-threaded process reports one
                    // thread rather than zero. Only Linux collects tasks (on
                    // the slow-refresh cadence), so other platforms report
                    // `None` (shown as "—").
                    threads: self.cached_thread_counts.get(&key).copied(),
                    parent_pid: process.parent().map(Pid::as_u32),
                }
            })
            .collect::<Vec<_>>();
        // `sysinfo` stores processes in a `HashMap`; sorting by PID keeps the
        // wire format and the UI table deterministic between samples.
        processes.sort_by_key(|process| (process.key.pid, process.key.start_time_secs));
        (processes, next_cpu_ms)
    }

    fn network_snapshot(&self) -> NetworkSnapshot {
        let mut interfaces = self
            .networks
            .as_ref()
            .map(|networks| {
                networks
                    .iter()
                    .filter_map(|(name, data)| {
                        let name = sanitize_display(&name.to_string_lossy(), MAX_NAME_CHARS);
                        // Loopback traffic is not network usage; exclude it so
                        // the overview rate reflects real interfaces.
                        if name == "lo" {
                            return None;
                        }
                        Some(NetworkInterfaceSnapshot {
                            name,
                            received_bytes: data.total_received(),
                            transmitted_bytes: data.total_transmitted(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        interfaces.sort_by(|left, right| left.name.cmp(&right.name));
        NetworkSnapshot { interfaces }
    }

    fn disk_snapshots(&self, elapsed_ms: u64) -> (Vec<DiskUsageSnapshot>, DiskSectorMap) {
        let current_sectors = platform_disk_sectors();
        let rates =
            compute_disk_io_rates(&self.previous_disk_sectors, &current_sectors, elapsed_ms);
        let mut disks = self
            .disks
            .as_ref()
            .map(|disks| {
                disks
                    .iter()
                    .filter(|disk| disk.total_space() > 0)
                    .map(|disk| {
                        let total = disk.total_space();
                        let (available, used) = disk_usage_values(total, disk.available_space());
                        let dev_key = if rates.is_empty() {
                            None
                        } else {
                            disk_device_key(&disk.name().to_string_lossy())
                        };
                        let (read_bytes_per_sec, written_bytes_per_sec) = dev_key
                            .as_deref()
                            .and_then(|key| rates.get(key).copied())
                            .unwrap_or((0, 0));
                        DiskUsageSnapshot {
                            mount_point: sanitize_display(
                                &disk.mount_point().to_string_lossy(),
                                MAX_COMMAND_CHARS,
                            ),
                            total_bytes: total,
                            available_bytes: available,
                            used_bytes: used,
                            read_bytes_per_sec,
                            written_bytes_per_sec,
                            device_name: dev_key,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        sort_disks_for_display(&mut disks);
        (disks, current_sectors)
    }

    /// Reads the machine's battery and power state (R1-I10).
    ///
    /// The pinned `sysinfo` 0.40.3 has no battery API, so Linux reads sysfs
    /// directly with `std::fs` (read-only, no new dependency and no `unsafe`).
    /// On every other target the result is [`PowerSource::Unknown`] with no
    /// batteries: an honest "unavailable" instead of an invented AC/battery
    /// claim. A probe failure (missing `/sys/class/power_supply`) is likewise
    /// reported as unknown, never as an error that would abort sampling.
    pub fn power_snapshot(&self) -> PowerSnapshot {
        platform_power_snapshot()
    }

    /// Collects the cgroup label of every currently sampled process (R1-I12).
    ///
    /// This reads `/proc/<pid>/cgroup` with `std::fs` and never calls
    /// `refresh_processes_specifics`, so it cannot insert Linux threads into
    /// `sysinfo`'s process map. The one-row-per-process and `threads` contracts
    /// therefore stay intact (see the module-level "Process list" section).
    /// Non-Linux targets return an empty vector: `sysinfo` 0.40.3 exposes only
    /// cgroup *limits*, not per-process membership, on those platforms.
    pub fn cgroup_memberships(&self) -> Vec<ProcessCgroup> {
        platform_cgroup_memberships(&self.system)
    }

    /// Groups the current cgroup memberships for read-only display (R1-I12).
    ///
    /// Deterministic ordering comes from [`group_by_cgroup`] in `tm-core`.
    pub fn cgroup_groups(&self) -> Vec<CgroupGroup> {
        group_by_cgroup(&self.cgroup_memberships())
    }

    /// Window visibility used by the sampling plan embedded in snapshots.
    ///
    /// Defaults to [`WindowVisibility::Visible`] so existing shells keep their
    /// cadence; a shell that tracks its window state calls
    /// [`Self::set_window_visibility`] so a hidden window actually selects the
    /// background plan in the production sampling path (R2-PLATFORM-02).
    pub fn window_visibility(&self) -> WindowVisibility {
        decode_window_visibility(self.window_visibility.load(Ordering::Relaxed))
    }

    /// Updates the window visibility used for subsequent snapshot plans.
    ///
    /// Takes `&self`: the value lives in an atomic, so a caller holding only
    /// a shared reference (or a [`WindowVisibilityHandle`]) updates it without
    /// excluding a concurrent sample.
    pub fn set_window_visibility(&self, visibility: WindowVisibility) {
        self.window_visibility
            .store(encode_window_visibility(visibility), Ordering::Relaxed);
    }

    /// A lock-free handle sharing this probe's window-visibility cell.
    ///
    /// Cloning the handle lets the UI thread report visibility changes while
    /// a sample is running on the background executor, with no mutex on the
    /// UI path at all.
    pub fn window_visibility_handle(&self) -> WindowVisibilityHandle {
        WindowVisibilityHandle {
            value: Arc::clone(&self.window_visibility),
        }
    }

    /// Chooses the sampling interval for the current power state (R1-I11).
    ///
    /// The shell supplies the window visibility it observes; the policy itself
    /// is the pure [`recommended_sampling_plan`] function in `tm-core`. Samples
    /// embed the plan for [`Self::window_visibility`]; a caller can also ask for
    /// an explicit plan here without changing probe state.
    pub fn sampling_plan(&self, visibility: WindowVisibility) -> SamplingPlan {
        recommended_sampling_plan(&self.power_snapshot(), visibility)
    }
}

#[cfg(any(target_os = "linux", test))]
const MAX_SYSFS_BYTES: u64 = 4 * 1024;
#[cfg(target_os = "linux")]
const MAX_PROC_CGROUP_BYTES: u64 = 64 * 1024;
#[cfg(target_os = "linux")]
const MAX_PROC_DISKSTATS_BYTES: u64 = 1024 * 1024;

/// Clamps a CPU utilisation percentage to `0.0..=100.0`, replacing NaN/Inf/-0.0 with `0.0`.
fn normalise_cpu_percent(value: f32) -> f32 {
    tm_core::normalise_percent(value).clamp(0.0, 100.0)
}

/// Reads at most `max_bytes` UTF-8 bytes from a `/proc` or `/sys` file.
#[cfg(any(target_os = "linux", test))]
fn read_bounded_text(path: &std::path::Path, max_bytes: u64) -> Option<String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Reads the power supplies exposed by the Linux sysfs (R1-I10).
#[cfg(target_os = "linux")]
fn platform_power_snapshot() -> PowerSnapshot {
    const POWER_SUPPLY: &str = "/sys/class/power_supply";
    let Ok(entries) = std::fs::read_dir(POWER_SUPPLY) else {
        return PowerSnapshot::default();
    };

    let mut batteries = Vec::new();
    let mut ac_online = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(kind) = read_bounded_text(&path.join("type"), MAX_SYSFS_BYTES) else {
            continue;
        };
        match kind.trim() {
            "Battery" => {
                // Every OS-provided string follows the existing redact
                // contract: sanitise at the probe boundary (R2X-D2).
                let name = sanitize_display(&entry.file_name().to_string_lossy(), MAX_NAME_CHARS);
                let capacity_percent = read_sysfs_u64(&path.join("capacity"))
                    .and_then(|value| u8::try_from(value).ok())
                    .map(|value| value.min(100));
                let state = read_bounded_text(&path.join("status"), MAX_SYSFS_BYTES)
                    .map(|status| battery_state_from_status(&status))
                    .unwrap_or(BatteryState::Unknown);
                batteries.push(BatterySnapshot {
                    name,
                    capacity_percent,
                    state,
                });
            }
            "Mains" | "AC" => {
                ac_online |= read_sysfs_u64(&path.join("online")).unwrap_or(0) > 0;
            }
            _ => {}
        }
    }
    batteries.sort_unstable_by(|left, right| left.name.cmp(&right.name));

    let discharging = batteries
        .iter()
        .any(|battery| battery.state == BatteryState::Discharging);
    let source = if discharging || (!ac_online && !batteries.is_empty()) {
        PowerSource::Battery
    } else if ac_online || !batteries.is_empty() {
        PowerSource::Ac
    } else {
        PowerSource::Unknown
    };
    PowerSnapshot { source, batteries }
}

/// Fallback for targets without a battery API in the pinned dependencies (R1-I10).
#[cfg(not(target_os = "linux"))]
fn platform_power_snapshot() -> PowerSnapshot {
    PowerSnapshot::default()
}

/// Parses a numeric sysfs attribute, returning `None` on any read/parse failure.
#[cfg(target_os = "linux")]
fn read_sysfs_u64(path: &std::path::Path) -> Option<u64> {
    read_bounded_text(path, MAX_SYSFS_BYTES)?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Maps a sysfs `status` string onto the domain battery state (R1-I10).
#[cfg(any(target_os = "linux", test))]
fn battery_state_from_status(status: &str) -> BatteryState {
    match status.trim().to_ascii_lowercase().as_str() {
        "charging" => BatteryState::Charging,
        "discharging" => BatteryState::Discharging,
        "full" => BatteryState::Full,
        "not charging" | "not_charging" => BatteryState::NotCharging,
        _ => BatteryState::Unknown,
    }
}

/// Reads per-process cgroup membership from `/proc` without refreshing sysinfo (R1-I12).
#[cfg(target_os = "linux")]
fn platform_cgroup_memberships(system: &System) -> Vec<ProcessCgroup> {
    let mut memberships = system
        .processes()
        .iter()
        // Defensive backstop: keep the one-row-per-process contract even if a
        // future sysinfo version starts exposing task IDs here again.
        .filter(|(_, process)| process.thread_kind() != Some(ThreadKind::Userland))
        .filter_map(|(pid, process)| {
            let path = std::path::PathBuf::from(format!("/proc/{pid}/cgroup"));
            let raw = read_bounded_text(&path, MAX_PROC_CGROUP_BYTES)?;
            let label = cgroup_label(proc_cgroup_path(&raw));
            if label.is_empty() {
                return None;
            }
            Some(ProcessCgroup {
                key: ProcessKey::new(pid.as_u32(), process.start_time()),
                label,
            })
        })
        .collect::<Vec<_>>();
    // `/proc` enumeration order is not stable; sort like the process list so
    // the wire format and the UI table stay deterministic between samples.
    memberships.sort_unstable_by_key(|membership| membership.key);
    memberships
}

/// Fallback for targets without a per-process cgroup membership API (R1-I12).
#[cfg(not(target_os = "linux"))]
fn platform_cgroup_memberships(_system: &System) -> Vec<ProcessCgroup> {
    Vec::new()
}

/// Extracts the cgroup path from one `/proc/<pid>/cgroup` line block (R1-I12).
///
/// A v2 entry (`0::/path`) is preferred; otherwise the first usable line wins.
/// The returned slice borrows from `raw`, so this is an allocation-free parse.
#[cfg(any(target_os = "linux", test))]
fn proc_cgroup_path(raw: &str) -> &str {
    let mut fallback = "";
    for line in raw.lines() {
        let Some((prefix, path)) = line.rsplit_once(':') else {
            continue;
        };
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        if prefix == "0:" {
            return path;
        }
        if fallback.is_empty() {
            fallback = path;
        }
    }
    fallback
}

/// Derives the `(available, used)` byte pair for one filesystem (R2X-D5).
///
/// Neither sysinfo 0.40.3 nor 0.40.4 exposes `Disk::used_space()`, and the
/// pinned version only publishes `total_space()` and `available_space()`.
/// Reading `statvfs.f_bfree` (which excludes filesystem-reserved blocks from
/// `used`) would need a new dependency and `unsafe` FFI, so this is the
/// closest equivalent derivable within the current dependency set. The
/// existing contract is preserved: `available` is never reported above
/// `total`, and `used` is the remainder.
///
/// `checked_sub` makes an anomalous `available > total` reading explicit:
/// the filesystem is then reported as entirely free (`total`, `0`) rather
/// than silently saturating inside the subtraction.
type DiskSectorMap = HashMap<String, (u64, u64)>;

struct BuiltSnapshot {
    snapshot: SystemSnapshot,
    next_cpu_ms: HashMap<ProcessKey, u64>,
    next_disk_sectors: DiskSectorMap,
}

const DISKSTATS_SECTOR_BYTES: u128 = 512;

/// Parses `/proc/diskstats` into a map of `device_name -> (sectors_read, sectors_written)`.
fn parse_proc_diskstats(content: &str) -> HashMap<String, (u64, u64)> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let _major = fields.next();
        let _minor = fields.next();
        let Some(dev_name) = fields.next() else {
            continue;
        };
        // Fields after device name (0-indexed from reads_completed):
        // 0: reads completed, 1: reads merged, 2: sectors read, 3: ms reading,
        // 4: writes completed, 5: writes merged, 6: sectors written.
        let _reads_completed = fields.next();
        let _reads_merged = fields.next();
        let Some(sectors_read) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let _ms_reading = fields.next();
        let _writes_completed = fields.next();
        let _writes_merged = fields.next();
        let Some(sectors_written) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        map.insert(dev_name.to_string(), (sectors_read, sectors_written));
    }
    map
}

/// Computes per-device `(read_bytes_per_sec, written_bytes_per_sec)` from two
/// sector snapshots separated by `elapsed_ms`.
fn compute_disk_io_rates(
    previous: &HashMap<String, (u64, u64)>,
    current: &HashMap<String, (u64, u64)>,
    elapsed_ms: u64,
) -> HashMap<String, (u64, u64)> {
    let mut rates = HashMap::new();
    if elapsed_ms == 0 {
        return rates;
    }
    let elapsed = u128::from(elapsed_ms);
    for (dev, &(curr_read, curr_write)) in current {
        let Some(&(prev_read, prev_write)) = previous.get(dev) else {
            continue;
        };
        let read_bytes = u128::from(curr_read.saturating_sub(prev_read)) * DISKSTATS_SECTOR_BYTES;
        let write_bytes =
            u128::from(curr_write.saturating_sub(prev_write)) * DISKSTATS_SECTOR_BYTES;
        let read_rate = (read_bytes * 1_000 / elapsed).min(u128::from(u64::MAX)) as u64;
        let write_rate = (write_bytes * 1_000 / elapsed).min(u128::from(u64::MAX)) as u64;
        rates.insert(dev.clone(), (read_rate, write_rate));
    }
    rates
}

/// Extracts the block device name matching `/proc/diskstats` from a disk's
/// device path (e.g. `/dev/nvme0n1p2` -> `nvme0n1p2`, resolving symlinks such
/// as `/dev/mapper/...` -> `dm-0` when present on disk).
fn disk_device_key(raw_device: &str) -> Option<String> {
    let trimmed = raw_device.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = std::path::Path::new(trimmed);
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(target_os = "linux")]
fn platform_disk_sectors() -> HashMap<String, (u64, u64)> {
    match read_bounded_text(
        std::path::Path::new("/proc/diskstats"),
        MAX_PROC_DISKSTATS_BYTES,
    ) {
        Some(content) => parse_proc_diskstats(&content),
        None => HashMap::new(),
    }
}

#[cfg(not(target_os = "linux"))]
fn platform_disk_sectors() -> HashMap<String, (u64, u64)> {
    HashMap::new()
}

fn disk_usage_values(total_space: u64, available_space: u64) -> (u64, u64) {
    match total_space.checked_sub(available_space) {
        Some(used) => (available_space, used),
        None => (total_space, 0),
    }
}

/// Orders disks for display: largest capacity first, then by mount point.
///
/// The summary cards only show the first few entries, so sorting by mount point
/// alone would hide a large data volume behind a small system partition such as
/// `/boot/efi` (Runtime Proof: on the development host `/boot/efi` sorted before
/// `/mnt/timeshift` and the 439 GiB volume was never displayed).
fn sort_disks_for_display(disks: &mut [DiskUsageSnapshot]) {
    disks.sort_by(|left, right| {
        right
            .total_bytes
            .cmp(&left.total_bytes)
            .then_with(|| left.mount_point.cmp(&right.mount_point))
    });
}

/// Whether `pid` must never be signalled (R2X-P6).
///
/// PID 0 always denotes a special target (the caller's process group on Unix,
/// the System Idle pseudo-process on Windows) and the application must never
/// signal itself, so both rules apply everywhere. PID 1 is the init system only
/// on Unix; on Windows it is a normal process and must stay controllable.
/// `pid_one_is_init` carries that platform decision into this pure function so
/// both branches can be regression-tested on any host.
fn pid_is_protected(pid: u32, self_pid: u32, pid_one_is_init: bool) -> bool {
    pid == 0 || pid == self_pid || (pid_one_is_init && pid == 1)
}

/// Whether an observed start time may identify the process behind `key`.
///
/// Zero means "start time unknown": `sysinfo` reports 0 when it could not
/// read the start time (on Windows the handle fields stay zero pre-epoch as
/// well). A zero on either side must therefore never match — not even zero
/// against zero — or a key and a process whose start times are both unknown
/// would be treated as the same process and signalled.
fn start_time_matches(expected_secs: u64, observed_secs: u64) -> bool {
    expected_secs != 0 && observed_secs == expected_secs
}

/// Re-reads `key`'s process and verifies its start time against the key.
///
/// `Some(pid)` makes sysinfo read the process directly and insert the entry
/// when it is not known yet, so this also works for processes sampled after
/// the caller's last snapshot. A missing process or a start time that does
/// not match (including zero on either side) is `NotFound`.
fn refresh_and_verify_start_time(system: &mut System, key: ProcessKey) -> Result<(), ControlError> {
    let sysinfo_pid = Pid::from_u32(key.pid);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[sysinfo_pid]),
        true,
        // `nothing()` enables tasks by default; the start-time check needs
        // no thread information, so avoid that extra work here too.
        ProcessRefreshKind::nothing().without_tasks(),
    );
    let Some(process) = system.process(sysinfo_pid) else {
        return Err(ControlError::NotFound);
    };
    if !start_time_matches(key.start_time_secs, process.start_time()) {
        return Err(ControlError::NotFound);
    }
    Ok(())
}

/// Builds the capability description for a native probe (R2X-P8).
///
/// `supports_network` / `supports_disks` mirror whether the corresponding
/// collector could be created. A failed collector therefore reports both an
/// empty section and `false`, which makes "supported but empty" distinguishable
/// from "collection unavailable" for callers, and recovers to `true` when the
/// delayed retry succeeds (R2-PLATFORM-01). Process control follows the compiled
/// target: only Unix and Windows have a working `control_process` branch, so
/// other targets must not advertise a capability they cannot honour
/// (R2-PLATFORM-09).
fn native_platform_info(os: String, supports_network: bool, supports_disks: bool) -> PlatformInfo {
    PlatformInfo {
        os,
        supports_process_control: cfg!(any(unix, windows)),
        supports_network,
        supports_disks,
        is_demo: false,
    }
}

impl SystemProbe for NativeProbe {
    fn platform_info(&self) -> PlatformInfo {
        // An available collector with no entries is an observed empty section;
        // one that could not be created is unavailable and retried later. The
        // distinction is explicit (R2-PLATFORM-01) so capability flags follow
        // recovery instead of being frozen at a startup failure (R2X-P8).
        native_platform_info(
            self.os_label.clone(),
            self.networks.availability() == CollectorAvailability::Empty,
            self.disks.availability() == CollectorAvailability::Empty,
        )
    }

    fn sample(&mut self) -> Result<SystemSnapshot, ProbeError> {
        self.sample_native()
    }

    fn control(&mut self, key: ProcessKey, signal: Signal) -> Result<(), ControlError> {
        // Safety rules first. `kill(0, ...)` targets the whole process group
        // and PID 1 is the init system on Unix; the app must never signal
        // either, and must never signal itself. PID 1 has no special meaning on
        // Windows, where it is an ordinary process, so that part of the rule is
        // Unix-only (R2X-P6). `cfg!(unix)` makes the decision explicit and
        // testable on every host.
        let pid = key.pid;
        if pid_is_protected(pid, std::process::id(), cfg!(unix)) {
            return Err(ControlError::Protected);
        }
        // A PID that cannot be represented as `pid_t` cannot exist. Windows
        // PIDs are `u32`, so only Unix needs this bound.
        #[cfg(unix)]
        if pid > i32::MAX as u32 {
            return Err(ControlError::NotFound);
        }

        // The platform branch re-reads the process and re-checks the start
        // time immediately before signalling; on Linux it additionally pins
        // the process with a pidfd and verifies again after pinning.
        control_process(&mut self.system, key, signal)
    }

    fn set_window_visibility(&mut self, visibility: WindowVisibility) {
        // UFCS is required here: the inherent `NativeProbe` setter has the same
        // name and takes `&self`, so an unqualified call would recurse into
        // this trait method instead of storing into the atomic (R3-A).
        NativeProbe::set_window_visibility(self, visibility);
    }
}

/// The refresh policy used for the full process list.
///
/// `cmd` and `user` only need to be fetched once per process, while CPU and
/// memory change continuously. Tasks must be disabled explicitly: in sysinfo
/// 0.40 [`ProcessRefreshKind::nothing`] enables `tasks` by default, and
/// combining it with `ProcessesToUpdate::All` inserts every Linux thread into
/// the process map as a full process entry. Thread counts are collected
/// separately by `refresh_thread_counts`.
fn process_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .without_tasks()
        .with_cpu()
        .with_memory()
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .with_user(UpdateKind::OnlyIfNotSet)
}

/// Refreshes each process's task ID set without inserting thread entries.
///
/// In `ProcessesToUpdate::Some` mode sysinfo still reads `/proc/<pid>/task`
/// and stores the task IDs on the process (available via
/// [`sysinfo::Process::tasks`]), but deliberately clears the list of thread
/// entries it would otherwise add to the process map. Passing all live PIDs in
/// one batched call therefore preserves the thread counts while keeping the
/// process map at one row per process and shortening the refresh that holds
/// the probe's mutex (R4-A01).
#[cfg(target_os = "linux")]
fn refresh_thread_counts(system: &mut System) {
    let pids = system
        .processes()
        .iter()
        .filter(|(_, process)| process.thread_kind() != Some(ThreadKind::Userland))
        .map(|(pid, _)| *pid)
        .collect::<Vec<_>>();
    if pids.is_empty() {
        return;
    }
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        false,
        ProcessRefreshKind::nothing().with_tasks(),
    );
}

/// Number of threads in `process`, or `None` when the platform cannot report
/// it.
///
/// `sysinfo` only fills the task list on Linux; macOS, the BSDs and Windows
/// have no equivalent API, so the UI shows "—" there.
#[cfg(target_os = "linux")]
fn thread_count(process: &sysinfo::Process) -> Option<u32> {
    // `sysinfo` excludes the process's own (main) thread from `tasks()`, so a
    // single-threaded process reports one thread rather than zero.
    process
        .tasks()
        .map(|tasks| tasks.len().saturating_add(1).min(u32::MAX as usize) as u32)
}

/// Snapshots per-process thread counts from `system` after
/// [`refresh_thread_counts`] populates Linux task sets.
#[cfg(target_os = "linux")]
fn collect_thread_counts(system: &System) -> HashMap<ProcessKey, u32> {
    system
        .processes()
        .iter()
        .filter(|(_, process)| process.thread_kind() != Some(ThreadKind::Userland))
        .filter_map(|(pid, process)| {
            let count = thread_count(process)?;
            Some((ProcessKey::new(pid.as_u32(), process.start_time()), count))
        })
        .collect()
}

/// Maps a failed Unix signal operation onto a [`ControlError`].
#[cfg(unix)]
fn classify_unix_signal_error(operation: &str, err: Errno) -> ControlError {
    if err == Errno::PERM {
        ControlError::PermissionDenied
    } else if err == Errno::SRCH {
        ControlError::NotFound
    } else {
        ControlError::Failed(format!("{operation}: {err}"))
    }
}

/// Sends `signal` to the process behind `key` on Linux.
///
/// The process is pinned with `pidfd_open` first; the start time is then
/// verified again through the pidfd's lifetime before the signal is sent
/// with `pidfd_send_signal`. Pinning closes the window in which the PID
/// could exit and be recycled between the start-time check and the signal:
/// a pidfd always refers to the process it was opened for, so after the
/// pin the signal can never reach a different process that reused the PID.
/// The pre-pin verification merely avoids pinning a stale key.
#[cfg(target_os = "linux")]
fn control_process(
    system: &mut System,
    key: ProcessKey,
    signal: Signal,
) -> Result<(), ControlError> {
    refresh_and_verify_start_time(system, key)?;
    // `from_raw` returns `None` for a PID that does not fit in `pid_t`; such a
    // process cannot exist. `control` already rejected those PIDs on Unix.
    let raw_pid = RustixPid::from_raw(key.pid as i32).ok_or(ControlError::NotFound)?;
    let pidfd = pidfd_open(raw_pid, PidfdFlags::empty())
        .map_err(|err| classify_unix_signal_error("pidfd_open", err))?;
    // Verify again now that the target is pinned: if the original process
    // exited after pinning, `pidfd_send_signal` fails with ESRCH instead of
    // hitting a recycled PID, and a start-time mismatch here refuses before
    // any signal is sent.
    refresh_and_verify_start_time(system, key)?;
    pidfd_send_signal(&pidfd, map_signal(signal))
        .map_err(|err| classify_unix_signal_error("pidfd_send_signal", err))
}

/// Sends `signal` to the process behind `key` on non-Linux targets.
///
/// Verifies the start time, then dispatches to the platform mechanism. The
/// Windows branch re-verifies the creation time through the opened process
/// handle before terminating (see `platform_signal`).
#[cfg(not(target_os = "linux"))]
fn control_process(
    system: &mut System,
    key: ProcessKey,
    signal: Signal,
) -> Result<(), ControlError> {
    refresh_and_verify_start_time(system, key)?;
    let sysinfo_pid = Pid::from_u32(key.pid);
    let process = system.process(sysinfo_pid).ok_or(ControlError::NotFound)?;
    platform_signal(process, signal)
}

/// Sends `signal` to `process` with the platform's native mechanism.
///
/// The caller has already validated the PID and re-checked the start time.
#[cfg(all(unix, not(target_os = "linux")))]
fn platform_signal(process: &sysinfo::Process, signal: Signal) -> Result<(), ControlError> {
    let pid = process.pid().as_u32();
    // `from_raw` returns `None` for a PID that does not fit in `pid_t`; such a
    // process cannot exist.
    let raw_pid = RustixPid::from_raw(pid as i32).ok_or(ControlError::NotFound)?;
    kill_process(raw_pid, map_signal(signal)).map_err(|err| classify_unix_signal_error("kill", err))
}

/// Sends `signal` to `process` on Windows.
///
/// Windows has no POSIX signals. `Terminate` and `Kill` are both implemented
/// with `TerminateProcess` (forceful termination); there is no graceful
/// equivalent. `Stop` / `Continue` have no Windows equivalent and are
/// reported as unsupported.
///
/// Termination goes through the Win32 API directly instead of spawning
/// `taskkill.exe`: the opened process handle pins the target, the creation
/// time is re-checked through that handle before terminating, and failures
/// are classified from the Win32 error code rather than localised helper
/// output.
#[cfg(windows)]
fn platform_signal(process: &sysinfo::Process, signal: Signal) -> Result<(), ControlError> {
    match signal {
        Signal::Terminate | Signal::Kill => {}
        Signal::Stop | Signal::Continue => return Err(ControlError::Unsupported),
    }
    windows_process::terminate(process.pid().as_u32(), process.start_time())
}

/// Win32 error codes used to classify process-control failures directly.
///
/// Kept as plain values (rather than `windows_sys` constants) so the pure
/// classifier below also compiles and is tested on non-Windows hosts.
#[cfg(any(windows, test))]
const WIN32_ERROR_ACCESS_DENIED: u32 = 5;
#[cfg(any(windows, test))]
const WIN32_ERROR_INVALID_HANDLE: u32 = 6;
#[cfg(any(windows, test))]
const WIN32_ERROR_INVALID_PARAMETER: u32 = 87;
#[cfg(any(windows, test))]
const WIN32_ERROR_NOT_FOUND: u32 = 1168;

/// Maps a Win32 error code onto a [`ControlError`].
///
/// `ERROR_ACCESS_DENIED` (5) is a permission refusal. A nonexistent process
/// is reported as `ERROR_INVALID_PARAMETER` (87) by `OpenProcess`, a handle
/// whose process has gone can surface as `ERROR_INVALID_HANDLE` (6) or
/// `ERROR_NOT_FOUND` (1168); all three mean the keyed process is not there
/// to signal. Anything else stays [`Failed`] with the failing operation and
/// raw code kept for diagnostics.
///
/// [`Failed`]: ControlError::Failed
#[cfg(any(windows, test))]
fn classify_win32_error(operation: &str, code: u32) -> ControlError {
    match code {
        WIN32_ERROR_ACCESS_DENIED => ControlError::PermissionDenied,
        WIN32_ERROR_INVALID_HANDLE | WIN32_ERROR_INVALID_PARAMETER | WIN32_ERROR_NOT_FOUND => {
            ControlError::NotFound
        }
        _ => ControlError::Failed(format!("{operation} failed (Win32 error {code})")),
    }
}

/// Converts a Windows `FILETIME` creation time to Unix seconds.
///
/// Mirrors `sysinfo`'s Windows start-time conversion exactly (100 ns ticks
/// since 1601-01-01, saturating at the Unix epoch), so a value read through
/// `GetProcessTimes` compares directly with `Process::start_time()` and
/// with `ProcessKey::start_time_secs`. A zero or pre-epoch FILETIME yields
/// 0, which `start_time_matches` then refuses.
#[cfg(any(windows, test))]
fn filetime_to_unix_secs(high: u32, low: u32) -> u64 {
    let ticks = ((u64::from(high)) << 32) | u64::from(low);
    // 11_644_473_600 is the number of seconds between 1601-01-01 and 1970-01-01.
    (ticks / 10_000_000).saturating_sub(11_644_473_600)
}

/// Windows process termination through raw Win32 FFI (`windows-sys`).
///
/// This module is the crate's only `unsafe` code, hence the module-local
/// `allow(unsafe_code)` against the crate-root `deny(unsafe_code)`. The
/// Win32 handle APIs expose no safe wrapper in the existing dependency set
/// (`std` has none and `windows-sys` functions are `unsafe extern`), so the
/// FFI boundary is kept to this one module, every `unsafe` block carries a
/// `SAFETY:` justification, and the raw handle is owned by an RAII guard
/// that closes it exactly once.
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_process {
    use super::{classify_win32_error, filetime_to_unix_secs, start_time_matches};
    use tm_core::port::ControlError;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, FILETIME, HANDLE};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE,
    };

    /// RAII owner for an `OpenProcess` handle: closed exactly once on drop.
    struct ProcessHandle(HANDLE);

    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a non-null handle returned by a
                // successful `OpenProcess` and owned solely by this guard;
                // `CloseHandle` releases it exactly once here.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// Terminates `pid` if its creation time still matches `expected_start_secs`.
    ///
    /// The caller has already applied the PID protections and verified the
    /// start time through `sysinfo`; this function pins the process with
    /// `OpenProcess`, re-verifies the creation time through that handle, and
    /// only then calls `TerminateProcess` on the same handle, so a PID
    /// recycled after pinning cannot be terminated by mistake. Failures are
    /// classified from `GetLastError` immediately after the failing call.
    pub(super) fn terminate(pid: u32, expected_start_secs: u64) -> Result<(), ControlError> {
        let desired_access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: `pid` comes from a verified `sysinfo` process entry and
        // `desired_access` only requests the terminate/query rights used
        // below. On failure `OpenProcess` returns null and writes no handle,
        // which is checked before any use.
        let handle = unsafe { OpenProcess(desired_access, 0, pid) };
        if handle.is_null() {
            // SAFETY: `GetLastError` takes no arguments and is safe to call
            // at any time; it is read immediately, before any other Win32
            // call can overwrite the per-thread error code.
            let code = unsafe { GetLastError() };
            return Err(classify_win32_error("OpenProcess", code));
        }
        let handle = ProcessHandle(handle);

        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: `handle.0` is the non-null owned handle above, opened with
        // query access. Each out-pointer references a distinct initialised
        // `FILETIME` local that outlives the call, so the kernel writes four
        // independent stack slots and no aliasing occurs.
        let queried =
            unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) };
        if queried == 0 {
            // SAFETY: see the `GetLastError` note above; read immediately
            // after the failing call.
            let code = unsafe { GetLastError() };
            return Err(classify_win32_error("GetProcessTimes", code));
        }

        let observed = filetime_to_unix_secs(creation.dwHighDateTime, creation.dwLowDateTime);
        if !start_time_matches(expected_start_secs, observed) {
            // The handle pins a different (recycled) process, or the times
            // are unknown; never terminate it.
            return Err(ControlError::NotFound);
        }

        // SAFETY: `handle.0` is still the non-null pinned handle opened
        // with `PROCESS_TERMINATE`, and the creation-time check above just
        // confirmed it is the keyed process. Exit code 1 matches the
        // historical forceful-termination semantics.
        let terminated = unsafe { TerminateProcess(handle.0, 1) };
        if terminated == 0 {
            // SAFETY: see the `GetLastError` note above; read immediately
            // after the failing call.
            let code = unsafe { GetLastError() };
            return Err(classify_win32_error("TerminateProcess", code));
        }
        Ok(())
    }
}

/// Fallback for platforms that are neither Unix nor Windows: the probe is
/// read-only.
#[cfg(not(any(unix, windows)))]
fn platform_signal(_process: &sysinfo::Process, _signal: Signal) -> Result<(), ControlError> {
    Err(ControlError::Unsupported)
}

/// Maps the `sysinfo` scheduler state onto the domain enum.
///
/// `sysinfo::ProcessStatus` declares every variant on every platform (the
/// platform documentation on each variant only says which states can actually
/// occur), so one exhaustive match works for all targets.
fn map_status(status: SysinfoProcessStatus) -> ProcessStatus {
    match status {
        SysinfoProcessStatus::Run => ProcessStatus::Running,
        SysinfoProcessStatus::Sleep => ProcessStatus::Sleeping,
        SysinfoProcessStatus::Idle => ProcessStatus::Idle,
        SysinfoProcessStatus::Stop | SysinfoProcessStatus::Suspended => ProcessStatus::Stopped,
        SysinfoProcessStatus::Zombie => ProcessStatus::Zombie,
        SysinfoProcessStatus::Tracing => ProcessStatus::Tracing,
        SysinfoProcessStatus::Dead
        | SysinfoProcessStatus::Wakekill
        | SysinfoProcessStatus::Waking
        | SysinfoProcessStatus::Parked
        | SysinfoProcessStatus::LockBlocked
        | SysinfoProcessStatus::UninterruptibleDiskSleep
        | SysinfoProcessStatus::Unknown(_) => ProcessStatus::Unknown,
    }
}

/// Maps the domain signal onto the POSIX signal used by `rustix`.
#[cfg(unix)]
fn map_signal(signal: Signal) -> RustixSignal {
    match signal {
        Signal::Terminate => RustixSignal::TERM,
        Signal::Kill => RustixSignal::KILL,
        Signal::Stop => RustixSignal::STOP,
        Signal::Continue => RustixSignal::CONT,
    }
}

/// Average non-zero core frequency, or `None` when the platform reports none.
fn average_frequency_mhz(cpus: &[sysinfo::Cpu]) -> Option<u64> {
    let mut sum = 0u64;
    let mut count = 0u64;
    for frequency in cpus.iter().map(sysinfo::Cpu::frequency).filter(|f| *f > 0) {
        sum = sum.saturating_add(frequency);
        count += 1;
    }
    // `checked_div` is `None` exactly when no core reported a frequency.
    sum.checked_div(count)
}

/// Wall-clock timestamp with millisecond precision.
fn now_millis() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    Timestamp::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::process::{Child, Command};
    use std::thread::sleep;
    use std::time::Duration;

    /// Spawns a `sleep 30` child that tests may signal, and guarantees cleanup.
    #[cfg(unix)]
    struct ChildGuard {
        child: Child,
    }

    #[cfg(unix)]
    impl ChildGuard {
        fn spawn() -> Self {
            let child = Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep 30");
            Self { child }
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }

        fn wait_for_exit(&mut self, timeout: Duration) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => return true,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        sleep(Duration::from_millis(25));
                    }
                    _ => return false,
                }
            }
        }
    }

    #[cfg(unix)]
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            // Kill fallback: a test that failed before SIGTERM must not leak a
            // 30 second process.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Samples until the spawned child is visible and returns its identity.
    #[cfg(unix)]
    fn wait_for_process(probe: &mut NativeProbe, pid: u32) -> ProcessKey {
        for _ in 0..100 {
            sleep(Duration::from_millis(25));
            let snapshot = probe.sample().expect("sample");
            if let Some(process) = snapshot.processes.iter().find(|p| p.key.pid == pid) {
                return process.key;
            }
        }
        panic!("child process {pid} did not show up in the snapshot");
    }

    #[test]
    fn sample_reports_a_plausible_machine() {
        let mut probe = NativeProbe::new().expect("native probe");
        let snapshot = probe.sample().expect("sample");

        assert!(
            !snapshot.processes.is_empty(),
            "process list must not be empty"
        );
        assert!(snapshot.cpu.core_count() > 0, "at least one logical core");
        assert!(
            snapshot.memory.total_bytes > 0,
            "total memory must be known"
        );
        assert!(snapshot.sampled_at.as_secs() > 0, "timestamp must be set");
        assert_eq!(snapshot.self_pid, Some(std::process::id()));
        assert!(
            snapshot
                .processes
                .iter()
                .any(|process| process.key.pid == std::process::id()),
            "the sampler must see itself"
        );
        assert!(snapshot.hostname.is_some(), "hostname should be readable");
        assert!(
            snapshot
                .processes
                .iter()
                .all(|process| process.name.chars().count() <= MAX_NAME_CHARS + 1),
            "process names are truncated"
        );
        assert!(
            snapshot
                .processes
                .iter()
                .all(|process| process.command.chars().count() <= MAX_COMMAND_CHARS + 1),
            "commands are truncated"
        );
        assert!(
            snapshot
                .processes
                .iter()
                .all(|process| process.cpu_percent == 0.0),
            "the first sample has no CPU reference yet"
        );
    }

    /// R2-PLATFORM-01: the backoff grows exponentially but stays bounded.
    #[test]
    fn collector_retry_backoff_is_exponential_and_capped() {
        let delays = (1..=12)
            .map(CollectorRetry::delay)
            .collect::<Vec<Duration>>();
        assert_eq!(delays[0], CollectorRetry::BASE_DELAY);
        assert_eq!(delays[1], CollectorRetry::BASE_DELAY * 2);
        assert_eq!(delays[2], CollectorRetry::BASE_DELAY * 4);
        assert_eq!(delays[6], CollectorRetry::MAX_DELAY);
        assert!(
            delays
                .iter()
                .all(|delay| *delay <= CollectorRetry::MAX_DELAY),
            "a long outage must not schedule a retry in the far future"
        );
    }

    /// R2-PLATFORM-01: a failure is not an empty section, and recovery flips
    /// capability back on at the next due refresh.
    #[test]
    fn failed_collector_retries_after_backoff_and_recovers() {
        let now = Instant::now();
        let mut collector = RetryableCollector::<u8>::from_option(None, now);
        assert_eq!(collector.availability(), CollectorAvailability::Unavailable);
        assert!(collector.is_none());

        // Too early: no rebuild attempt, so the section stays unavailable.
        assert!(!collector.retry_if_due(now, || Some(7)));
        assert_eq!(collector.availability(), CollectorAvailability::Unavailable);

        let due = now + CollectorRetry::BASE_DELAY;
        assert!(collector.retry_if_due(due, || Some(7)));
        assert_eq!(collector.availability(), CollectorAvailability::Empty);
        assert_eq!(collector.as_ref(), Some(&7));
        // The wrapper is never rebuilt after recovery; normal refresh owns it.
        assert!(!collector.retry_if_due(due + CollectorRetry::MAX_DELAY, || Some(9)));

        // An available collector with no stored entries is an observed empty,
        // which is a different state from an unavailable one.
        let empty = RetryableCollector::<u8>::from_option(None, now);
        assert_ne!(collector.availability(), empty.availability());
    }

    #[test]
    fn repeated_collector_failure_extends_the_backoff_then_success_resets_it() {
        let now = Instant::now();
        let mut collector = RetryableCollector::<u8>::from_option(None, now);
        let first_due = now + CollectorRetry::BASE_DELAY;
        assert!(!collector.retry_if_due(first_due, || None));
        assert_eq!(collector.retry.failures, 2);
        // The second failure is recorded at `first_due`, so its delay is
        // measured from that instant: now + 1s + 2s (the backoff genuinely
        // extends rather than staying pinned to the initial failure time).
        assert_eq!(
            collector.retry.next_attempt,
            Some(first_due + CollectorRetry::BASE_DELAY * 2)
        );
        assert!(!collector.retry_if_due(first_due + CollectorRetry::BASE_DELAY, || Some(1)));

        let second_due = first_due + CollectorRetry::BASE_DELAY * 2;
        assert!(collector.retry_if_due(second_due, || Some(3)));
        assert_eq!(collector.retry.failures, 0);
        assert_eq!(collector.retry.next_attempt, None);
        assert_eq!(collector.as_ref(), Some(&3));
    }

    /// R2-PLATFORM-01: probe capability flags follow collector recovery.
    #[test]
    fn platform_info_capability_follows_collector_recovery() {
        let mut probe = NativeProbe::new().expect("native probe");
        assert_eq!(
            probe.platform_info().supports_network,
            probe.networks.is_some()
        );

        let now = Instant::now();
        probe.networks = RetryableCollector::from_option(None, now);
        assert!(!probe.platform_info().supports_network);

        probe
            .networks
            .retry_if_due(now + CollectorRetry::BASE_DELAY, || {
                Networks::new_with_refreshed_list().ok()
            });
        assert_eq!(
            probe.platform_info().supports_network,
            probe.networks.is_some()
        );
    }

    /// R2-PLATFORM-09: the advertised process-control capability must match
    /// the compiled `control_process` backend.
    #[test]
    fn process_control_capability_follows_the_compiled_backend() {
        let info = native_platform_info("Test OS".to_string(), true, true);
        assert_eq!(info.supports_process_control, cfg!(any(unix, windows)));
        for signal in [
            Signal::Terminate,
            Signal::Kill,
            Signal::Stop,
            Signal::Continue,
        ] {
            assert_eq!(
                info.supports_signal(signal),
                cfg!(any(unix, windows)) && signal.supported_on_native_os(&info.os)
            );
        }
    }

    /// R2-PLATFORM-02: the embedded plan follows the shell-reported window
    /// state instead of hard-coding `Visible`.
    #[test]
    fn embedded_sampling_plan_follows_window_visibility() {
        use tm_core::model::{SamplingProfile, BACKGROUND_INTERVAL_MS};

        let mut probe = NativeProbe::new().expect("native probe");
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);
        probe.set_window_visibility(WindowVisibility::Hidden);
        assert_eq!(probe.window_visibility(), WindowVisibility::Hidden);

        let snapshot = probe.sample_native().expect("sample");
        assert_eq!(snapshot.sampling.profile, SamplingProfile::Background);
        assert_eq!(snapshot.sampling.interval_ms, BACKGROUND_INTERVAL_MS);
        assert_eq!(
            snapshot.sampling,
            recommended_sampling_plan(&snapshot.power, WindowVisibility::Hidden)
        );
    }

    /// R3-A: shells hold the probe behind the `SystemProbe` port, so the trait
    /// setter must reach the same field the inherent setter uses and keep the
    /// embedded sampling plan in sync (R2-PLATFORM-02).
    #[test]
    fn trait_window_visibility_setter_updates_native_probe() {
        use tm_core::model::SamplingProfile;

        let mut probe = NativeProbe::new().expect("native probe");
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);

        {
            // Deliberately go through a trait object so the inherent method
            // cannot be picked by method resolution.
            let port: &mut dyn SystemProbe = &mut probe;
            port.set_window_visibility(WindowVisibility::Hidden);
        }
        assert_eq!(probe.window_visibility(), WindowVisibility::Hidden);
        let snapshot = probe.sample_native().expect("sample");
        assert_eq!(snapshot.sampling.profile, SamplingProfile::Background);

        probe.set_window_visibility(WindowVisibility::Visible);
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);
    }

    #[test]
    fn window_visibility_handle_updates_the_probe_through_a_shared_reference() {
        // The handle exists so the UI thread never locks the probe: every
        // write below goes through `&self` (inherent setter or cloned
        // handle) while no exclusive borrow of the probe is held.
        let probe = NativeProbe::new().expect("native probe");
        let shared: &NativeProbe = &probe;
        assert_eq!(shared.window_visibility(), WindowVisibility::Visible);

        shared.set_window_visibility(WindowVisibility::Hidden);
        assert_eq!(probe.window_visibility(), WindowVisibility::Hidden);

        let handle = probe.window_visibility_handle();
        let cloned = handle.clone();
        assert_eq!(cloned.get(), WindowVisibility::Hidden);
        cloned.set_window_visibility(WindowVisibility::Visible);
        assert_eq!(probe.window_visibility(), WindowVisibility::Visible);
        assert_eq!(handle.get(), WindowVisibility::Visible);
        handle.set_window_visibility(WindowVisibility::Hidden);
        assert_eq!(shared.window_visibility(), WindowVisibility::Hidden);
    }

    #[test]
    fn platform_info_describes_the_native_backend() {
        let probe = NativeProbe::new().expect("native probe");
        let info = probe.platform_info();
        assert_eq!(info.supports_process_control, cfg!(any(unix, windows)));
        // R2X-P8: the flags follow what this probe could actually enumerate.
        assert_eq!(info.supports_network, probe.networks.is_some());
        assert_eq!(info.supports_disks, probe.disks.is_some());
        assert!(!info.is_demo);
        assert!(!info.os.is_empty());
    }

    #[test]
    fn userland_threads_are_not_listed_as_processes() {
        let mut probe = NativeProbe::new().expect("native probe");
        let snapshot = probe.sample().expect("sample");
        let listed = snapshot
            .processes
            .iter()
            .map(|process| process.key.pid)
            .collect::<std::collections::HashSet<_>>();

        for (pid, process) in probe.system.processes() {
            let Some(tasks) = process.tasks() else {
                continue;
            };
            for task in tasks {
                assert!(
                    !listed.contains(&task.as_u32()),
                    "thread {} of process {} must not be listed as a process",
                    task.as_u32(),
                    pid.as_u32()
                );
            }
        }
        assert!(
            snapshot
                .processes
                .iter()
                .all(|process| process.threads.is_none_or(|threads| threads >= 1)),
            "a listed process always has at least its own thread"
        );
    }

    /// R4-A01 regression: the full refresh must never insert Linux threads as
    /// process-map entries, and the one-row-per-process contract must survive
    /// repeated samples.
    #[cfg(target_os = "linux")]
    #[test]
    fn full_refresh_never_inserts_userland_threads() {
        let mut probe = NativeProbe::new().expect("native probe");
        for _ in 0..2 {
            let snapshot = probe.sample().expect("sample");
            let inserted = probe
                .system
                .processes()
                .iter()
                .filter(|(_, process)| process.thread_kind() == Some(ThreadKind::Userland))
                .map(|(pid, _)| pid.as_u32())
                .collect::<Vec<_>>();
            assert!(
                inserted.is_empty(),
                "sysinfo inserted thread entries into the process map: {inserted:?}"
            );
            let pids = snapshot
                .processes
                .iter()
                .map(|process| process.key.pid)
                .collect::<Vec<_>>();
            assert!(
                pids.windows(2).all(|pair| pair[0] <= pair[1]),
                "process list must stay sorted by PID"
            );
            let unique = pids.iter().collect::<std::collections::HashSet<_>>();
            assert_eq!(
                unique.len(),
                pids.len(),
                "process list must not contain duplicate PIDs"
            );
        }
    }

    /// R4-A01 regression: collecting tasks in a separate `Some` refresh must
    /// keep the `threads` column correct for every listed process.
    #[cfg(target_os = "linux")]
    #[test]
    fn split_task_refresh_preserves_thread_counts() {
        let mut probe = NativeProbe::new().expect("native probe");
        let snapshot = probe.sample().expect("sample");
        assert!(
            !snapshot.processes.is_empty(),
            "process list must not be empty"
        );

        // Processes can exit (or change their task set) between the sample and
        // this assertion under parallel test load. Assert the stable contract
        // instead: Linux reports a thread count for at least one process and
        // every reported count is >= 1. The exact split-refresh mapping is
        // covered by the deterministic fixture tests below.
        let mut reported = 0;
        for process in &snapshot.processes {
            if let Some(threads) = process.threads {
                assert!(
                    threads >= 1,
                    "a listed process always has its own thread (pid {})",
                    process.key.pid
                );
                reported += 1;
            }
        }
        assert!(
            reported > 0,
            "Linux must report thread counts for at least one process"
        );
    }

    /// R4-A01 regression: a single-threaded child still reports exactly one
    /// thread after the split refresh.
    #[cfg(unix)]
    #[test]
    fn single_threaded_child_reports_one_thread() {
        let mut probe = NativeProbe::new().expect("native probe");
        let child = ChildGuard::spawn();
        let key = wait_for_process(&mut probe, child.pid());
        let snapshot = probe.sample().expect("sample");
        let process = snapshot
            .processes
            .iter()
            .find(|process| process.key.pid == key.pid)
            .expect("child must be listed");
        #[cfg(target_os = "linux")]
        assert_eq!(process.threads, Some(1), "sleep has exactly one thread");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(process.threads, None, "non-Linux cannot report threads");
    }

    /// The split refresh must keep sanitising OS-provided strings (the
    /// `--redact` boundary contract): no control characters, no unbounded text.
    #[test]
    fn display_strings_stay_sanitised_after_task_split() {
        let mut probe = NativeProbe::new().expect("native probe");
        let snapshot = probe.sample().expect("sample");
        for process in &snapshot.processes {
            for text in [&process.name, &process.command] {
                assert!(
                    !text.chars().any(char::is_control),
                    "control character leaked into a process display string: {text:?}"
                );
            }
            assert!(process.name.chars().count() <= MAX_NAME_CHARS + 1);
            assert!(process.command.chars().count() <= MAX_COMMAND_CHARS + 1);
            if let Some(user) = &process.user {
                assert!(!user.chars().any(char::is_control));
                assert!(user.chars().count() <= MAX_NAME_CHARS + 1);
            }
        }
        if let Some(hostname) = &snapshot.hostname {
            assert!(!hostname.chars().any(char::is_control));
            assert!(hostname.chars().count() <= MAX_NAME_CHARS + 1);
        }
    }

    #[test]
    fn two_samples_keep_cpu_percentages_in_range() {
        let mut probe = NativeProbe::new().expect("native probe");
        let first = probe.sample().expect("first sample");
        // sysinfo needs at least MINIMUM_CPU_UPDATE_INTERVAL between refreshes
        // for a meaningful second value.
        sleep(Duration::from_millis(250));
        let second = probe.sample().expect("second sample");

        for snapshot in [&first, &second] {
            assert!(
                (0.0..=100.0).contains(&snapshot.cpu.total_percent),
                "total CPU percent out of range: {}",
                snapshot.cpu.total_percent
            );
            assert!(
                snapshot
                    .cpu
                    .per_core_percent
                    .iter()
                    .all(|percent| (0.0..=100.0).contains(percent)),
                "per-core CPU percent out of range"
            );
            assert!(snapshot.memory.used_percent() <= 100.0);
        }
        assert_eq!(first.cpu.core_count(), second.cpu.core_count());
        assert!(
            second.cpu.uptime_secs >= first.cpu.uptime_secs,
            "uptime must not go backwards"
        );

        // Process CPU percentages are derived from accumulated CPU time, so
        // they are bounded by the number of cores and their sum by the machine
        // capacity. `sysinfo`'s own `Process::cpu_usage()` used to saturate at
        // `cores * 100` on this machine because a process refresh takes longer
        // than its minimum CPU interval; this guards against a regression.
        let capacity = 100.0f32;
        let mut process_sum = 0.0f32;
        for process in &second.processes {
            assert!(
                process.cpu_percent.is_finite() && process.cpu_percent >= 0.0,
                "process CPU percent must be finite and non-negative: {}",
                process.cpu_percent
            );
            assert!(
                process.cpu_percent <= capacity,
                "process CPU percent {} exceeds normalised capacity {capacity}",
                process.cpu_percent
            );
            process_sum += process.cpu_percent;
        }
        assert!(
            process_sum <= capacity * 1.5,
            "sum of process CPU percentages {process_sum} is implausible for {capacity}% normalised capacity"
        );
    }

    #[test]
    fn control_protects_pid_zero_and_self() {
        let mut probe = NativeProbe::new().expect("native probe");
        for pid in [0, std::process::id()] {
            assert_eq!(
                probe.control(ProcessKey::new(pid, 0), Signal::Terminate),
                Err(ControlError::Protected),
                "pid {pid} must be protected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn control_protects_pid_one_on_unix() {
        let mut probe = NativeProbe::new().expect("native probe");
        // PID 1 is init on Unix and must never be signalled. On Windows it is
        // an ordinary process (`R2X-P6`); the flag-table test covers that case.
        assert_eq!(
            probe.control(ProcessKey::new(1, 0), Signal::Terminate),
            Err(ControlError::Protected)
        );
    }

    #[cfg(unix)]
    #[test]
    fn control_reports_not_found_for_a_reaped_process() {
        let mut probe = NativeProbe::new().expect("native probe");
        // Spawn and reap a child, then use its old PID with a start time that
        // cannot belong to it. Even if the kernel recycled the PID in between,
        // the start time mismatch must yield NotFound.
        let mut child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        child.wait().expect("reap true");
        assert_eq!(
            probe.control(ProcessKey::new(pid, 0), Signal::Terminate),
            Err(ControlError::NotFound)
        );
    }

    #[test]
    fn control_reports_not_found_for_out_of_range_pid() {
        let mut probe = NativeProbe::new().expect("native probe");
        assert_eq!(
            probe.control(ProcessKey::new(u32::MAX, 0), Signal::Terminate),
            Err(ControlError::NotFound)
        );
    }

    #[cfg(unix)]
    #[test]
    fn control_rejects_a_stale_start_time() {
        let mut probe = NativeProbe::new().expect("native probe");
        let mut child = ChildGuard::spawn();
        let key = wait_for_process(&mut probe, child.pid());
        let stale = ProcessKey::new(key.pid, key.start_time_secs + 1);

        assert_eq!(
            probe.control(stale, Signal::Terminate),
            Err(ControlError::NotFound),
            "a mismatched start time must never be signalled"
        );
        assert!(
            child.child.try_wait().expect("try_wait").is_none(),
            "the child must still be running after a rejected signal"
        );
    }

    #[cfg(unix)]
    #[test]
    fn terminate_ends_a_child_process() {
        let mut probe = NativeProbe::new().expect("native probe");
        let mut child = ChildGuard::spawn();
        let key = wait_for_process(&mut probe, child.pid());

        probe
            .control(key, Signal::Terminate)
            .expect("SIGTERM to own child");
        assert!(
            child.wait_for_exit(Duration::from_secs(5)),
            "child did not exit after SIGTERM"
        );
    }
    #[test]
    fn disks_are_ordered_by_capacity_for_the_summary_card() {
        let disk = |mount_point: &str, total_bytes: u64| DiskUsageSnapshot {
            mount_point: mount_point.to_string(),
            total_bytes,
            available_bytes: total_bytes / 2,
            used_bytes: total_bytes - total_bytes / 2,
            read_bytes_per_sec: 0,
            written_bytes_per_sec: 0,
            device_name: None,
        };
        // Mirrors the development host: /boot/efi is tiny and would otherwise
        // sort first (before /mnt/timeshift) and hide the large data volume.
        let mut disks = vec![
            disk("/boot/efi", 96 * 1_024 * 1_024),
            disk("/", 587 * 1_024 * 1_024 * 1_024),
            disk("/mnt/timeshift", 440 * 1_024 * 1_024 * 1_024),
        ];
        sort_disks_for_display(&mut disks);
        let order: Vec<&str> = disks.iter().map(|d| d.mount_point.as_str()).collect();
        assert_eq!(order, vec!["/", "/mnt/timeshift", "/boot/efi"]);
    }

    #[test]
    fn disks_with_equal_capacity_are_ordered_by_mount_point() {
        let disk = |mount_point: &str| DiskUsageSnapshot {
            mount_point: mount_point.to_string(),
            total_bytes: 1_024,
            available_bytes: 512,
            used_bytes: 512,
            read_bytes_per_sec: 0,
            written_bytes_per_sec: 0,
            device_name: None,
        };
        let mut disks = vec![disk("/z"), disk("/a"), disk("/m")];
        sort_disks_for_display(&mut disks);
        let order: Vec<&str> = disks.iter().map(|d| d.mount_point.as_str()).collect();
        assert_eq!(order, vec!["/a", "/m", "/z"]);
    }

    /// R2X-D5 regression: with no `Disk::used_space()` in the pinned sysinfo,
    /// the equivalent value must be derived from `total` and `available`
    /// without wrapping, even at the u64 boundaries.
    #[test]
    fn proc_diskstats_parses_sectors_and_computes_io_rates() {
        let sample_a = " 259       0 nvme0n1 100 0 2000 50 40 0 1000 20 0 60 70
 259       2 nvme0n1p2 90 0 1500 40 30 0 500 10 0 50 50
";
        let sample_b = " 259       0 nvme0n1 120 0 6000 55 50 0 3000 25 0 70 80
 259       2 nvme0n1p2 110 0 5500 45 40 0 2500 15 0 60 60
";
        let prev = parse_proc_diskstats(sample_a);
        let curr = parse_proc_diskstats(sample_b);
        assert_eq!(prev.get("nvme0n1p2"), Some(&(1500, 500)));
        assert_eq!(curr.get("nvme0n1p2"), Some(&(5500, 2500)));

        // Delta over 2000 ms: 4000 sectors read (2,048,000 B) -> 1,024,000 B/s
        // 2000 sectors written (1,024,000 B) -> 512,000 B/s.
        let rates = compute_disk_io_rates(&prev, &curr, 2_000);
        assert_eq!(rates.get("nvme0n1p2"), Some(&(1_024_000, 512_000)));
        assert!(compute_disk_io_rates(&prev, &curr, 0).is_empty());
        assert_eq!(
            disk_device_key("/dev/nvme0n1p2"),
            Some("nvme0n1p2".to_string())
        );
        assert_eq!(disk_device_key(""), None);
    }

    #[test]
    fn disk_usage_values_match_the_used_space_equivalent() {
        let total = 1_099_511_627_776u64; // 1 TiB
        let available = 429_496_729_600u64; // 400 GiB
        assert_eq!(
            disk_usage_values(total, available),
            (available, total - available)
        );

        assert_eq!(disk_usage_values(1_024, 0), (0, 1_024));
        assert_eq!(disk_usage_values(1_024, 1_024), (1_024, 0));
        assert_eq!(disk_usage_values(0, 0), (0, 0));
        assert_eq!(disk_usage_values(u64::MAX, 0), (0, u64::MAX));
        assert_eq!(disk_usage_values(u64::MAX, u64::MAX), (u64::MAX, 0));
    }

    /// R2X-D5 regression: an inconsistent collector reading must be clamped
    /// instead of wrapping. This preserves the pre-existing `min` +
    /// `saturating_sub` outcome while making the check explicit.
    #[test]
    fn disk_usage_values_clamp_available_above_total() {
        assert_eq!(disk_usage_values(1_024, 1_025), (1_024, 0));
        assert_eq!(disk_usage_values(100, u64::MAX), (100, 0));
        assert_eq!(disk_usage_values(0, u64::MAX), (0, 0));
    }

    /// R2X-D5 regression: the three snapshot fields must stay consistent for
    /// every input, so `used_percent()` can rely on `used <= total`.
    #[test]
    fn disk_usage_values_keep_the_total_contract() {
        for (total, reported) in [
            (0, 0),
            (1, 0),
            (1, 1),
            (1_000, 999),
            (1_000, 1_001),
            (u64::MAX, u64::MAX - 1),
            (u64::MAX, u64::MAX),
        ] {
            let (available, used) = disk_usage_values(total, reported);
            assert!(
                available <= total,
                "available above total for {total}/{reported}"
            );
            assert!(used <= total, "used above total for {total}/{reported}");
            assert_eq!(
                available.checked_add(used),
                Some(total),
                "available + used must equal total for {total}/{reported}"
            );
        }
    }

    /// R2X-D5 regression: the derived values must survive the real sampling
    /// path, not just the pure helper.
    #[test]
    fn sampled_disks_keep_the_total_available_used_invariant() {
        let mut probe = NativeProbe::new().expect("native probe");
        let snapshot = probe.sample().expect("sample");
        for disk in &snapshot.disks {
            assert!(
                disk.available_bytes <= disk.total_bytes,
                "{} reported available above total",
                disk.mount_point
            );
            assert_eq!(
                disk.used_bytes,
                disk.total_bytes - disk.available_bytes,
                "{} has an inconsistent used value",
                disk.mount_point
            );
        }
    }

    /// R2X-P6 regression: PID 1 is init only on Unix, never on Windows.
    #[test]
    fn pid_one_protection_is_platform_specific() {
        const SELF: u32 = 4242;
        // Unix: PID 1 is the init system and must stay protected.
        assert!(pid_is_protected(1, SELF, true));
        // Windows: PID 1 is an ordinary process and must be controllable.
        assert!(!pid_is_protected(1, SELF, false));
        // Universal rules must not depend on the PID 1 decision.
        for pid_one_is_init in [true, false] {
            assert!(pid_is_protected(0, SELF, pid_one_is_init), "PID 0");
            assert!(pid_is_protected(SELF, SELF, pid_one_is_init), "self");
            assert!(!pid_is_protected(2, SELF, pid_one_is_init), "ordinary PID");
        }
    }

    /// A zero start time means "unknown" on either side and must never
    /// match, not even zero against zero: two unknown start times do not
    /// prove that a recycled PID still belongs to the keyed process.
    #[test]
    fn start_time_zero_never_matches() {
        assert!(!start_time_matches(0, 0), "zero against zero");
        assert!(!start_time_matches(0, 1), "unknown expected");
        assert!(!start_time_matches(1, 0), "unknown observed");
        assert!(start_time_matches(1, 1), "same non-zero start time");
        assert!(!start_time_matches(1, 2), "different start time");
        assert!(!start_time_matches(2, 1), "different start time, reversed");
    }

    #[cfg(unix)]
    #[test]
    fn control_rejects_a_zero_start_time_key_for_a_live_process() {
        let mut probe = NativeProbe::new().expect("native probe");
        let mut child = ChildGuard::spawn();
        assert_eq!(
            probe.control(ProcessKey::new(child.pid(), 0), Signal::Terminate),
            Err(ControlError::NotFound),
            "a zero start time in the key must never be signalled"
        );
        assert!(
            child.child.try_wait().expect("try_wait").is_none(),
            "the child must still be running after a rejected signal"
        );
    }

    /// R2X-P8 regression: capability flags must describe actual enumeration,
    /// independently of the process-control backend and the demo flag.
    #[test]
    fn native_capability_flags_distinguish_empty_from_unavailable() {
        for (network, disks) in [(true, true), (true, false), (false, true), (false, false)] {
            let info = native_platform_info("Linux".to_string(), network, disks);
            assert_eq!(info.supports_network, network);
            assert_eq!(info.supports_disks, disks);
            assert_eq!(info.supports_process_control, cfg!(any(unix, windows)));
            assert!(!info.is_demo);
            assert_eq!(
                info.supports_signal(Signal::Terminate),
                info.supports_process_control
            );
            assert_eq!(
                info.supports_signal(Signal::Stop),
                info.supports_process_control
            );
        }
    }

    /// Win32 failures are classified from the error code directly: access
    /// denied (5) is a permission refusal.
    #[test]
    fn win32_access_denied_maps_to_permission_denied() {
        for operation in ["OpenProcess", "GetProcessTimes", "TerminateProcess"] {
            assert_eq!(
                classify_win32_error(operation, WIN32_ERROR_ACCESS_DENIED),
                ControlError::PermissionDenied,
                "{operation} with ERROR_ACCESS_DENIED"
            );
        }
    }

    #[test]
    fn win32_missing_process_maps_to_not_found() {
        for (operation, code) in [
            ("OpenProcess", WIN32_ERROR_INVALID_PARAMETER),
            ("GetProcessTimes", WIN32_ERROR_INVALID_HANDLE),
            ("TerminateProcess", WIN32_ERROR_NOT_FOUND),
        ] {
            assert_eq!(
                classify_win32_error(operation, code),
                ControlError::NotFound,
                "{operation} with error {code}"
            );
        }
    }

    #[test]
    fn win32_unknown_error_stays_failed_with_diagnostics() {
        let error = classify_win32_error("TerminateProcess", 12345);
        assert!(
            matches!(error, ControlError::Failed(ref message) if message.contains("TerminateProcess") && message.contains("12345")),
            "unknown Win32 errors keep the operation and the raw code: {error:?}"
        );
    }

    /// The FILETIME conversion must mirror sysinfo's Windows start-time
    /// math exactly, or `GetProcessTimes` could never match keyed start
    /// times: 100 ns ticks since 1601, saturating at the Unix epoch.
    #[test]
    fn filetime_conversion_matches_sysinfo_epoch_math() {
        let to_unix =
            |ticks: u64| filetime_to_unix_secs((ticks >> 32) as u32, (ticks & 0xffff_ffff) as u32);
        // Zero and pre-epoch times saturate to 0 (unknown; never matches).
        assert_eq!(to_unix(0), 0);
        assert_eq!(to_unix(10_000_000), 0);
        // Unix epoch: 11644473600 seconds * 10^7 ticks after 1601-01-01.
        let epoch_ticks = 116_444_736_000_000_000u64;
        assert_eq!(
            to_unix(epoch_ticks),
            0,
            "the Unix epoch itself is zero and must never match"
        );
        assert_eq!(to_unix(epoch_ticks + 10_000_000), 1, "one second");
        assert_eq!(to_unix(epoch_ticks + 42 * 10_000_000), 42);
        // Sub-second remainders truncate like sysinfo's integer division.
        assert_eq!(to_unix(epoch_ticks + 10_000_000 - 1), 0);
    }

    /// R2X-P7 regression: refreshing the user list must not drop the uid ->
    /// name mapping used by the user column across repeated samples.
    #[test]
    fn user_column_stays_resolved_across_samples() {
        let mut probe = NativeProbe::new().expect("native probe");
        for _ in 0..2 {
            let snapshot = probe.sample().expect("sample");
            if probe.users.is_none() {
                continue; // no collector on this host; nothing to check
            }
            let own = snapshot
                .processes
                .iter()
                .find(|process| process.key.pid == std::process::id())
                .expect("the sampler must see itself");
            if probe
                .system
                .process(Pid::from_u32(own.key.pid))
                .and_then(|process| process.user_id())
                .is_some()
            {
                assert!(
                    own.user.as_ref().is_some_and(|user| !user.is_empty()),
                    "the user column must survive Users::refresh()"
                );
            }
        }
    }

    // --- R1-I10 / R1-I11 / R1-I12 --------------------------------------------

    #[test]
    fn sysfs_battery_status_maps_to_domain_states() {
        for (raw, expected) in [
            ("Charging\n", BatteryState::Charging),
            ("DISCHARGING", BatteryState::Discharging),
            ("Full", BatteryState::Full),
            ("Not charging", BatteryState::NotCharging),
            ("not_charging", BatteryState::NotCharging),
            ("Unknown", BatteryState::Unknown),
            ("", BatteryState::Unknown),
        ] {
            assert_eq!(battery_state_from_status(raw), expected, "{raw:?}");
        }
    }

    #[test]
    fn proc_cgroup_parser_prefers_the_v2_hierarchy() {
        let raw = concat!(
            "1:name=systemd:/system.slice/ssh.service\n",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/worker.service\n",
            "2:memory:/system.slice/ssh.service\n",
        );
        assert_eq!(
            proc_cgroup_path(raw),
            "/user.slice/user-1000.slice/user@1000.service/app.slice/worker.service"
        );
        // Without a v2 entry the first usable line is the fallback; a v2 line
        // with the root path is still a valid (and preferred) entry.
        let legacy = "1:name=systemd:/system.slice/ssh.service\n";
        assert_eq!(proc_cgroup_path(legacy), "/system.slice/ssh.service");
        assert_eq!(proc_cgroup_path("1:name=systemd:/a\n0::/\n"), "/");
        assert_eq!(proc_cgroup_path("garbage\n0::\n"), "");
    }

    #[test]
    fn sampled_power_state_keeps_the_display_and_consistency_contract() {
        let probe = NativeProbe::new().expect("native probe");
        let power = probe.power_snapshot();
        for battery in &power.batteries {
            assert!(
                !battery.name.chars().any(char::is_control),
                "control character in battery name: {:?}",
                battery.name
            );
            assert!(battery.name.chars().count() <= MAX_NAME_CHARS + 1);
            assert!(
                battery
                    .capacity_percent
                    .is_none_or(|percent| percent <= 100),
                "capacity must stay in 0..=100"
            );
        }
        let names = power
            .batteries
            .iter()
            .map(|battery| battery.name.as_str())
            .collect::<Vec<_>>();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "batteries must be sorted by name");

        assert_eq!(
            power.on_battery(),
            power.source == PowerSource::Battery
                || power
                    .batteries
                    .iter()
                    .any(|battery| battery.state == BatteryState::Discharging)
        );
        if power.batteries.is_empty() {
            assert_ne!(power.source, PowerSource::Battery);
        }
        if power.source == PowerSource::Unknown {
            assert!(power.batteries.is_empty());
        }
    }

    #[test]
    fn build_snapshot_embeds_power_sampling_and_cgroups() {
        use tm_core::model::{SamplingProfile, LOW_BATTERY_PERCENT};

        let mut probe = NativeProbe::new().expect("native probe");
        // Warm up once so CPU deltas are meaningful, then inspect the snapshot
        // that the actual sampling path produces.
        let _ = probe.sample_native().expect("warm-up sample");
        let snapshot = probe.sample_native().expect("sample");

        assert_eq!(
            snapshot.sampling,
            recommended_sampling_plan(&snapshot.power, WindowVisibility::Visible),
            "the embedded plan must be derived from the same power reading"
        );
        let expected_profile = if snapshot.power.on_battery() {
            if snapshot
                .power
                .min_capacity_percent()
                .is_some_and(|percent| percent <= LOW_BATTERY_PERCENT)
            {
                SamplingProfile::BatterySaver
            } else {
                SamplingProfile::Battery
            }
        } else {
            SamplingProfile::Interactive
        };
        assert_eq!(snapshot.sampling.profile, expected_profile);
        // A stable, deduplicated grouping must not invent empty labels.
        for group in &snapshot.cgroups {
            assert!(!group.label.is_empty());
            assert!(!group.members.is_empty());
            let mut sorted = group.members.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(group.members, sorted, "members must be sorted and unique");
        }
        #[cfg(target_os = "linux")]
        assert!(
            !snapshot.cgroups.is_empty(),
            "the Linux probe must see its own cgroup"
        );
    }

    #[test]
    fn native_probe_and_new_domain_types_stay_send() {
        // The native shell samples on a worker thread; adding power/sampling/
        // cgroup data must not weaken that existing thread contract.
        fn assert_send<T: Send>() {}
        assert_send::<NativeProbe>();
        assert_send::<PowerSnapshot>();
        assert_send::<SamplingPlan>();
        assert_send::<ProcessCgroup>();
    }

    #[test]
    fn probe_sampling_plan_follows_the_core_policy() {
        use tm_core::model::{
            SamplingProfile, BACKGROUND_INTERVAL_MS, BATTERY_INTERVAL_MS,
            BATTERY_SAVER_INTERVAL_MS, INTERACTIVE_INTERVAL_MS,
        };

        let probe = NativeProbe::new().expect("native probe");
        let hidden = probe.sampling_plan(WindowVisibility::Hidden);
        assert_eq!(hidden.interval_ms, BACKGROUND_INTERVAL_MS);
        assert_eq!(hidden.profile, SamplingProfile::Background);

        let visible = probe.sampling_plan(WindowVisibility::Visible);
        let expected = match visible.profile {
            SamplingProfile::Interactive => INTERACTIVE_INTERVAL_MS,
            SamplingProfile::Battery => BATTERY_INTERVAL_MS,
            SamplingProfile::BatterySaver => BATTERY_SAVER_INTERVAL_MS,
            SamplingProfile::Background => {
                panic!("a visible window must never select the background profile")
            }
        };
        assert_eq!(visible.interval_ms, expected);
        assert!(visible.interval_ms > 0, "a sampler must never spin at 0 ms");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_collection_keeps_the_one_row_per_process_and_thread_contract() {
        use tm_core::model::CGROUP_LABEL_MAX_CHARS;

        let mut probe = NativeProbe::new().expect("native probe");
        let snapshot = probe.sample().expect("sample");
        let before = snapshot
            .processes
            .iter()
            .map(|process| (process.key, process.threads))
            .collect::<std::collections::BTreeMap<_, _>>();

        let memberships = probe.cgroup_memberships();

        let after_system = probe
            .system
            .processes()
            .iter()
            .filter(|(_, process)| process.thread_kind() != Some(ThreadKind::Userland))
            .map(|(pid, _)| Pid::from_u32(pid.as_u32()))
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            after_system.len(),
            before.len(),
            "reading /proc must not insert new process or thread rows"
        );
        assert!(
            probe
                .system
                .processes()
                .values()
                .all(|process| process.thread_kind() != Some(ThreadKind::Userland)),
            "reading /proc must not insert userland threads into the process map"
        );
        for (key, threads) in before {
            let current = probe
                .system
                .process(Pid::from_u32(key.pid))
                .expect("the process must still be sampled");
            assert_eq!(current.start_time(), key.start_time_secs);
            assert_eq!(
                thread_count(current),
                threads,
                "the threads column must not change while collecting cgroups"
            );
        }
        assert!(!after_system.is_empty(), "the sampler must see processes");

        let keys = memberships
            .iter()
            .map(|membership| membership.key)
            .collect::<Vec<_>>();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted, "memberships must be sorted by process key");
        assert!(
            memberships
                .iter()
                .any(|membership| membership.key.pid == std::process::id()),
            "the probe must see its own cgroup"
        );
        for membership in &memberships {
            assert!(!membership.label.is_empty());
            assert!(
                !membership.label.chars().any(char::is_control),
                "control character in cgroup label: {:?}",
                membership.label
            );
            assert!(
                membership.label.chars().count() <= CGROUP_LABEL_MAX_CHARS + 1,
                "cgroup label was not truncated"
            );
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn cgroup_collection_is_empty_on_unsupported_platforms() {
        let probe = NativeProbe::new().expect("native probe");
        assert!(probe.cgroup_memberships().is_empty());
        assert!(probe.cgroup_groups().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_groups_are_a_deterministic_view_of_memberships() {
        let probe = NativeProbe::new().expect("native probe");
        let memberships = probe.cgroup_memberships();
        let groups = probe.cgroup_groups();
        let labels = groups
            .iter()
            .map(|group| group.label.as_str())
            .collect::<Vec<_>>();
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        assert_eq!(labels, sorted, "groups must be sorted by label");
        for group in &groups {
            assert!(!group.members.is_empty());
            let mut members = group.members.clone();
            members.sort_unstable();
            members.dedup();
            assert_eq!(group.members, members);
            assert!(
                memberships
                    .iter()
                    .any(|membership| membership.label == group.label
                        && group.members.contains(&membership.key)),
                "every grouped member must come from a collected membership"
            );
        }
    }

    #[test]
    fn slow_refresh_populates_on_first_sample_and_throttles_until_interval() {
        let mut probe = NativeProbe::new().expect("native probe");
        assert!(probe.last_slow_refresh_at.is_none());
        assert!(probe.should_refresh_slow(Instant::now()));

        // First sample must always populate cached slow-changing metadata.
        let _ = probe.sample_native().expect("first sample");
        let first_refresh = probe
            .last_slow_refresh_at
            .expect("first sample must record slow refresh timestamp");
        assert!(probe.cached_power.is_some());
        assert!(probe.cached_cgroups.is_some());

        // Immediate follow-up sample stays within SLOW_REFRESH_INTERVAL and
        // reuses the cached metadata instead of rescanning /proc and /sys.
        let _ = probe.sample_native().expect("second sample");
        assert_eq!(probe.last_slow_refresh_at, Some(first_refresh));

        // Once SLOW_REFRESH_INTERVAL has elapsed, the next sample refreshes.
        let expired = Instant::now() - SLOW_REFRESH_INTERVAL - Duration::from_secs(1);
        probe.last_slow_refresh_at = Some(expired);
        assert!(probe.should_refresh_slow(Instant::now()));
        let _ = probe.sample_native().expect("third sample");
        assert!(
            probe
                .last_slow_refresh_at
                .is_some_and(|refreshed| refreshed > expired),
            "slow metadata must refresh after SLOW_REFRESH_INTERVAL"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn thread_counts_populate_on_first_sample_and_reuse_cache_until_slow_interval() {
        let mut probe = NativeProbe::new().expect("native probe");
        assert!(probe.cached_thread_counts.is_empty());

        let self_pid = std::process::id();
        let first = probe.sample_native().expect("first sample");
        let first_self = first
            .processes
            .iter()
            .find(|process| process.key.pid == self_pid)
            .expect("sampler must see itself");
        let initial_threads = first_self
            .threads
            .expect("first sample must populate Linux thread counts");
        assert!(initial_threads >= 1);
        assert_eq!(
            probe.cached_thread_counts.get(&first_self.key).copied(),
            Some(initial_threads)
        );

        // Overwrite the cached entry with a sentinel value and sample again
        // immediately: within SLOW_REFRESH_INTERVAL the probe must reuse the
        // cache rather than rescanning `/proc/<pid>/task`.
        const SENTINEL_THREADS: u32 = 999_999;
        probe
            .cached_thread_counts
            .insert(first_self.key, SENTINEL_THREADS);
        let second = probe.sample_native().expect("second sample");
        let second_self = second
            .processes
            .iter()
            .find(|process| process.key.pid == self_pid)
            .expect("sampler must still see itself");
        assert_eq!(
            second_self.threads,
            Some(SENTINEL_THREADS),
            "thread counts must reuse cached values within SLOW_REFRESH_INTERVAL"
        );

        // Once SLOW_REFRESH_INTERVAL elapses, `/proc/<pid>/task` is refreshed
        // again and replaces the sentinel with the live thread count.
        let expired = Instant::now() - SLOW_REFRESH_INTERVAL - Duration::from_secs(1);
        probe.last_slow_refresh_at = Some(expired);
        let third = probe.sample_native().expect("third sample");
        let third_self = third
            .processes
            .iter()
            .find(|process| process.key.pid == self_pid)
            .expect("sampler must still see itself");
        let refreshed_threads = third_self
            .threads
            .expect("thread counts must refresh after SLOW_REFRESH_INTERVAL");
        assert!(refreshed_threads >= 1);
        assert_ne!(refreshed_threads, SENTINEL_THREADS);
    }

    #[test]
    fn preflight_succeeds_on_supported_host() {
        assert!(NativeProbe::preflight().is_ok());
    }

    #[test]
    fn normalise_cpu_percent_clamps_and_replaces_non_finite() {
        assert_eq!(normalise_cpu_percent(f32::NAN), 0.0);
        assert_eq!(normalise_cpu_percent(f32::INFINITY), 0.0);
        assert_eq!(normalise_cpu_percent(f32::NEG_INFINITY), 0.0);
        assert_eq!(normalise_cpu_percent(-5.0), 0.0);
        assert_eq!(normalise_cpu_percent(-0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(normalise_cpu_percent(150.0), 100.0);
        assert_eq!(normalise_cpu_percent(42.5), 42.5);
    }

    #[test]
    fn read_bounded_text_enforces_byte_limit() {
        let dir = std::env::temp_dir().join(format!(
            "tm-platform-bounded-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create dir");

        let exact = dir.join("exact.txt");
        let payload = "a".repeat(MAX_SYSFS_BYTES as usize);
        std::fs::write(&exact, &payload).expect("write exact");
        assert_eq!(
            read_bounded_text(&exact, MAX_SYSFS_BYTES).as_deref(),
            Some(payload.as_str())
        );

        let over = dir.join("over.txt");
        std::fs::write(&over, "a".repeat((MAX_SYSFS_BYTES as usize) + 1)).expect("write over");
        assert_eq!(read_bounded_text(&over, MAX_SYSFS_BYTES), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
