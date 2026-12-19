use std::collections::HashMap;

use tm_core::model::DiskUsageSnapshot;

#[cfg(target_os = "linux")]
use crate::sysfs::{read_bounded_text, MAX_PROC_DISKSTATS_BYTES};

pub(crate) type DiskSectorMap = HashMap<String, (u64, u64)>;

const DISKSTATS_SECTOR_BYTES: u128 = 512;

/// Parses `/proc/diskstats` into a map of `device_name -> (sectors_read, sectors_written)`.
#[cfg(any(target_os = "linux", test))]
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
pub(crate) fn compute_disk_io_rates(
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
pub(crate) fn disk_device_key(raw_device: &str) -> Option<String> {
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
pub(crate) fn platform_disk_sectors() -> HashMap<String, (u64, u64)> {
    match read_bounded_text(
        std::path::Path::new("/proc/diskstats"),
        MAX_PROC_DISKSTATS_BYTES,
    ) {
        Some(content) => parse_proc_diskstats(&content),
        None => HashMap::new(),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn platform_disk_sectors() -> HashMap<String, (u64, u64)> {
    HashMap::new()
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
pub(crate) fn disk_usage_values(total_space: u64, available_space: u64) -> (u64, u64) {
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
pub(crate) fn sort_disks_for_display(disks: &mut [DiskUsageSnapshot]) {
    disks.sort_by(|left, right| {
        right
            .total_bytes
            .cmp(&left.total_bytes)
            .then_with(|| left.mount_point.cmp(&right.mount_point))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NativeProbe;
    use tm_core::port::SystemProbe;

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
}
