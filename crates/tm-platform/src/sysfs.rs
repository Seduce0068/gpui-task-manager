#[cfg(not(target_os = "linux"))]
use sysinfo::System;
#[cfg(target_os = "linux")]
use sysinfo::{System, ThreadKind};
#[cfg(any(target_os = "linux", test))]
use tm_core::model::BatteryState;
#[cfg(target_os = "linux")]
use tm_core::model::{cgroup_label, BatterySnapshot, PowerSource, ProcessKey};
use tm_core::model::{PowerSnapshot, ProcessCgroup};
#[cfg(target_os = "linux")]
use tm_core::sanitize::sanitize_display;
#[cfg(any(target_os = "linux", test))]
use tm_core::sanitize::MAX_NAME_CHARS;

#[cfg(any(target_os = "linux", test))]
const MAX_SYSFS_BYTES: u64 = 4 * 1024;
#[cfg(target_os = "linux")]
const MAX_PROC_CGROUP_BYTES: u64 = 64 * 1024;
#[cfg(target_os = "linux")]
pub(crate) const MAX_PROC_DISKSTATS_BYTES: u64 = 1024 * 1024;

/// Reads at most `max_bytes` UTF-8 bytes from a `/proc` or `/sys` file.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn read_bounded_text(path: &std::path::Path, max_bytes: u64) -> Option<String> {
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
pub(crate) fn platform_power_snapshot() -> PowerSnapshot {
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
pub(crate) fn platform_power_snapshot() -> PowerSnapshot {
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
pub(crate) fn platform_cgroup_memberships(system: &System) -> Vec<ProcessCgroup> {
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
pub(crate) fn platform_cgroup_memberships(_system: &System) -> Vec<ProcessCgroup> {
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
        let Some((hierarchy, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((controllers, path)) = rest.split_once(':') else {
            continue;
        };
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        if hierarchy == "0" && controllers.is_empty() {
            return path;
        }
        if fallback.is_empty() {
            fallback = path;
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::probe::thread_count;
    use crate::NativeProbe;
    use std::time::{SystemTime, UNIX_EPOCH};
    #[cfg(target_os = "linux")]
    use sysinfo::Pid;
    use tm_core::model::PowerSource;
    #[cfg(target_os = "linux")]
    use tm_core::port::SystemProbe;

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
        // cgroup v2 paths may legitimately contain ':' characters; only the
        // first two field separators delimit hierarchy and controllers.
        assert_eq!(
            proc_cgroup_path("0::/user.slice/foo:bar.scope\n"),
            "/user.slice/foo:bar.scope"
        );
        assert_eq!(
            proc_cgroup_path("1:name=systemd:/system.slice/a:b.service\n"),
            "/system.slice/a:b.service"
        );
        assert_eq!(
            proc_cgroup_path("2:memory:/legacy:path\n0::/v2:with:colon\n"),
            "/v2:with:colon"
        );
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
