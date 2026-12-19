use std::time::Duration;

use tm_core::{ProcessKey, Signal, SortKey, SortSpec, WindowVisibility};

use crate::FilterPresetId;

/// Text marker prepended to informational status messages (R3-U04).
///
/// The status bar is colour-coded in both shells; the marker keeps the
/// severity readable in monochrome and for colour-vision-deficient users.
pub const STATUS_PREFIX_INFO: &str = "[情報]";
/// Text marker prepended to error status messages (R3-U04).
pub const STATUS_PREFIX_ERROR: &str = "[エラー]";

/// A user intention produced by the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// The refresh timer fired.
    Tick,
    /// Select a process (or clear the selection with `None`).
    Select(Option<ProcessKey>),
    /// Move the selection by `delta` rows in the visible table.
    SelectRelative(i32),
    /// Sort by a column; clicking the active column flips the direction.
    SetSortKey(SortKey),
    /// Set an exact sort spec (used when restoring persisted settings).
    SetSortSpec(SortSpec),
    /// Apply a built-in named filter preset (R1-I06).
    ApplyFilterPreset(FilterPresetId),
    /// Replace the free-text filter.
    SetFilterText(String),
    /// Clear every filter field.
    ClearFilter,
    /// Set the minimum virtual memory in bytes (`None` clears the threshold).
    SetMinVirtualMemoryBytes(Option<u64>),
    /// Change the refresh interval (clamped to the supported range).
    SetInterval(Duration),
    /// Records the window's visibility as presentation-only state.
    ///
    /// Effect-free and never persisted. The shell is responsible for also
    /// applying the same value to the native probe (R2-PLATFORM-02); this
    /// command does not emit an Effect, so the sampling plan embedded in a
    /// snapshot follows the probe's own state.
    SetWindowVisibility(WindowVisibility),
    /// Pause or resume sampling.
    SetPaused(bool),
    /// Show or hide the details panel.
    ToggleDetails,
    /// Set the details panel visibility explicitly (used when restoring settings).
    SetDetailsVisible(bool),
    /// Show or hide the process tree view.
    ToggleTreeView,
    /// Set the process tree view explicitly (used when restoring settings).
    SetTreeView(bool),
    /// Toggle collapse/expand state for a process node in tree view.
    ToggleTreeNode(ProcessKey),
    /// Open the confirmation dialog for a signal.
    RequestSignal {
        /// Target process.
        key: ProcessKey,
        /// Signal to send after confirmation.
        signal: Signal,
    },
    /// Confirm the pending signal.
    ConfirmKill,
    /// Dismiss the pending signal.
    CancelKill,
}

impl Command {
    /// Whether applying this command can never produce an [`Effect`] (R2-C01/C02).
    ///
    /// An effect-free command only mutates presentation state, so a caller that
    /// restores or applies it may rely on [`crate::Dashboard::apply`] returning an empty
    /// vector. This is a `const`, allocation-free classification of the command
    /// itself: it holds in every dashboard state. The settings-restore commands
    /// are all effect-free. The remaining commands ([`Command::Tick`],
    /// [`Command::SetPaused`] on resume, and [`Command::ConfirmKill`]) emit an
    /// effect only in certain states, so their result must always be executed
    /// by the shell.
    pub const fn is_effect_free(&self) -> bool {
        matches!(
            self,
            Self::Select(_)
                | Self::SelectRelative(_)
                | Self::SetSortKey(_)
                | Self::SetSortSpec(_)
                | Self::ApplyFilterPreset(_)
                | Self::SetFilterText(_)
                | Self::ClearFilter
                | Self::SetMinVirtualMemoryBytes(_)
                | Self::SetInterval(_)
                | Self::SetWindowVisibility(_)
                | Self::ToggleDetails
                | Self::SetDetailsVisible(_)
                | Self::ToggleTreeView
                | Self::SetTreeView(_)
                | Self::ToggleTreeNode(_)
                | Self::RequestSignal { .. }
                | Self::CancelKill
        )
    }
}

/// Side effect the shell must perform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Ask the probe for a fresh snapshot.
    SampleNow,
    /// Send a signal to a process after the user confirmed it.
    Signal {
        /// Process identity, including the start time used to detect PID reuse.
        key: ProcessKey,
        /// Signal to send.
        signal: Signal,
    },
}

/// Signal waiting for user confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingKill {
    /// Target process.
    pub key: ProcessKey,
    /// Display name captured when the dialog opened.
    pub name: String,
    /// Command line captured when the dialog opened (already sanitised by the
    /// platform adapter). Shown in the confirmation dialog so the user can
    /// verify the target before sending a signal.
    pub command: String,
    /// Owning user, when known.
    pub user: Option<String>,
    /// Signal that will be sent on confirmation.
    pub signal: Signal,
    /// Signal-specific explanation shown while the dialog is open (R3-U03).
    ///
    /// Stop / Continue are reversible; Kill is not. The native shell should
    /// render this instead of a single "cannot be undone" line so the dialog
    /// never misleads the user about the chosen signal.
    pub confirmation_note: &'static str,
}

/// Transient message shown in the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusMessage {
    /// Message text.
    pub text: String,
    /// `true` for errors and rejections.
    pub is_error: bool,
    /// `true` for startup/configuration notices that must survive the next
    /// successful sample (R3-U05).
    pub persistent: bool,
}

impl StatusMessage {
    pub(crate) fn info(text: impl Into<String>) -> Self {
        Self {
            text: format!("{STATUS_PREFIX_INFO} {}", text.into()),
            is_error: false,
            persistent: false,
        }
    }

    pub(crate) fn error(text: impl Into<String>) -> Self {
        Self {
            text: format!("{STATUS_PREFIX_ERROR} {}", text.into()),
            is_error: true,
            persistent: false,
        }
    }

    pub(crate) fn persistent_error(text: impl Into<String>) -> Self {
        Self {
            text: format!("{STATUS_PREFIX_ERROR} {}", text.into()),
            is_error: true,
            persistent: true,
        }
    }
}

/// Explains what the confirmed signal actually does (R3-U03).
///
/// Kept next to the state machine, not in a shell, so the native and browser
/// dialogs show the same wording. Only `Kill` is irreversible; `Stop` and
/// `Continue` can be undone, and `Terminate` gives the process a chance to
/// clean up. Returning `&'static str` keeps this allocation-free and usable
/// from `const` contexts.
pub const fn signal_confirmation_note(signal: Signal) -> &'static str {
    match signal {
        Signal::Terminate => {
            "終了 (SIGTERM) はプロセスに終了を通知します。保存していない作業は失われる可能性があります。"
        }
        Signal::Kill => "強制終了 (SIGKILL) はプロセスを即座に終了させます。この操作は取り消せません。",
        Signal::Stop => "一時停止 (SIGSTOP) はプロセスを停止します。再開 (SIGCONT) で元に戻せます。",
        Signal::Continue => "再開 (SIGCONT) は停止中のプロセスを再開します。",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::tests::{dashboard, firefox_key, ingest_ticks};
    use crate::DEFAULT_REFRESH_INTERVAL;
    use tm_core::SortDirection;

    #[test]
    fn status_text_identifies_severity_without_colour() {
        let mut dashboard = dashboard();
        dashboard.set_status("情報のみ", false);
        let info = dashboard.status().expect("info status");
        assert!(!info.is_error);
        assert!(!info.persistent);
        assert!(info.text.starts_with(STATUS_PREFIX_INFO), "{}", info.text);
        assert!(info.text.ends_with("情報のみ"), "{}", info.text);

        dashboard.set_status("失敗しました", true);
        let error = dashboard.status().expect("error status");
        assert!(error.is_error);
        assert!(!error.persistent);
        assert!(
            error.text.starts_with(STATUS_PREFIX_ERROR),
            "{}",
            error.text
        );
        assert!(error.text.ends_with("失敗しました"), "{}", error.text);

        dashboard.set_persistent_status("起動時の警告");
        let persistent = dashboard.status().expect("persistent status");
        assert!(persistent.is_error);
        assert!(persistent.persistent);
        assert!(
            persistent.text.starts_with(STATUS_PREFIX_ERROR),
            "{}",
            persistent.text
        );
    }

    #[test]
    fn settings_restore_commands_emit_no_effects() {
        // The native shell checks this contract when restoring settings; keep
        // it pinned here so a future effect cannot be silently dropped (R2-C01).
        let mut dashboard = dashboard();
        for command in [
            Command::SetInterval(Duration::from_millis(1_500)),
            Command::SetWindowVisibility(WindowVisibility::Hidden),
            Command::SetSortSpec(SortSpec {
                key: SortKey::Name,
                direction: SortDirection::Ascending,
            }),
            Command::SetDetailsVisible(false),
            Command::SetTreeView(true),
        ] {
            assert!(
                command.is_effect_free(),
                "{command:?} is a settings-restore command and must be effect-free"
            );
            assert!(
                dashboard.apply(command).is_empty(),
                "settings restore must not emit effects (R2-C01)"
            );
        }
    }

    #[test]
    fn effect_free_commands_return_no_effects_in_every_state() {
        // Effect-free commands only mutate presentation state. Their empty
        // return is the "empty" precondition every display-only caller relies
        // on; pin it on a fresh dashboard, with a snapshot, and while paused.
        let commands = [
            Command::Select(None),
            Command::SelectRelative(1),
            Command::SetSortKey(SortKey::Pid),
            Command::SetSortSpec(SortSpec::default()),
            Command::ApplyFilterPreset(FilterPresetId::All),
            Command::SetFilterText("firefox".to_string()),
            Command::ClearFilter,
            Command::SetMinVirtualMemoryBytes(Some(1)),
            Command::SetInterval(DEFAULT_REFRESH_INTERVAL),
            Command::ToggleDetails,
            Command::SetDetailsVisible(true),
            Command::ToggleTreeView,
            Command::SetTreeView(false),
            Command::ToggleTreeNode(firefox_key()),
            Command::RequestSignal {
                key: firefox_key(),
                signal: Signal::Terminate,
            },
            Command::CancelKill,
        ];

        for command in commands {
            assert!(
                command.is_effect_free(),
                "{command:?} must be classified effect-free"
            );

            let mut fresh = dashboard();
            assert!(
                fresh.apply(command.clone()).is_empty(),
                "{command:?} on an empty dashboard"
            );

            let mut loaded = dashboard();
            ingest_ticks(&mut loaded, 1);
            assert!(
                loaded.apply(command.clone()).is_empty(),
                "{command:?} with a snapshot"
            );

            loaded.apply(Command::SetPaused(true));
            assert!(
                loaded.apply(command.clone()).is_empty(),
                "{command:?} while paused"
            );
        }
    }

    #[test]
    fn stateful_commands_are_not_effect_free_and_do_emit() {
        // The three commands whose effects depend on state must never be
        // classified as effect-free, otherwise a caller could drop their result.
        for command in [
            Command::Tick,
            Command::SetPaused(false),
            Command::ConfirmKill,
        ] {
            assert!(!command.is_effect_free(), "{command:?} may emit an effect");
        }

        let mut dashboard = dashboard();
        assert_eq!(dashboard.apply(Command::Tick), vec![Effect::SampleNow]);
        dashboard.apply(Command::SetPaused(true));
        assert_eq!(
            dashboard.apply(Command::SetPaused(false)),
            vec![Effect::SampleNow]
        );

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

    #[test]
    fn signal_confirmation_notes_are_distinct_and_state_reversibility() {
        let terminate = signal_confirmation_note(Signal::Terminate);
        let kill = signal_confirmation_note(Signal::Kill);
        let stop = signal_confirmation_note(Signal::Stop);
        let resume = signal_confirmation_note(Signal::Continue);

        assert!(terminate.contains("SIGTERM"));
        assert!(kill.contains("SIGKILL"));
        assert!(stop.contains("SIGSTOP"));
        assert!(resume.contains("SIGCONT"));
        // Only the destructive signal must claim the action cannot be undone.
        assert!(kill.contains("取り消せません"));
        for note in [terminate, stop, resume] {
            assert!(!note.contains("取り消せません"), "{note}");
        }
        assert!(stop.contains("元に戻せます"));

        let notes = [terminate, kill, stop, resume];
        for (index, note) in notes.iter().enumerate() {
            assert!(!note.is_empty());
            assert!(notes[index + 1..].iter().all(|other| other != note));
        }
    }
}
