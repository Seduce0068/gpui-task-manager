//! TaskManagerApp actions: settings modal, updater, tabs, context actions and commands.

use super::input::{
    finish_settings_commit, resolve_active_modal, ActiveModal, FocusRegion, ProcessContextAction,
    TabContextAction,
};
use super::*;

impl TaskManagerApp {
    /// Whether applying `command` may scroll the selected row into view.
    ///
    /// Only commands that move the selection or replace the visible row set
    /// qualify. In particular `Command::Tick` (and every other presentation
    /// command) must never steal the scroll position: the 2s sampling tick
    /// would otherwise yank the list back to the selected row while the user
    /// is reading elsewhere. Selection loss after an ingest is handled
    /// separately in `request_sample`, which scrolls only when the selected
    /// key actually changed.
    pub(super) fn should_scroll_to_selected(command: &Command) -> bool {
        matches!(
            command,
            Command::Select(_)
                | Command::SelectRelative(_)
                | Command::ApplyFilterPreset(_)
                | Command::SetFilterText(_)
                | Command::ClearFilter
        )
    }

    /// Returns the single currently active modal overlay, if any.
    ///
    /// Both keyboard dispatch (`on_key_down`) and visual rendering (`render`)
    /// read from this single source of truth so confirmation dialogs always take
    /// precedence over the help overlay and two modals can never stack.
    pub(super) fn active_modal(&self) -> Option<ActiveModal> {
        resolve_active_modal(
            self.dashboard.pending_kill().is_some(),
            self.settings_snapshot.is_some(),
            self.show_help,
        )
    }

    /// Opens the settings modal unless a confirmation dialog is active,
    /// capturing a snapshot so live previews can be rolled back on cancel.
    pub(super) fn open_settings(&mut self, cx: &mut Context<Self>) {
        if self.dashboard.pending_kill().is_none() && self.settings_snapshot.is_none() {
            self.context_menu = None;
            self.show_help = false;
            self.settings_error = None;
            self.settings_snapshot = Some(SettingsSnapshot::capture(
                &self.dashboard,
                crate::theme::theme(),
                self.show_app_icons,
                self.group_by_type,
                self.chart_style,
            ));
            cx.notify();
        }
    }

    /// Commits the live-previewed settings to disk and closes the settings modal
    /// only if persistence succeeds. On failure, preserves the rollback snapshot
    /// and surfaces a redacted error notice inside the modal.
    pub(super) fn commit_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_snapshot.is_none() {
            return;
        }
        let save_result = self.try_save_settings();
        let _closed = finish_settings_commit(
            &mut self.settings_snapshot,
            &mut self.settings_error,
            save_result,
        );
        cx.notify();
    }

    /// Restores the pre-modal snapshot and closes the settings modal without saving.
    pub(super) fn cancel_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(snapshot) = self.settings_snapshot.take() {
            self.settings_error = None;
            let restored_theme = snapshot.apply_to_dashboard(&mut self.dashboard);
            self.show_app_icons = snapshot.show_app_icons;
            self.group_by_type = snapshot.group_by_type;
            self.chart_style = snapshot.chart_style;
            crate::theme::set_theme(restored_theme);
            if !self.dashboard.details_visible() && self.focus_region == FocusRegion::Details {
                self.focus_region = FocusRegion::Table;
            }
            cx.notify();
        }
    }

    /// Previews factory-default presentation settings inside the open modal.
    pub(super) fn reset_settings_preview(&mut self, cx: &mut Context<Self>) {
        if self.settings_snapshot.is_some() {
            self.settings_error = None;
            let defaults = SettingsSnapshot::defaults();
            let theme = defaults.apply_to_dashboard(&mut self.dashboard);
            self.show_app_icons = defaults.show_app_icons;
            self.group_by_type = defaults.group_by_type;
            self.chart_style = defaults.chart_style;
            crate::theme::set_theme(theme);
            cx.notify();
        }
    }

    pub(super) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_status,
            UpdateStatus::Checking | UpdateStatus::Installing { .. }
        ) {
            return;
        }
        self.update_status = UpdateStatus::Checking;
        cx.notify();
        let current = env!("CARGO_PKG_VERSION").to_string();
        let task = cx
            .background_executor()
            .spawn(async move { updater::check_for_update(&current) });
        cx.spawn(async move |this, cx| {
            let status = task.await;
            let _ = this.update(cx, |app, cx| {
                app.update_status = status;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn install_available_update(&mut self, cx: &mut Context<Self>) {
        let UpdateStatus::Available {
            version,
            asset_url,
            sha256,
        } = self.update_status.clone()
        else {
            return;
        };
        self.update_status = UpdateStatus::Installing {
            version: version.clone(),
        };
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { updater::install_update(&version, &asset_url, &sha256) });
        cx.spawn(async move |this, cx| {
            let status = task.await;
            let _ = this.update(cx, |app, cx| {
                app.update_status = status;
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the help overlay unless a higher-priority modal is open.
    pub(super) fn open_help(&mut self, cx: &mut Context<Self>) {
        if self.dashboard.pending_kill().is_none() && self.settings_snapshot.is_none() {
            self.context_menu = None;
            self.show_help = true;
            cx.notify();
        }
    }

    pub(super) fn dismiss_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn sync_active_tab(&mut self) {
        self.tabs.sync_active_with_filter_state(
            self.dashboard.filter_text(),
            self.dashboard.filter().is_active(),
            self.dashboard.active_filter_preset(),
            self.dashboard.sort_spec(),
            self.dashboard.tree_view(),
            self.dashboard.details_visible(),
        );
    }

    pub(super) fn apply_view_tab(&mut self, tab: &ViewTab, cx: &mut Context<Self>) {
        self.context_menu = None;
        if self.filter_editing {
            self.filter_editing = false;
            self.filter_input.unmark();
        }
        self.filter_input.clear();
        if !tab.filter.is_empty() {
            self.filter_input.replace_text(None, &tab.filter);
        }
        let commands = [
            if let Some(preset) = tab.active_preset {
                Command::ApplyFilterPreset(preset)
            } else {
                Command::SetFilterText(tab.filter.clone())
            },
            Command::SetSortSpec(tab.sort_spec),
            Command::SetTreeView(tab.tree_view),
            Command::SetDetailsVisible(tab.details_visible),
        ];
        for command in commands {
            let effects = self.dashboard.apply(command);
            self.execute_effects(effects, cx);
        }
        if !tab.details_visible && self.focus_region == FocusRegion::Details {
            self.focus_region = FocusRegion::Table;
        }
        cx.notify();
    }

    pub(super) fn select_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.sync_active_tab();
        if let Some(tab) = self.tabs.select(index).cloned() {
            self.apply_view_tab(&tab, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn add_new_tab(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        self.sync_active_tab();
        let sort_spec = self.dashboard.sort_spec();
        let tree_view = self.dashboard.tree_view();
        let details_visible = self.dashboard.details_visible();
        if let Some(tab) = self
            .tabs
            .add_new(sort_spec, tree_view, details_visible)
            .cloned()
        {
            self.apply_view_tab(&tab, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn run_tab_context_action(
        &mut self,
        index: usize,
        action: TabContextAction,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        self.sync_active_tab();
        let next_active = match action {
            TabContextAction::Duplicate => self.tabs.duplicate(index).cloned(),
            TabContextAction::Close => self.tabs.close(index).cloned(),
            TabContextAction::CloseOthers => self.tabs.close_others(index).cloned(),
            TabContextAction::CloseRight => self.tabs.close_right(index).cloned(),
        };
        if let Some(tab) = next_active {
            self.apply_view_tab(&tab, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn run_process_context_action(
        &mut self,
        key: ProcessKey,
        pid: u32,
        name: String,
        command: String,
        action: ProcessContextAction,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        match action {
            ProcessContextAction::ShowDetails => {
                self.handle_command(Command::Select(Some(key)), cx);
                if !self.dashboard.details_visible() {
                    self.handle_command(Command::SetDetailsVisible(true), cx);
                }
            }
            ProcessContextAction::CopyPid => {
                cx.write_to_clipboard(ClipboardItem::new_string(pid.to_string()));
                cx.notify();
            }
            ProcessContextAction::CopyName => {
                if !name.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(name));
                }
                cx.notify();
            }
            ProcessContextAction::CopyCommand => {
                if !command.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(command));
                }
                cx.notify();
            }
            ProcessContextAction::Terminate => {
                self.handle_command(Command::Select(Some(key)), cx);
                self.handle_command(
                    Command::RequestSignal {
                        key,
                        signal: Signal::Terminate,
                    },
                    cx,
                );
            }
            ProcessContextAction::ForceKill => {
                self.handle_command(Command::Select(Some(key)), cx);
                self.handle_command(
                    Command::RequestSignal {
                        key,
                        signal: Signal::Kill,
                    },
                    cx,
                );
            }
        }
    }

    /// Closes the help overlay.
    pub(super) fn close_help(&mut self, cx: &mut Context<Self>) {
        if self.show_help {
            self.show_help = false;
            cx.notify();
        }
    }

    pub(super) fn handle_command(&mut self, command: Command, cx: &mut Context<Self>) {
        // Suppress redundant repaints from periodic ticks while sampling is paused.
        if matches!(command, Command::Tick) && self.dashboard.paused() {
            return;
        }
        // Only presentation preferences are persisted; sampling ticks and
        // process actions must not touch the disk.
        let persist = matches!(
            &command,
            Command::SetInterval(_)
                | Command::SetSortKey(_)
                | Command::SetSortSpec(_)
                | Command::ToggleDetails
                | Command::SetDetailsVisible(_)
                | Command::ToggleTreeView
                | Command::SetTreeView(_)
        );
        let scroll_to_selection = Self::should_scroll_to_selected(&command);
        let effects = self.dashboard.apply(command);
        self.execute_effects(effects, cx);
        if scroll_to_selection {
            if let Some(position) = self.dashboard.selected_visible_index() {
                let display_index = self.display_row_index_for_visible(position);
                self.scroll_handle
                    .scroll_to_item(display_index, ScrollStrategy::Nearest);
            }
        }
        if persist {
            self.save_settings();
        }
        cx.notify();
    }

    /// Captures the current persisted presentation preferences.
    pub(super) fn current_settings(&self) -> Settings {
        build_settings(
            &self.dashboard,
            crate::theme::theme(),
            self.show_app_icons,
            self.group_by_type,
            self.chart_style,
        )
    }

    /// Persists the current presentation preferences, returning a redacted
    /// user-facing notice when the settings file cannot be written.
    pub(super) fn try_save_settings(&self) -> Result<(), &'static str> {
        let settings = self.current_settings();
        match crate::settings::save(&settings) {
            Ok(()) => {
                if crate::settings::take_save_conflict() {
                    eprintln!(
                        "gpui-task-manager: {}",
                        crate::settings::NOTICE_SAVE_CONFLICT
                    );
                }
                Ok(())
            }
            Err(error) => {
                eprintln!(
                    "gpui-task-manager: {} ({error})",
                    crate::settings::NOTICE_SAVE_FAILED
                );
                Err(crate::settings::NOTICE_SAVE_FAILED)
            }
        }
    }

    /// Persists the current presentation preferences for immediate toolbar toggles.
    pub(super) fn save_settings(&self) {
        let _ = self.try_save_settings();
    }
}

/// Builds a [`Settings`] record from the current dashboard and shell display options.
pub(super) fn build_settings(
    dashboard: &Dashboard,
    theme: tm_viewmodel::Theme,
    show_app_icons: bool,
    group_by_type: bool,
    chart_style: ChartStyle,
) -> Settings {
    Settings {
        version: crate::settings::CURRENT_VERSION,
        interval_ms: dashboard.interval().as_millis() as u64,
        sort: dashboard.sort_spec(),
        details_visible: dashboard.details_visible(),
        tree_view: dashboard.tree_view(),
        theme,
        show_app_icons,
        group_by_type,
        chart_style,
    }
}
