use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use sysinfo::ThreadKind;
use sysinfo::{
    Components, CpuRefreshKind, Disks, MemoryRefreshKind, Networks, ProcessRefreshKind,
    ProcessesToUpdate, RefreshKind, System, UpdateKind, Users,
};
use tm_core::model::{
    group_by_cgroup, recommended_sampling_plan, CgroupGroup, GpuSnapshot, PowerSnapshot,
    ProcessCgroup, ProcessKey, SamplingPlan, SystemSnapshot, WindowVisibility,
};
use tm_core::port::{ControlError, PlatformInfo, ProbeError, Signal, SystemProbe};
use tm_core::sanitize::{sanitize_display, MAX_NAME_CHARS};

use crate::collector::{CollectorAvailability, RetryableCollector};
use crate::control::{control_process, pid_is_protected};
use crate::disk::DiskSectorMap;
use crate::gpu::{detect_nvidia_smi, platform_gpu_snapshots};
use crate::sysfs::{platform_cgroup_memberships, platform_power_snapshot};
use crate::visibility::{
    decode_window_visibility, encode_window_visibility, WindowVisibilityHandle,
};

mod snapshot;

/// Interval for refreshing slow-changing platform metadata (disks, users,
/// power state, per-process cgroups, and Linux thread counts).
///
/// The first sample always refreshes immediately; subsequent samples reuse the
/// cached values until this interval elapses, avoiding per-second `/proc` and
/// `/sys` scans across every process.
const SLOW_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct BuiltSnapshot {
    pub(super) snapshot: SystemSnapshot,
    pub(super) next_cpu_ms: HashMap<ProcessKey, u64>,
    pub(super) next_disk_sectors: DiskSectorMap,
}

/// Native [`SystemProbe`] backed by `sysinfo` and `rustix`.
///
/// The probe keeps one `sysinfo::System` alive across samples: `sysinfo` derives
/// CPU percentages from the difference between two refreshes, so reusing the
/// handle is required for correct values.
pub struct NativeProbe {
    pub(crate) system: System,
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
    /// Resolved `nvidia-smi` executable path when present at startup, avoiding
    /// repeated PATH scans on systems without NVIDIA drivers.
    nvidia_smi_path: Option<PathBuf>,
    /// Cached GPU readings refreshed on [`SLOW_REFRESH_INTERVAL`] so invoking
    /// `nvidia-smi` never adds ~50ms overhead to every fast tick.
    cached_gpus: Vec<GpuSnapshot>,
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
            nvidia_smi_path: detect_nvidia_smi(),
            cached_gpus: Vec::new(),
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
            self.cached_gpus = platform_gpu_snapshots(self.nvidia_smi_path.as_deref());
            self.last_slow_refresh_at = Some(now);
        }
    }

    /// Reads the machine's battery and power state (R1-I10).
    ///
    /// The pinned `sysinfo` 0.40.3 has no battery API, so Linux reads sysfs
    /// directly with `std::fs` (read-only, no new dependency and no `unsafe`).
    /// On every other target the result is [`tm_core::model::PowerSource::Unknown`] with no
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

///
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
pub(super) fn process_refresh_kind() -> ProcessRefreshKind {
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
pub(super) fn refresh_thread_counts(system: &mut System) {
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
pub(crate) fn thread_count(process: &sysinfo::Process) -> Option<u32> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::CollectorRetry;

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
}
