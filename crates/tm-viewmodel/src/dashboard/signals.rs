use tm_core::{ProcessKey, Signal};

use crate::{signal_confirmation_note, Dashboard, Effect, PendingKill};

impl Dashboard {
    /// Returns `true` for processes the UI must never signal.
    ///
    /// PID 0 is always a special target and the app never signals itself. PID 1
    /// is protected only on Unix-like backends, matching the native probe's
    /// `pid_one_is_init` rule: on Windows PID 1 is an ordinary process
    /// (R2-PLATFORM-03).
    pub fn is_protected(&self, key: ProcessKey) -> bool {
        if key.pid == 0 || (key.pid == 1 && pid_one_is_init_on(&self.platform.os)) {
            return true;
        }
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.self_pid)
            .is_some_and(|self_pid| self_pid == key.pid)
    }

    pub(super) fn request_signal(&mut self, key: ProcessKey, signal: Signal) {
        if !self.platform.supports_process_control {
            self.set_status("この環境ではプロセス操作は無効です（読み取り専用）", true);
            return;
        }
        // UI buttons already hide unsupported signals; reject them here too so
        // a direct Command cannot bypass the per-signal capability gate.
        if !self.platform.supports_signal(signal) {
            self.set_status("この環境ではこのシグナルは使用できません", true);
            return;
        }
        let Some(process) = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.process(key))
        else {
            self.set_status("対象のプロセスは既に終了しています", true);
            return;
        };
        if self.is_protected(key) {
            self.set_status(
                "PID 0・PID 1 と自分自身は操作できません（安全のため保護されています）",
                true,
            );
            return;
        }
        // Never silently replace an unanswered confirmation with a different
        // target/signal: the dialog the user is looking at would change under
        // them (R2-F02).
        if self.pending_kill.is_some() {
            self.set_status(
                "確認待ちの操作があります。先に確定またはキャンセルしてください",
                false,
            );
            return;
        }
        let confirmation_note = signal_confirmation_note(signal);
        self.pending_kill = Some(PendingKill {
            key,
            name: process.name.clone(),
            command: process.command.clone(),
            user: process.user.clone(),
            signal,
            confirmation_note,
        });
        // Surface the signal-specific warning in the status bar too. It stays
        // transient, so the next successfully ingested snapshot clears it just
        // like any other notice (R3-U05).
        self.set_status(confirmation_note, false);
    }

    pub(super) fn confirm_kill(&mut self) -> Vec<Effect> {
        // A paused dashboard shows stale data: the process may have exited and
        // its PID been reused without our knowledge. Never signal from a stale
        // confirmation (R2-F01).
        if self.paused {
            self.pending_kill = None;
            self.set_status(
                "更新が一時停止中のため操作できません。再開してからやり直してください",
                true,
            );
            return Vec::new();
        }
        let Some(pending) = self.pending_kill.take() else {
            return Vec::new();
        };
        let still_running = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.process(pending.key))
            .is_some();
        if !still_running {
            self.set_status(
                "対象のプロセスは既に終了しています（PID 再利用を検出）",
                true,
            );
            return Vec::new();
        }
        vec![Effect::Signal {
            key: pending.key,
            signal: pending.signal,
        }]
    }
}

/// Whether PID 1 denotes the init system on this backend (R2-PLATFORM-03).
///
/// Mirrors `tm-platform`'s `pid_one_is_init` decision. The platform label comes
/// from `System::long_os_version()` (for example "Windows 11 Pro"), so the same
/// case-insensitive Windows detection used by `Signal::supported_on_native_os`
/// is applied here; every other backend keeps the conservative init rule.
fn pid_one_is_init_on(os: &str) -> bool {
    !os.to_ascii_lowercase().contains("windows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::tests::{dashboard, firefox_key, ingest_ticks};
    use crate::{Command, DEFAULT_REFRESH_INTERVAL};
    use tm_core::demo::demo_snapshot;
    use tm_core::PlatformInfo;

    #[test]
    fn kill_flow_requires_confirmation_and_is_protected() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        assert!(dashboard
            .apply(Command::RequestSignal {
                key: firefox_key(),
                signal: Signal::Terminate,
            })
            .is_empty());
        assert_eq!(
            dashboard.pending_kill().expect("pending").key,
            firefox_key()
        );
        assert_eq!(
            dashboard.apply(Command::ConfirmKill),
            vec![Effect::Signal {
                key: firefox_key(),
                signal: Signal::Terminate
            }]
        );
        assert!(dashboard.pending_kill().is_none());

        // PID 1 is protected.
        dashboard.apply(Command::RequestSignal {
            key: ProcessKey::new(1, 0),
            signal: Signal::Terminate,
        });
        assert!(dashboard.pending_kill().is_none());
        assert!(dashboard.status().expect("status").is_error);

        // PID 0 is protected too, and the refusal message names it explicitly.
        let mut with_pid_zero = demo_snapshot(1);
        with_pid_zero.processes.push(tm_core::ProcessSnapshot {
            key: ProcessKey::new(0, 0),
            name: "pid-zero".to_string(),
            ..tm_core::ProcessSnapshot::default()
        });
        dashboard.ingest(with_pid_zero);
        dashboard.apply(Command::RequestSignal {
            key: ProcessKey::new(0, 0),
            signal: Signal::Terminate,
        });
        assert!(dashboard.pending_kill().is_none());
        let status = dashboard.status().expect("status");
        assert!(status.is_error);
        assert!(status.text.contains("PID 0"), "{}", status.text);

        // The app itself is protected.
        let self_key = dashboard
            .snapshot()
            .expect("snapshot")
            .processes
            .iter()
            .find(|process| process.key.pid == 4_242)
            .expect("demo self process")
            .key;
        dashboard.apply(Command::RequestSignal {
            key: self_key,
            signal: Signal::Terminate,
        });
        assert!(dashboard.pending_kill().is_none());
    }

    /// R2-PLATFORM-03: PID 1 is init on Unix-like backends, an ordinary process
    /// on Windows. The view-model must not be stricter than the native probe.
    #[test]
    fn pid_protection_matches_the_platform_pid_one_rule() {
        let mut linux = Dashboard::new(PlatformInfo::native("Linux"), DEFAULT_REFRESH_INTERVAL);
        linux.ingest(demo_snapshot(0));
        assert!(linux.is_protected(ProcessKey::new(0, 0)));
        assert!(linux.is_protected(ProcessKey::new(1, 0)));
        assert!(!linux.is_protected(firefox_key()));

        let mut windows = Dashboard::new(
            PlatformInfo::native("Windows 11 Pro"),
            DEFAULT_REFRESH_INTERVAL,
        );
        windows.ingest(demo_snapshot(0));
        assert!(windows.is_protected(ProcessKey::new(0, 0)));
        assert!(
            !windows.is_protected(ProcessKey::new(1, 0)),
            "Windows PID 1 is not init and must stay controllable"
        );
        assert!(!windows.is_protected(firefox_key()));

        // Case-insensitive detection, matching Signal::supported_on_native_os.
        let windows_lower = Dashboard::new(
            PlatformInfo::native("windows server"),
            DEFAULT_REFRESH_INTERVAL,
        );
        assert!(!windows_lower.is_protected(ProcessKey::new(1, 0)));

        // The app itself stays protected on every backend.
        let self_pid = linux.snapshot().unwrap().self_pid.unwrap();
        assert!(linux.is_protected(ProcessKey::new(self_pid, 0)));
        assert!(windows.is_protected(ProcessKey::new(self_pid, 0)));
    }

    #[test]
    fn pending_kill_is_not_overwritten_or_confirmed_while_paused() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        let code_key = dashboard
            .snapshot
            .as_ref()
            .unwrap()
            .processes
            .iter()
            .find(|process| process.name == "code")
            .unwrap()
            .key;

        dashboard.apply(Command::RequestSignal {
            key: firefox_key(),
            signal: Signal::Terminate,
        });
        assert_eq!(
            dashboard.pending_kill().expect("first pending").key,
            firefox_key()
        );
        // A second request must not swap the target under the open dialog.
        dashboard.apply(Command::RequestSignal {
            key: code_key,
            signal: Signal::Kill,
        });
        assert_eq!(
            dashboard.pending_kill().expect("still first").key,
            firefox_key()
        );

        // Pausing then confirming must not emit a signal from stale data.
        dashboard.apply(Command::SetPaused(true));
        assert!(dashboard.apply(Command::ConfirmKill).is_empty());
        assert!(dashboard.pending_kill().is_none());
        assert!(dashboard.status().expect("status").is_error);
    }

    #[test]
    fn read_only_backend_rejects_kill() {
        let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::RequestSignal {
            key: firefox_key(),
            signal: Signal::Terminate,
        });
        assert!(dashboard.pending_kill().is_none());
        assert!(dashboard.status().expect("status").is_error);
    }

    #[test]
    fn confirm_after_disappearance_emits_nothing() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::RequestSignal {
            key: firefox_key(),
            signal: Signal::Terminate,
        });
        let mut next = demo_snapshot(1);
        next.processes
            .retain(|process| process.key != firefox_key());
        dashboard.ingest(next);
        assert!(dashboard.apply(Command::ConfirmKill).is_empty());
        assert!(dashboard.status().expect("status").is_error);
    }

    #[test]
    fn pending_kill_captures_the_process_identity() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::RequestSignal {
            key: firefox_key(),
            signal: Signal::Terminate,
        });
        let pending = dashboard.pending_kill().expect("pending signal");
        assert_eq!(pending.name, "firefox");
        assert!(pending.command.contains("firefox"));
        assert_eq!(pending.user.as_deref(), Some("user"));
    }

    #[test]
    fn pending_kill_carries_the_signal_specific_note() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::RequestSignal {
            key: firefox_key(),
            signal: Signal::Stop,
        });

        let pending = dashboard.pending_kill().expect("pending signal");
        assert_eq!(pending.signal, Signal::Stop);
        assert_eq!(
            pending.confirmation_note,
            signal_confirmation_note(Signal::Stop)
        );
        assert!(pending.confirmation_note.contains("元に戻せます"));

        // The same note is visible in the status bar as a transient message,
        // and the usual ingest contract still clears it on the next sample.
        let status = dashboard.status().expect("status");
        assert!(!status.is_error);
        assert!(
            status.text.ends_with(pending.confirmation_note),
            "{}",
            status.text
        );
        dashboard.ingest(demo_snapshot(1));
        assert!(dashboard.status().is_none());
    }

    #[test]
    fn confirmation_preserves_the_requested_signal() {
        let mut dashboard = dashboard();
        ingest_ticks(&mut dashboard, 1);
        dashboard.apply(Command::RequestSignal {
            key: firefox_key(),
            signal: Signal::Kill,
        });
        assert_eq!(
            dashboard.apply(Command::ConfirmKill),
            vec![Effect::Signal {
                key: firefox_key(),
                signal: Signal::Kill
            }]
        );
    }
}
