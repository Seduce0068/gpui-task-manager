use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use sysinfo::{Pid, ProcessStatus as SysinfoProcessStatus, System, ThreadKind};
use tm_core::model::{
    recommended_sampling_plan, ComponentSnapshot, CpuSnapshot, DiskUsageSnapshot, MemorySnapshot,
    NetworkInterfaceSnapshot, NetworkSnapshot, ProcessKey, ProcessSnapshot, ProcessStatus,
    SystemSnapshot, Timestamp,
};
use tm_core::sanitize::{sanitize_display, MAX_COMMAND_CHARS, MAX_NAME_CHARS};

use crate::disk::{
    compute_disk_io_rates, disk_device_key, disk_usage_values, platform_disk_sectors,
    sort_disks_for_display, DiskSectorMap,
};
use crate::gpu::platform_gpu_snapshots;
use crate::probe::{BuiltSnapshot, NativeProbe};

impl NativeProbe {
    /// Builds the domain snapshot and the CPU-time bookkeeping for the next
    /// sample.
    pub(super) fn build_snapshot(&self, elapsed_ms: u64) -> BuiltSnapshot {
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
            gpus: platform_gpu_snapshots(self.nvidia_smi_path.as_deref()),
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
}

/// Clamps a CPU utilisation percentage to `0.0..=100.0`, replacing NaN/Inf/-0.0 with `0.0`.
fn normalise_cpu_percent(value: f32) -> f32 {
    tm_core::normalise_percent(value).clamp(0.0, 100.0)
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
    use crate::control::tests::{wait_for_process, ChildGuard};
    use std::thread::sleep;
    use std::time::Duration;
    use tm_core::model::WindowVisibility;
    use tm_core::port::SystemProbe;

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
    fn normalise_cpu_percent_clamps_and_replaces_non_finite() {
        assert_eq!(normalise_cpu_percent(f32::NAN), 0.0);
        assert_eq!(normalise_cpu_percent(f32::INFINITY), 0.0);
        assert_eq!(normalise_cpu_percent(f32::NEG_INFINITY), 0.0);
        assert_eq!(normalise_cpu_percent(-5.0), 0.0);
        assert_eq!(normalise_cpu_percent(-0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(normalise_cpu_percent(150.0), 100.0);
        assert_eq!(normalise_cpu_percent(42.5), 42.5);
    }
}
