use super::*;

/// Resolved intent for one keystroke in the browser shell.
///
/// A pure resolver keeps the IME contract testable without a browser event:
/// [`web_key_action`] returns `None` for every key while a composition is in
/// flight, so Enter/Esc/arrows reach the browser IME (`composition*` events
/// on the hidden textarea mirror) instead of being stolen by the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WebKeyAction {
    /// Esc: close the row menu, or clear the filter when none is open.
    Escape,
    /// Enter: stop the default newline behaviour (the IME commits itself).
    Enter,
    /// Arrow / Page / Home / End: move the selection by this many rows.
    SelectRelative(i32),
    /// Left arrow: collapse the selected tree node when expanded.
    CollapseTreeNode,
    /// Right arrow: expand the selected tree node when collapsed.
    ExpandTreeNode,
}

/// Resolves a browser key press (already lower-cased) to a shell action.
///
/// `composing` mirrors `FilterInput::is_composing`. While it is set, no key
/// resolves: Enter commits the candidate, Esc cancels it and arrows move
/// within the conversion, all in the browser's IME.
pub(super) fn web_key_action(key: &str, composing: bool) -> Option<WebKeyAction> {
    if composing {
        return None;
    }
    match key {
        "escape" => Some(WebKeyAction::Escape),
        "enter" => Some(WebKeyAction::Enter),
        "up" => Some(WebKeyAction::SelectRelative(-1)),
        "down" => Some(WebKeyAction::SelectRelative(1)),
        "left" => Some(WebKeyAction::CollapseTreeNode),
        "right" => Some(WebKeyAction::ExpandTreeNode),
        "pageup" => Some(WebKeyAction::SelectRelative(-10)),
        "pagedown" => Some(WebKeyAction::SelectRelative(10)),
        "home" => Some(WebKeyAction::SelectRelative(-1_000_000)),
        "end" => Some(WebKeyAction::SelectRelative(1_000_000)),
        _ => None,
    }
}

impl TaskManagerApp {
    /// Applies a user intention and executes the effects the shell supports.
    ///
    /// Only selection/filter commands scroll the selected row into view;
    /// `Command::Tick` and other presentation commands never steal the
    /// scroll position (mirrors the native shell).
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

    pub(super) fn handle_command(&mut self, command: Command, cx: &mut Context<Self>) {
        // 行を選択したらコンテキストメニューを閉じる。右クリックで開いた直後は
        // Select を発行しないので、開いた瞬間に閉じることはない（R1-I19）。
        if matches!(&command, Command::Select(_)) {
            self.row_menu = None;
            if self.menu_proof == MenuProof::Open {
                self.menu_proof = MenuProof::Select;
            }
            self.sync_proof_dom();
        }
        // 表示設定の変更だけを永続化する（Tick や操作では書き込まない）。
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
        for effect in self.dashboard.apply(command) {
            match effect {
                // The sampling loop owns the cadence; a manual sample request is a no-op.
                Effect::SampleNow => {}
                Effect::Signal { .. } => self.dashboard.set_status(
                    "ブラウザ版は読み取り専用です。プロセス操作（シグナル送信）は行いません。",
                    true,
                ),
            }
        }
        if scroll_to_selection && let Some(position) = self.dashboard.selected_visible_index() {
            self.scroll_handle
                .scroll_to_item(position, ScrollStrategy::Nearest);
        }
        if persist {
            self.persist_settings();
        }
        self.sync_proof_dom();
        cx.notify();
    }

    /// Keyboard filter + selection navigation (the browser shell has no modal).
    ///
    /// 文字入力・Backspace・Delete・貼り付け・IME 変換は **ここでは扱わない**。
    /// ブラウザ側の隠し `<textarea>`（`gpui-pre-web` の IME ミラー）が DOM の
    /// `keydown` / `composition*` / `input` を受け取り、[`EntityInputHandler`]
    /// 経由で [`Self::replace_text_in_range`] などへ届く。ここで文字を足すと
    /// 二重挿入になるので、この関数はナビゲーションと Esc だけを担当する。
    /// IME 変換中（[`FilterInput::is_composing`]）は [`web_key_action`] が
    /// 何も解決しないため、Enter/Esc/矢印もブラウザ側に渡る。
    pub(super) fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        if keystroke.modifiers.control || keystroke.modifiers.alt || keystroke.modifiers.platform {
            return;
        }
        let action = web_key_action(
            &keystroke.key.to_lowercase(),
            self.filter_input.is_composing(),
        );
        match action {
            // Esc: まず行メニューを閉じ、無ければ絞り込みを解除する。
            Some(WebKeyAction::Escape) => {
                if self.row_menu.take().is_some() {
                    self.menu_proof = MenuProof::None;
                    self.sync_proof_dom();
                    cx.notify();
                } else {
                    self.clear_filter(cx);
                }
                cx.stop_propagation();
            }
            // Enter: IME の確定はブラウザ側が行う。一覧を閉じるモーダルは無いので
            // ここでは改行の既定動作だけを止める。
            Some(WebKeyAction::Enter) => cx.stop_propagation(),
            Some(WebKeyAction::SelectRelative(delta)) => {
                self.handle_command(Command::SelectRelative(delta), cx);
                cx.stop_propagation();
            }
            Some(WebKeyAction::CollapseTreeNode)
                if self.filter_input.text().is_empty() && self.dashboard.tree_view() =>
            {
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
                cx.stop_propagation();
            }
            Some(WebKeyAction::ExpandTreeNode)
                if self.filter_input.text().is_empty() && self.dashboard.tree_view() =>
            {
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
                cx.stop_propagation();
            }
            Some(WebKeyAction::CollapseTreeNode | WebKeyAction::ExpandTreeNode) => {}
            None => {}
        }
    }

    /// 絞り込み欄を空にして、一覧の絞り込みも解除する。
    pub(super) fn clear_filter(&mut self, cx: &mut Context<Self>) {
        self.filter_input.clear();
        self.handle_command(Command::ClearFilter, cx);
    }

    /// 組み込みフィルタプリセットを適用する（R1-I06）。
    ///
    /// すべてのプリセットは `filter.text` が空なので、IME ミラーの表示テキストも
    /// 同時にクリアしないと「欄には前の検索語が残っているのに一覧はプリセット」
    /// という不一致になる。`ClearFilter` と同じ手順を踏むこと。
    pub(super) fn apply_filter_preset(&mut self, id: FilterPresetId, cx: &mut Context<Self>) {
        self.filter_input.clear();
        self.handle_command(Command::ApplyFilterPreset(id), cx);
    }

    /// 行メニューを開く。PID と行番号・表示座標以外の情報は保持しない（R1-I19）。
    pub(super) fn open_row_menu(
        &mut self,
        key: ProcessKey,
        index: usize,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        self.row_menu = Some(RowMenu { key, index, x, y });
        self.menu_proof = MenuProof::Open;
        self.sync_proof_dom();
        cx.notify();
    }

    /// 行コンテキストメニュー。ポインタ座標ベースで配置し、背景クリックで閉じる。
    pub(super) fn row_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.row_menu?;
        let pid = menu.key.pid;
        Some(
            div()
                .id("row-context-menu-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .occlude()
                .on_click(cx.listener(|this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.row_menu = None;
                    this.menu_proof = MenuProof::None;
                    this.sync_proof_dom();
                    cx.notify();
                }))
                .child(
                    div()
                        .id("row-context-menu")
                        .role(Role::Menu)
                        .aria_label(format!("行 {} (PID {}) のメニュー", menu.index + 1, pid))
                        .absolute()
                        .top(px(menu.y))
                        .left(px(menu.x))
                        .w(px(ROW_MENU_WIDTH))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .bg(rgb(palette().mantle))
                        .on_click(cx.listener(|_this, _event, _window, cx| {
                            cx.stop_propagation();
                        }))
                        .child(self.menu_item(
                            "menu-select",
                            "行を選択",
                            "行を選択".to_string(),
                            move |this, cx| {
                                this.handle_command(Command::Select(Some(menu.key)), cx);
                            },
                            cx,
                        ))
                        .child(self.menu_item(
                            "menu-copy-pid",
                            "PID をコピー",
                            format!("PID {pid} をコピー"),
                            move |this, cx| {
                                this.row_menu = None;
                                this.menu_proof = MenuProof::CopyPid;
                                let copied = copy_to_clipboard(&pid.to_string());
                                this.dashboard
                                    .set_status(row_menu_pid_status(pid, copied), false);
                                this.sync_proof_dom();
                                cx.notify();
                            },
                            cx,
                        ))
                        .child(self.menu_item(
                            "menu-close",
                            "閉じる",
                            "メニューを閉じる".to_string(),
                            move |this, cx| {
                                this.row_menu = None;
                                this.menu_proof = MenuProof::None;
                                this.sync_proof_dom();
                                cx.notify();
                            },
                            cx,
                        )),
                )
                .into_any_element(),
        )
    }

    /// One accessible menu item with a fixed label and no agent-supplied text.
    pub(super) fn menu_item(
        &self,
        id: &'static str,
        label: &'static str,
        aria_label: String,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .role(Role::MenuItem)
            .aria_label(aria_label)
            .text_sm()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(palette().surface)))
            .on_click(cx.listener(move |this, _event, window, cx| {
                this.focus_handle.focus(window, cx);
                action(this, cx);
            }))
            .child(label)
    }

    /// [`EntityInputHandler`] からの編集結果を表示と Dashboard に反映する。
    ///
    /// IME 変換中（[`EditOutcome::Composing`]）は表示だけ更新し、確定文字列を
    /// フィルタへ渡さない。確定・削除・貼り付けのときだけ
    /// [`Command::SetFilterText`] / [`Command::ClearFilter`] を発行する。
    pub(super) fn apply_input_outcome(
        &mut self,
        outcome: EditOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if outcome == EditOutcome::Committed {
            let committed = self.filter_input.committed_text();
            let command = if committed.is_empty() {
                Command::ClearFilter
            } else {
                Command::SetFilterText(committed)
            };
            self.handle_command(command, cx);
        } else if outcome == EditOutcome::Composing {
            self.sync_proof_dom();
            cx.notify();
        }
        // ネイティブテキストサービス（Web では IME ミラー）へ編集・選択の変化を通知する。
        window.notify_text_input_changed(&self.focus_handle);
        window.notify_text_selection_changed(&self.focus_handle);
    }
}

// ------------------------------------------------------- IME / text input

/// ブラウザの IME を絞り込み欄へ橋渡しする。
///
/// `gpui-pre-web` はキャンバス上に隠し `<textarea>`（IME ミラー）を置き、
/// `compositionstart` / `compositionupdate` / `compositionend` と `input` を
/// 購読して、この trait のメソッドとして呼び出す。UTF-16 オフセットの解釈は
/// [`FilterInput`] が担当し、**確定済み文字列だけ**を Dashboard に反映する。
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

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let outcome = self.filter_input.unmark();
        self.apply_input_outcome(outcome, window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let outcome = self.filter_input.replace_text(range, text);
        self.apply_input_outcome(outcome, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let outcome = self
            .filter_input
            .replace_and_mark(range, new_text, new_selected_range);
        self.apply_input_outcome(outcome, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // 変換候補ウィンドウの位置指定はしない（隠し textarea は 1px で不可視）。
        // 候補ウィンドウはブラウザ既定の位置に出る。
        None
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<Pixels>,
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
        // ブラウザの `selectionchange`（IME が変換開始前に選択を動かす等）を取り込む。
        self.filter_input.set_selection(range_utf16);
        self.sync_proof_dom();
        cx.notify();
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        // 絞り込み欄は常に編集可能（ブラウザ版にモーダルやモードは無い）。
        true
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

/// Clamps the row context menu's top-left anchor inside the viewport bounds.
pub(super) fn clamp_row_menu_position(
    pointer_x: f32,
    pointer_y: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let max_x = (viewport_w - ROW_MENU_WIDTH - ROW_MENU_MARGIN).max(ROW_MENU_MARGIN);
    let max_y = (viewport_h - ROW_MENU_HEIGHT - ROW_MENU_MARGIN).max(ROW_MENU_MARGIN);
    (
        pointer_x.clamp(ROW_MENU_MARGIN, max_x),
        pointer_y.clamp(ROW_MENU_MARGIN, max_y),
    )
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen(inline_js = r#"
// Starts an async clipboard write when the API is available. The Promise
// outcome cannot be observed synchronously from Rust, so callers must use
// neutral status wording instead of claiming that the copy succeeded.
export function tmCopyToClipboard(text) {
  try {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
      navigator.clipboard.writeText(text).catch(() => {});
      return true;
    }
  } catch (_) {}
  return false;
}
"#)]
extern "C" {
    #[wasm_bindgen(js_name = "tmCopyToClipboard")]
    fn tm_copy_to_clipboard(text: &str) -> bool;
}

/// Attempts to copy text via the browser Clipboard API.
#[cfg(target_family = "wasm")]
pub(super) fn copy_to_clipboard(text: &str) -> bool {
    tm_copy_to_clipboard(text)
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn copy_to_clipboard(_text: &str) -> bool {
    false
}

/// Status announced after the row menu's PID copy action.
///
/// The numeric PID is the only agent-derived value and it cannot carry
/// separators or control characters.
pub(super) fn row_menu_pid_status(pid: u32, copied: bool) -> String {
    if copied {
        format!("PID {pid} を選択しました（クリップボードへのコピーを要求しました）")
    } else {
        format!("PID {pid} を選択しました（クリップボードへコピーできませんでした）")
    }
}
