//! Filter editing, IME integration and keyboard dispatch for the native shell.

use super::*;

impl TaskManagerApp {
    /// 絞り込み編集を開始する。現在の確定文字列を入力欄へ引き継ぐ。
    pub(super) fn begin_filter_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.filter_editing {
            self.filter_input.clear();
            let current = self.dashboard.filter_text().to_string();
            if !current.is_empty() {
                self.filter_input.replace_text(None, &current);
            }
            self.filter_editing = true;
        }
        self.focus_region = FocusRegion::Filter;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 絞り込み編集を終了する。確定文字列は Dashboard に残したままにする。
    pub(super) fn end_filter_editing(&mut self, cx: &mut Context<Self>) {
        self.filter_editing = false;
        if self.focus_region == FocusRegion::Filter {
            self.focus_region = FocusRegion::Table;
        }
        self.filter_input.unmark();
        cx.notify();
    }

    /// 絞り込み欄を空にして、一覧の絞り込みも解除する。
    pub(super) fn clear_filter(&mut self, cx: &mut Context<Self>) {
        self.filter_input.clear();
        self.handle_command(Command::ClearFilter, cx);
    }

    /// [`EntityInputHandler`] からの編集結果を表示と Dashboard に反映する。
    ///
    /// IME 変換中（[`EditOutcome::Composing`]）は表示だけ更新し、確定文字列を
    /// フィルタへ渡さない。確定・削除・貼り付けのときだけ
    /// [`Command::SetFilterText`] / [`Command::ClearFilter`] を発行する。
    pub(super) fn apply_input_outcome(&mut self, outcome: EditOutcome, cx: &mut Context<Self>) {
        if outcome == EditOutcome::Committed {
            let committed = self.filter_input.committed_text();
            let command = if committed.is_empty() {
                Command::ClearFilter
            } else {
                Command::SetFilterText(committed)
            };
            self.handle_command(command, cx);
        } else if outcome == EditOutcome::Composing {
            cx.notify();
        }
    }

    /// デバッグ専用: 実 IME を注入できない環境で composition の表示と確定反映を
    /// 確認するためのフック。`TM_DEBUG_IME=1` のときだけ動き、通常起動では無効。
    ///
    /// 実際のプラットフォーム IME 経路（Wayland text-input-v3 / X11 XIM）は
    /// 迂回し、[`FilterInput`] の状態遷移と Dashboard 反映だけを再現する。
    pub(super) fn spawn_ime_debug_hook(&self, cx: &mut Context<Self>) {
        if std::env::var("TM_DEBUG_IME").as_deref() != Ok("1") {
            return;
        }
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            // (表示テキスト, 待ち時間 ms)。3 ステップ目で確定する。
            let steps = [("にほんご", 2_500u64), ("日本語", 4_000), ("", 4_000)];
            for (text, delay) in steps {
                background.timer(Duration::from_millis(delay)).await;
                let alive = this.update(cx, |this, cx| {
                    if text.is_empty() {
                        let outcome = this.filter_input.replace_text(None, "日本語");
                        this.apply_input_outcome(outcome, cx);
                        eprintln!(
                            "TM_DEBUG_IME: committed filter={:?} composing={} field={:?}",
                            this.dashboard.filter_text(),
                            this.filter_input.is_composing(),
                            this.filter_input.text()
                        );
                    } else {
                        if !this.filter_editing {
                            this.filter_editing = true;
                            this.filter_input.clear();
                        }
                        let outcome = this.filter_input.replace_and_mark(None, text, None);
                        this.apply_input_outcome(outcome, cx);
                        eprintln!(
                            "TM_DEBUG_IME: composing field={:?} marked={:?} filter={:?}",
                            this.filter_input.text(),
                            this.filter_input.marked_range(),
                            this.dashboard.filter_text()
                        );
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.to_lowercase();
        let modifiers = event.keystroke.modifiers;

        // Single modal dispatch matching `render`'s `ActiveModal` resolution:
        // confirmation dialog always outranks help, and while any modal is active
        // keystrokes never leak through to the underlying table or filter.
        match self.active_modal() {
            Some(ActiveModal::ConfirmKill) => {
                if let Some(command) = dialog_command(&key, modifiers) {
                    self.handle_command(command, cx);
                }
                cx.stop_propagation();
                return;
            }
            Some(ActiveModal::Settings) => {
                if !self.filter_input.is_composing() {
                    match settings_modal_action(&key, modifiers) {
                        Some(SettingsModalAction::Cancel) => self.cancel_settings(cx),
                        Some(SettingsModalAction::Commit) => self.commit_settings(cx),
                        None => {}
                    }
                }
                cx.stop_propagation();
                return;
            }
            Some(ActiveModal::Help) => {
                // While an IME composition is active, Esc/F1 belong to the input
                // method rather than the help overlay, but still must not leak.
                if !self.filter_input.is_composing() {
                    let unmodified = !modifiers.control
                        && !modifiers.platform
                        && !modifiers.alt
                        && !modifiers.shift
                        && !modifiers.function;
                    if unmodified && (key == "escape" || key == "f1") {
                        self.close_help(cx);
                    }
                }
                cx.stop_propagation();
                return;
            }
            None => {}
        }

        if self.context_menu.is_some() && !self.filter_input.is_composing() && key == "escape" {
            self.dismiss_context_menu(cx);
            cx.stop_propagation();
            return;
        }

        // Single resolution point for every other keystroke. `key_action`
        // suppresses navigation and shell shortcuts while the filter is being
        // edited (IME candidate selection included), which is the native half
        // of the cross-shell keyboard contract.
        let Some(action) = key_action(
            &key,
            modifiers,
            self.filter_editing,
            self.filter_input.is_composing(),
        ) else {
            // 文字入力・貼り付け・IME 変換は EntityInputHandler が受ける。
            // ここで文字を足すと二重挿入になるので何もしない
            // （stop_propagation するとプラットフォーム側の挿入も止まる）。
            return;
        };

        match action {
            // Esc: 絞り込みを解除して編集モードを抜ける。
            KeyAction::CancelFilter => {
                self.filter_editing = false;
                self.clear_filter(cx);
                cx.stop_propagation();
            }
            // Enter: IME の確定はプラットフォーム側が行う。編集モードを抜ける。
            KeyAction::CommitFilter => {
                self.end_filter_editing(cx);
                cx.stop_propagation();
            }
            // Backspace はネイティブではプラットフォームが処理しないため、
            // ここで入力欄の状態を更新する（Web はブラウザ既定動作が担当）。
            KeyAction::BackspaceFilter => {
                let outcome = self.filter_input.backspace();
                self.apply_input_outcome(outcome, cx);
                cx.stop_propagation();
            }
            KeyAction::BeginFilter => self.begin_filter_editing(window, cx),
            KeyAction::RequestTerminate => {
                // Protection (PID 1 / self) is decided by the view model, so the
                // shell must always forward the request: that way the user gets
                // the same "protected" message as the button path instead of a
                // silently ignored shortcut.
                if let Some(process) = self.dashboard.selected_process() {
                    self.handle_command(
                        Command::RequestSignal {
                            key: process.key,
                            signal: Signal::Terminate,
                        },
                        cx,
                    );
                }
            }
            KeyAction::SelectRelative(delta) => {
                self.handle_command(Command::SelectRelative(delta), cx);
            }
            KeyAction::CollapseTreeNode if self.dashboard.tree_view() => {
                if let Some(key) = self.dashboard.selected_key() {
                    let has_children = self
                        .dashboard
                        .selected_visible_index()
                        .and_then(|pos| self.dashboard.visible_has_children().get(pos).copied())
                        .unwrap_or(false);
                    if has_children && !self.dashboard.is_collapsed(key) {
                        self.handle_command(Command::ToggleTreeNode(key), cx);
                    }
                }
            }
            KeyAction::ExpandTreeNode if self.dashboard.tree_view() => {
                if let Some(key) = self.dashboard.selected_key() {
                    let has_children = self
                        .dashboard
                        .selected_visible_index()
                        .and_then(|pos| self.dashboard.visible_has_children().get(pos).copied())
                        .unwrap_or(false);
                    if has_children && self.dashboard.is_collapsed(key) {
                        self.handle_command(Command::ToggleTreeNode(key), cx);
                    }
                }
            }
            KeyAction::CollapseTreeNode | KeyAction::ExpandTreeNode => {}
            KeyAction::TogglePaused => {
                let paused = !self.dashboard.paused();
                self.handle_command(Command::SetPaused(paused), cx);
            }
            KeyAction::ToggleDetails => {
                self.handle_command(Command::ToggleDetails, cx);
                if !self.dashboard.details_visible() && self.focus_region == FocusRegion::Details {
                    self.focus_region = FocusRegion::Table;
                }
            }
            KeyAction::FocusNextRegion | KeyAction::FocusPrevRegion => {
                let reverse = matches!(action, KeyAction::FocusPrevRegion);
                let next = self
                    .focus_region
                    .step(reverse, self.dashboard.details_visible());
                self.focus_region = next;
                match next {
                    FocusRegion::Filter => self.begin_filter_editing(window, cx),
                    FocusRegion::Table | FocusRegion::Details => {
                        if self.filter_editing {
                            self.filter_editing = false;
                            self.filter_input.unmark();
                        }
                        cx.notify();
                    }
                }
                cx.stop_propagation();
            }
            KeyAction::Refresh => self.handle_command(Command::Tick, cx),
            KeyAction::ShowSettings => self.open_settings(cx),
            KeyAction::ShowHelp => self.open_help(cx),
            KeyAction::NewTab => {
                self.add_new_tab(cx);
                cx.stop_propagation();
            }
            KeyAction::CloseTab => {
                let active = self.tabs.active_index();
                self.run_tab_context_action(active, TabContextAction::Close, cx);
                cx.stop_propagation();
            }
            KeyAction::ClearFilter => {
                if self.dashboard.filter().is_active() {
                    self.handle_command(Command::ClearFilter, cx);
                }
            }
        }
    }
}

// ------------------------------------------------------- IME / text input

/// ネイティブの IME（Wayland text-input-v3 / X11 XIM）を絞り込み欄へ橋渡しする。
///
/// `gpui-pre-linux` は composition の変換中文字列を
/// [`Self::replace_and_mark_text_in_range`]、確定を
/// [`Self::replace_text_in_range`]、変換中止を [`Self::unmark_text`] として呼ぶ。
/// UTF-16 オフセットの解釈は共有の [`FilterInput`] が担当し、**確定済み文字列
/// だけ**を Dashboard に反映する。絞り込み編集中だけ
/// `accepts_text_input` が `true` になる。
impl EntityInputHandler for TaskManagerApp {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (text, actual) = self.filter_input.text_for_range(range);
        *adjusted_range = Some(actual);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.filter_input.selection(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.filter_input.marked_range()
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let outcome = self.filter_input.unmark();
        self.apply_input_outcome(outcome, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !accepts_filter_text_input(self.filter_editing, self.active_modal()) {
            return;
        }
        let outcome = self.filter_input.replace_text(range, text);
        self.apply_input_outcome(outcome, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !accepts_filter_text_input(self.filter_editing, self.active_modal()) {
            return;
        }
        let outcome = self
            .filter_input
            .replace_and_mark(range, new_text, new_selected_range);
        self.apply_input_outcome(outcome, cx);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // 変換候補ウィンドウを絞り込み欄の位置に出す。フィルタ欄は 1 行なので、
        // 行内の厳密なキャレット位置ではなく欄の矩形を返す。
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.filter_input.utf16_len())
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.filter_input.set_selection(range_utf16);
        cx.notify();
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        accepts_filter_text_input(self.filter_editing, self.active_modal())
    }

    fn text_input_configuration(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> TextInputConfiguration {
        TextInputConfiguration {
            autocorrect: false,
            suggestions: false,
            ..Default::default()
        }
    }
}

/// Resolved intent for one keystroke in the native shell.
///
/// A pure resolver keeps the native/Web keyboard contract testable without a
/// GPUI window and guarantees that navigation cannot fire while text is being
/// edited: the dispatcher below only executes what this function returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyAction {
    /// Esc while editing the filter: clear it and leave edit mode.
    CancelFilter,
    /// Enter while editing the filter: leave edit mode (IME commits itself).
    CommitFilter,
    /// Backspace while editing the filter (native platform does not handle it).
    BackspaceFilter,
    /// Ctrl/Cmd+F: focus the filter entry.
    BeginFilter,
    /// Ctrl/Cmd+K: request termination of the selected process.
    RequestTerminate,
    /// Arrow / Page / Home / End: move the selection by this many rows.
    SelectRelative(i32),
    /// Left arrow: collapse the selected tree node when expanded.
    CollapseTreeNode,
    /// Right arrow: expand the selected tree node when collapsed.
    ExpandTreeNode,
    TogglePaused,
    ToggleDetails,
    Refresh,
    ShowSettings,
    ShowHelp,
    ClearFilter,
    /// Tab: cycle keyboard focus forward across major regions.
    FocusNextRegion,
    /// Shift+Tab: cycle keyboard focus backward across major regions.
    FocusPrevRegion,
    NewTab,
    CloseTab,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ContextMenuTarget {
    Tab {
        index: usize,
    },
    Process {
        key: ProcessKey,
        pid: u32,
        name: String,
        command: String,
    },
}

#[derive(Clone, Debug)]
pub(super) struct ContextMenuState {
    pub(super) target: ContextMenuTarget,
    pub(super) position: Point<Pixels>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TabContextAction {
    Duplicate,
    Close,
    CloseOthers,
    CloseRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProcessContextAction {
    ShowDetails,
    CopyPid,
    CopyName,
    CopyCommand,
    Terminate,
    ForceKill,
}

/// Clamps a floating context menu position so it stays inside the viewport.
pub(super) fn clamp_menu_position(
    pos: Point<Pixels>,
    viewport: Size<Pixels>,
    menu_width: f32,
    menu_height: f32,
) -> Point<Pixels> {
    let max_x =
        (f32::from(viewport.width) - menu_width - CONTEXT_MENU_MARGIN).max(CONTEXT_MENU_MARGIN);
    let max_y =
        (f32::from(viewport.height) - menu_height - CONTEXT_MENU_MARGIN).max(CONTEXT_MENU_MARGIN);
    let x = f32::from(pos.x).clamp(CONTEXT_MENU_MARGIN, max_x);
    let y = f32::from(pos.y).clamp(CONTEXT_MENU_MARGIN, max_y);
    point(px(x), px(y))
}

/// Single active modal overlay for the native shell.
///
/// Unifying overlays into one enum guarantees that visual layering and keyboard
/// dispatch always agree, and `ConfirmKill` strictly outranks `Help`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActiveModal {
    ConfirmKill,
    Settings,
    Help,
}

pub(super) fn resolve_active_modal(
    has_pending_kill: bool,
    settings_open: bool,
    help_open: bool,
) -> Option<ActiveModal> {
    if has_pending_kill {
        Some(ActiveModal::ConfirmKill)
    } else if settings_open {
        Some(ActiveModal::Settings)
    } else if help_open {
        Some(ActiveModal::Help)
    } else {
        None
    }
}

/// Only accept IME / text input into the filter box when filter editing is
/// active and no modal overlay is currently blocking the main view.
pub(super) fn accepts_filter_text_input(
    filter_editing: bool,
    active_modal: Option<ActiveModal>,
) -> bool {
    filter_editing && active_modal.is_none()
}

/// Top-level keyboard focus regions cycled with `Tab` / `Shift+Tab`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusRegion {
    Filter,
    Table,
    Details,
}

impl FocusRegion {
    pub(super) fn step(self, reverse: bool, details_visible: bool) -> Self {
        if !details_visible {
            return match self {
                Self::Filter => Self::Table,
                Self::Table | Self::Details => Self::Filter,
            };
        }
        match (self, reverse) {
            (Self::Filter, false) => Self::Table,
            (Self::Table, false) => Self::Details,
            (Self::Details, false) => Self::Filter,
            (Self::Filter, true) => Self::Details,
            (Self::Table, true) => Self::Filter,
            (Self::Details, true) => Self::Table,
        }
    }
}

/// Resolves a key press to a shell action without touching GPUI state.
///
/// `editing_text` mirrors `TaskManagerApp::filter_editing`, which is `true` for
/// the whole IME session (including uncommitted composition). While it is set,
/// only the three text-editing keys are resolved: arrows, Page keys, Home/End
/// and shell shortcuts must reach the input method / browser instead, matching
/// the Web shell's rule that navigation never steals text input.
///
/// `composing` mirrors `FilterInput::is_composing`: while a conversion is in
/// flight *no* key resolves here — Enter commits the candidate, Esc cancels
/// it, Backspace edits the marked range and arrows move within it, all inside
/// the input method. Resolving any of them in the shell (and stopping
/// propagation) would commit or discard the composition behind the IME's back.
pub(super) fn key_action(
    key: &str,
    modifiers: Modifiers,
    editing_text: bool,
    composing: bool,
) -> Option<KeyAction> {
    if composing {
        return None;
    }
    // Tab / Shift+Tab cycles focus across major regions in both normal and
    // filter-editing modes (unless another modifier is held or IME is composing).
    if key == "tab"
        && !modifiers.control
        && !modifiers.platform
        && !modifiers.alt
        && !modifiers.function
    {
        return Some(if modifiers.shift {
            KeyAction::FocusPrevRegion
        } else {
            KeyAction::FocusNextRegion
        });
    }
    if editing_text {
        // Let the platform handle word deletion and other modified editing keys.
        if modifiers.control || modifiers.platform || modifiers.alt || modifiers.function {
            return None;
        }
        return match key {
            "escape" => Some(KeyAction::CancelFilter),
            "enter" => Some(KeyAction::CommitFilter),
            "backspace" => Some(KeyAction::BackspaceFilter),
            _ => None,
        };
    }

    // Shift/Alt/Fn combinations can be IME candidate or text-selection gestures;
    // never treat them as shell shortcuts. Ctrl (Linux/Windows) and Cmd (macOS)
    // are equivalent, so the same shortcut works cross-shell (R3-A03).
    if modifiers.alt || modifiers.shift || modifiers.function {
        return None;
    }
    let primary = modifiers.control || modifiers.platform;
    match (primary, key) {
        (true, "f") => Some(KeyAction::BeginFilter),
        (true, "k") => Some(KeyAction::RequestTerminate),
        (true, ",") => Some(KeyAction::ShowSettings),
        (true, "t") => Some(KeyAction::NewTab),
        (true, "w") => Some(KeyAction::CloseTab),
        (false, "up") => Some(KeyAction::SelectRelative(-1)),
        (false, "down") => Some(KeyAction::SelectRelative(1)),
        (false, "left") => Some(KeyAction::CollapseTreeNode),
        (false, "right") => Some(KeyAction::ExpandTreeNode),
        (false, "pageup") => Some(KeyAction::SelectRelative(-10)),
        (false, "pagedown") => Some(KeyAction::SelectRelative(10)),
        (false, "home") => Some(KeyAction::SelectRelative(-1_000_000)),
        (false, "end") => Some(KeyAction::SelectRelative(1_000_000)),
        (false, "space") => Some(KeyAction::TogglePaused),
        (false, "f2") => Some(KeyAction::ToggleDetails),
        (false, "f5") => Some(KeyAction::Refresh),
        (false, "f1") => Some(KeyAction::ShowHelp),
        (false, "escape") => Some(KeyAction::ClearFilter),
        _ => None,
    }
}

/// Safe keyboard actions available while the Settings modal is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsModalAction {
    Cancel,
    Commit,
}

/// Resolves key presses inside the Settings modal: Esc or Ctrl/Cmd+, cancels
/// (restoring the snapshot), and Ctrl/Cmd+Enter commits.
pub(super) fn settings_modal_action(
    key: &str,
    modifiers: Modifiers,
) -> Option<SettingsModalAction> {
    if modifiers.alt || modifiers.shift || modifiers.function {
        return None;
    }
    let primary = modifiers.control || modifiers.platform;
    match (primary, key) {
        (false, "escape") | (true, ",") => Some(SettingsModalAction::Cancel),
        (true, "enter") => Some(SettingsModalAction::Commit),
        _ => None,
    }
}

/// Finalizes a settings modal commit based on the persistence outcome.
///
/// Returns `true` when the modal closes (save succeeded). On error, retains
/// `snapshot` so Cancel/Esc can still roll back cleanly and records the
/// redacted error notice for display inside the modal.
pub(super) fn finish_settings_commit(
    snapshot: &mut Option<SettingsSnapshot>,
    error: &mut Option<&'static str>,
    save_result: Result<(), &'static str>,
) -> bool {
    match save_result {
        Ok(()) => {
            *snapshot = None;
            *error = None;
            true
        }
        Err(notice) => {
            *error = Some(notice);
            false
        }
    }
}

/// Maps a key press while the confirmation dialog is open to a safe action.
///
/// A single Enter always cancels; confirming a signal requires Ctrl/Cmd+Enter or
/// an explicit click on the confirm button. This is the safety-critical part of
/// the dialog: an accidental Enter must never terminate a process.
pub(super) fn dialog_command(key: &str, modifiers: Modifiers) -> Option<Command> {
    match key {
        "escape" => Some(Command::CancelKill),
        "enter" if modifiers.control || modifiers.platform => Some(Command::ConfirmKill),
        "enter" => Some(Command::CancelKill),
        _ => None,
    }
}
