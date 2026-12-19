#[cfg(unix)]
use rustix::io::Errno;
#[cfg(all(unix, not(target_os = "linux")))]
use rustix::process::kill_process;
#[cfg(target_os = "linux")]
use rustix::process::{pidfd_open, pidfd_send_signal, PidfdFlags};
#[cfg(unix)]
use rustix::process::{Pid as RustixPid, Signal as RustixSignal};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tm_core::model::ProcessKey;
use tm_core::port::{ControlError, Signal};

///
/// Whether `pid` must never be signalled (R2X-P6).
///
/// PID 0 always denotes a special target (the caller's process group on Unix,
/// the System Idle pseudo-process on Windows) and the application must never
/// signal itself, so both rules apply everywhere. PID 1 is the init system only
/// on Unix; on Windows it is a normal process and must stay controllable.
/// `pid_one_is_init` carries that platform decision into this pure function so
/// both branches can be regression-tested on any host.
pub(crate) fn pid_is_protected(pid: u32, self_pid: u32, pid_one_is_init: bool) -> bool {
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
pub(crate) fn control_process(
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
pub(crate) fn control_process(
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::NativeProbe;
    #[cfg(unix)]
    use std::process::{Child, Command};
    #[cfg(unix)]
    use std::thread::sleep;
    #[cfg(unix)]
    use std::time::Duration;
    use tm_core::port::SystemProbe;

    /// Spawns a `sleep 30` child that tests may signal, and guarantees cleanup.
    #[cfg(unix)]
    pub(crate) struct ChildGuard {
        child: Child,
    }

    #[cfg(unix)]
    impl ChildGuard {
        pub(crate) fn spawn() -> Self {
            let child = Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep 30");
            Self { child }
        }

        pub(crate) fn pid(&self) -> u32 {
            self.child.id()
        }

        pub(crate) fn wait_for_exit(&mut self, timeout: Duration) -> bool {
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
    pub(crate) fn wait_for_process(probe: &mut NativeProbe, pid: u32) -> ProcessKey {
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
}
