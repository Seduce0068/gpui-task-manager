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
//!   forcefully and `Stop` / `Continue` return [`tm_core::port::ControlError::Unsupported`].
//!
//! The safety rules (never PID 0, never PID 1 on Unix where it is the init
//! system, never the app itself; re-check the start time immediately before
//! signalling) are applied before the platform-specific branch. PID 1 is an
//! ordinary, legitimately controllable process on Windows (R2X-P6).
//!
//! The UI never depends on this crate; it only sees [`tm_core::model`] value
//! objects. Keeping the platform code behind the [`tm_core::port::SystemProbe`] port is what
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
//! stores the PID **and** the process start time. [`NativeProbe::control`][tm_core::port::SystemProbe::control]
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

mod collector;
mod control;
mod disk;
mod gpu;
mod probe;
mod sysfs;
mod visibility;

pub use probe::NativeProbe;
pub use visibility::WindowVisibilityHandle;
