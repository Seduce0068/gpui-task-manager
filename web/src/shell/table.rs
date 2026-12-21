use super::*;

impl TaskManagerApp {
    // --------------------------------------------------------------- toolbar

    /// フィルタ行の中央に置くプリセットチップ列（R1-I06）。
    ///
    /// GPUI の要素 id は `(固定名, 添字)` でフレーム内一意にする。チップ自体は
    /// `filter_preset_chip` が描画し、ここでは active 状態の判定とクリックの
    /// `Command::ApplyFilterPreset` 発行だけを担当する。`flex_1 + min_w_0 +
    /// overflow_hidden` で余白を吸収するため、左の検索欄（340 px）と右側の
    /// ボタン群の座標は変わらず、CDP の TOOLBAR_CENTER_Y もそのまま使える。
    pub(super) fn filter_preset_chips(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let active = self.dashboard.active_filter_preset();
        let chips: Vec<Stateful<Div>> = FILTER_PRESETS
            .iter()
            .enumerate()
            .map(|(index, preset)| {
                let id = preset.id;
                filter_preset_chip(("filter-preset", index), preset, active == Some(id))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.apply_filter_preset(id, cx);
                    }))
            })
            .collect();
        h_flex()
            .gap_1()
            .flex_1()
            .min_w_0()
            .justify_center()
            .overflow_hidden()
            .id(FILTER_PRESETS_GROUP_ID)
            .role(Role::Group)
            .aria_label("フィルタプリセット")
            .children(chips)
    }

    pub(super) fn toolbar(
        &self,
        focused: bool,
        layout: WebResponsiveLayout,
        cx: &mut Context<Self>,
    ) -> Div {
        // 表示は「確定前 + 変換中 + 確定後」の 3 分割。IME 変換中の文字列は
        // 青 + 下線で見せ、Dashboard の絞り込みにはまだ渡さない。
        let (before, composing, after) = self.filter_input.display_parts();
        let composing = composing.to_string();
        let composing_active = !composing.is_empty();
        let field_is_empty = self.filter_input.is_empty();

        let mut field_children: Vec<Div> = Vec::new();
        if field_is_empty {
            field_children.push(div().child("名前・コマンド・ユーザー・PID"));
        } else {
            if !before.is_empty() {
                field_children.push(div().child(before.to_string()));
            }
            if composing_active {
                field_children.push(
                    div()
                        .text_color(rgb(on_fill_text_color(palette().blue, palette().mantle)))
                        .underline()
                        .child(composing.clone()),
                );
            }
            if !after.is_empty() {
                field_children.push(div().child(after.to_string()));
            }
        }

        let (hint, hint_color) = if composing_active {
            ("変換中", palette().blue)
        } else if focused {
            ("入力可", palette().blue)
        } else {
            ("クリックで入力", palette().muted)
        };

        let sort = self.dashboard.sort_spec();
        let active_interval = self.dashboard.interval();
        // 更新間隔ボタン（ネイティブ版と同じプリセット）。クリックで
        // Command::SetInterval を発行し、Dashboard → localStorage → サンプラー
        // の順に同じ値が反映される。
        let interval_buttons: Vec<Stateful<Div>> = INTERVAL_PRESETS_MS
            .iter()
            .map(|&millis| {
                let label = interval_label(millis);
                let active = active_interval == Duration::from_millis(millis);
                div()
                    .id(("interval-web", millis))
                    .role(Role::Button)
                    .aria_label(format!(
                        "更新間隔 {label}（{}）",
                        if active { "選択中" } else { "未選択" }
                    ))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .border_1()
                    .border_color(rgb(palette().surface))
                    .bg(rgb(if active {
                        palette().surface
                    } else {
                        palette().mantle
                    }))
                    .text_color(rgb(if active {
                        // Same guard as `widgets::pill`: light blue-on-surface is 3.18:1.
                        filled_button_text_color(palette().blue, palette().surface)
                    } else {
                        on_fill_text_color(palette().muted, palette().mantle)
                    }))
                    .hover(|style| {
                        style
                            .bg(rgb(palette().surface))
                            .text_color(rgb(palette().text))
                    })
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.handle_command(
                            Command::SetInterval(Duration::from_millis(millis)),
                            cx,
                        );
                    }))
                    .child(label)
            })
            .collect();
        let filter_box = div()
            .id("filter-box")
            .role(Role::TextInput)
            .aria_label("プロセスの絞り込み")
            .aria_placeholder("名前・コマンド・ユーザー・PID")
            .aria_value(self.dashboard.filter_text())
            .aria_description(hint)
            .flex()
            .items_center()
            .gap_2()
            .w(px(layout.filter_box_width))
            .h(px(30.0))
            .px_3()
            .rounded_md()
            .bg(rgb(palette().mantle))
            .border_1()
            .border_color(rgb(if focused {
                palette().blue
            } else {
                palette().surface
            }))
            .cursor_pointer()
            .on_click(cx.listener(|this, _event, window, cx| {
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("検索"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(rgb(if field_is_empty {
                        on_fill_text_color(palette().dim, palette().mantle)
                    } else {
                        palette().text
                    }))
                    .truncate()
                    .children(field_children),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(hint_color, palette().mantle)))
                    .child(hint),
            );

        let bar = h_flex().justify_between().flex_shrink_0().child(filter_box);
        let bar = if layout.narrow {
            bar.flex_wrap().gap_2().min_h(px(TOOLBAR_HEIGHT))
        } else {
            bar.h(px(TOOLBAR_HEIGHT))
        };
        bar.child(self.filter_preset_chips(cx)).child(
            h_flex()
                .gap_3()
                .child(
                    div()
                        .id("sort-indicator")
                        .role(Role::Label)
                        .aria_label(format!(
                            "ソート: {} {}",
                            sort.key.label(),
                            a11y_sort_direction(sort.direction)
                        ))
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                        .child(format!(
                            "ソート: {} {}",
                            sort.key.label(),
                            sort.direction.arrow()
                        )),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(palette().dim, palette().base)))
                                .child("更新間隔"),
                        )
                        .children(interval_buttons),
                )
                .child(
                    div()
                        .id("toggle-tree-web")
                        .role(Role::Button)
                        .aria_label("ツリービューを切り替える")
                        .aria_toggled(if self.dashboard.tree_view() {
                            Toggled::True
                        } else {
                            Toggled::False
                        })
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .bg(rgb(if self.dashboard.tree_view() {
                            palette().surface
                        } else {
                            palette().mantle
                        }))
                        .text_color(rgb(if self.dashboard.tree_view() {
                            filled_button_text_color(palette().blue, palette().surface)
                        } else {
                            on_fill_text_color(palette().muted, palette().mantle)
                        }))
                        .hover(|style| {
                            style
                                .bg(rgb(palette().surface))
                                .text_color(rgb(palette().text))
                        })
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.handle_command(Command::ToggleTreeView, cx);
                        }))
                        .child(if self.dashboard.tree_view() {
                            "ツリー: ON"
                        } else {
                            "ツリー"
                        }),
                )
                .child(
                    div()
                        .id("toggle-details-web")
                        .role(Role::Button)
                        .aria_label("詳細パネルを切り替える")
                        .aria_toggled(if self.dashboard.details_visible() {
                            Toggled::True
                        } else {
                            Toggled::False
                        })
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .bg(rgb(if self.dashboard.details_visible() {
                            palette().surface
                        } else {
                            palette().mantle
                        }))
                        .text_color(rgb(if self.dashboard.details_visible() {
                            filled_button_text_color(palette().blue, palette().surface)
                        } else {
                            on_fill_text_color(palette().muted, palette().mantle)
                        }))
                        .hover(|style| {
                            style
                                .bg(rgb(palette().surface))
                                .text_color(rgb(palette().text))
                        })
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.handle_command(Command::ToggleDetails, cx);
                        }))
                        .child("詳細"),
                )
                .child(
                    div()
                        .id("visible-count")
                        .role(Role::Label)
                        .aria_label(format!("表示 {} 件", self.dashboard.visible_count()))
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                        .child(format!("表示 {} 件", self.dashboard.visible_count())),
                )
                .child(self.export_button(ExportFormat::Csv, "export-csv-web", cx))
                .child(self.export_button(ExportFormat::Json, "export-json-web", cx)),
        )
    }

    // ------------------------------------------------------------- main area

    pub(super) fn main_area(&self, layout: WebResponsiveLayout, cx: &mut Context<Self>) -> Div {
        let details = self
            .dashboard
            .details_visible()
            .then(|| self.details_panel(layout));
        div()
            .flex()
            .gap_3()
            .flex_1()
            .min_h(px(0.0))
            .child(self.table(cx))
            .children(details)
    }

    pub(super) fn table(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let count = self.dashboard.visible_count();
        let list = uniform_list(
            "process-list",
            count,
            cx.processor(move |this: &mut Self, range: Range<usize>, _window, cx| {
                range
                    .filter_map(|index| this.process_row(index, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .h_full()
        .track_scroll(&self.scroll_handle);

        let overlay = if self.dashboard.snapshot().is_none() {
            Some(overlay_text(self.empty_message(), palette().muted))
        } else if count == 0 {
            Some(overlay_text(
                "一致するプロセスがありません".to_string(),
                palette().muted,
            ))
        } else {
            None
        };

        div()
            .id("process-table")
            .role(Role::Table)
            .aria_label("プロセス一覧")
            .aria_row_count(count)
            .aria_column_count(8)
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded_md()
            .border_1()
            .border_color(rgb(palette().surface))
            .overflow_hidden()
            .bg(rgb(palette().base))
            .child(self.table_header(cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .relative()
                    .child(list)
                    .children(overlay),
            )
    }

    pub(super) fn empty_message(&self) -> String {
        if self.live_error.is_some() {
            "エージェントに接続できません（デモへはフォールバックしません）".to_string()
        } else {
            "データを取得しています…".to_string()
        }
    }

    pub(super) fn table_header(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        h_flex()
            .gap_2()
            .h(px(30.0))
            .px_3()
            .flex_shrink_0()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .id("table-header")
            .role(Role::RowGroup)
            .aria_label("プロセス一覧の列見出し")
            .child(
                self.sort_cell("sort-name", "名前", SortKey::Name, cx)
                    .w(px(COL_NAME))
                    .flex_shrink_0(),
            )
            .child(
                div()
                    .id("header-command")
                    .role(Role::ColumnHeader)
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("コマンド"),
            )
            .child(
                self.sort_cell("sort-cpu", "CPU", SortKey::Cpu, cx)
                    .w(px(COL_CPU))
                    .flex_shrink_0(),
            )
            .child(
                self.sort_cell("sort-memory", "メモリ", SortKey::Memory, cx)
                    .w(px(COL_MEMORY))
                    .flex_shrink_0(),
            )
            .child(
                self.sort_cell("sort-pid", "PID", SortKey::Pid, cx)
                    .w(px(COL_PID))
                    .flex_shrink_0(),
            )
            .child(
                self.sort_cell("sort-user", "ユーザー", SortKey::User, cx)
                    .w(px(COL_USER))
                    .flex_shrink_0(),
            )
            .child(
                self.sort_cell("sort-status", "状態", SortKey::Status, cx)
                    .w(px(COL_STATUS))
                    .flex_shrink_0(),
            )
            .child(
                self.sort_cell("sort-threads", "スレッド", SortKey::Threads, cx)
                    .w(px(COL_THREADS))
                    .flex_shrink_0(),
            )
    }

    pub(super) fn sort_cell(
        &self,
        id: &'static str,
        label: &'static str,
        key: SortKey,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let sort = self.dashboard.sort_spec();
        let active = sort.key == key;
        let text = if active {
            format!("{label} {}", sort.direction.arrow())
        } else {
            label.to_string()
        };
        div()
            .id(id)
            .role(Role::ColumnHeader)
            .aria_label(if active {
                format!(
                    "{label} 列で並び替え、現在 {direction}",
                    direction = a11y_sort_direction(sort.direction)
                )
            } else {
                format!("{label} 列で並び替え")
            })
            .flex()
            .items_center()
            .cursor_pointer()
            .text_xs()
            .text_color(rgb(if active {
                on_fill_text_color(palette().blue, palette().mantle)
            } else {
                on_fill_text_color(palette().muted, palette().mantle)
            }))
            .hover(|style| style.text_color(rgb(palette().text)))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.handle_command(Command::SetSortKey(key), cx);
            }))
            .child(text)
    }

    pub(super) fn process_row(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (
            key,
            name,
            command,
            cpu,
            memory,
            pid,
            user,
            status,
            threads,
            selected,
            depth,
            has_children,
        ) = {
            let snapshot = self.dashboard.snapshot()?;
            let row_index = *self.dashboard.visible_indices().get(index)?;
            let depth = self
                .dashboard
                .visible_depths()
                .get(index)
                .copied()
                .unwrap_or(0);
            let has_children = self
                .dashboard
                .visible_has_children()
                .get(index)
                .copied()
                .unwrap_or(false);
            let process = snapshot.processes.get(row_index)?;
            (
                process.key,
                process.name.clone(),
                process.command.clone(),
                process.cpu_percent,
                process.memory_bytes,
                process.key.pid,
                process.user.clone().unwrap_or_else(|| "—".to_string()),
                process.status,
                process.threads.unwrap_or(0),
                self.dashboard.selected_key() == Some(process.key),
                depth,
                has_children,
            )
        };
        let tree_view = self.dashboard.tree_view();
        let collapsed = self.dashboard.is_collapsed(key);
        let indent_px = if tree_view {
            (depth as f32) * 14.0
        } else {
            0.0
        };

        let row_a11y_label = a11y_row_label(&name, status, cpu, memory, pid, selected);

        Some(
            div()
                .id(("proc-row", index))
                .role(Role::Row)
                .aria_label(row_a11y_label)
                .aria_selected(selected)
                .aria_row_index(index + 1)
                .when(tree_view && has_children, |this| {
                    this.aria_expanded(!collapsed)
                })
                .flex()
                .items_center()
                .w_full()
                .h(px(ROW_HEIGHT))
                .px_3()
                .gap_2()
                .cursor_pointer()
                .when(selected, |this| this.bg(rgb(palette().surface)))
                .hover(|style| style.bg(rgb(palette().mantle)))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.handle_command(Command::Select(Some(key)), cx);
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.focus_handle.focus(window, cx);
                        let viewport = window.viewport_size();
                        let (x, y) = clamp_row_menu_position(
                            f32::from(event.position.x),
                            f32::from(event.position.y),
                            f32::from(viewport.width),
                            f32::from(viewport.height),
                        );
                        this.open_row_menu(key, index, x, y, cx);
                    }),
                )
                .child(
                    div()
                        .w(px(COL_NAME))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .overflow_hidden()
                        .when(indent_px > 0.0, |this| this.pl(px(indent_px)))
                        .child(
                            div()
                                .w(px(6.0))
                                .h(px(6.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(rgb(status_color(status))),
                        )
                        .when(tree_view && has_children, |this| {
                            this.child(
                                div()
                                    .id(("tree-toggle", index))
                                    .role(Role::Button)
                                    .aria_label(if collapsed {
                                        "子プロセスを展開"
                                    } else {
                                        "子プロセスを折りたたむ"
                                    })
                                    .aria_expanded(!collapsed)
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_sm()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(
                                        palette().subtext,
                                        palette().surface,
                                    )))
                                    .hover(|style| style.bg(rgb(palette().surface_hi)))
                                    .on_click(cx.listener(move |this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.handle_command(Command::ToggleTreeNode(key), cx);
                                        cx.stop_propagation();
                                    }))
                                    .child(if collapsed { "▸" } else { "▾" }),
                            )
                        })
                        .child(
                            div()
                                .min_w_0()
                                .text_sm()
                                .text_color(rgb(if selected {
                                    palette().text
                                } else {
                                    on_fill_text_color(palette().subtext, palette().surface)
                                }))
                                .truncate()
                                .child(name),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().dim, palette().surface)))
                        .truncate()
                        .child(command),
                )
                .child(
                    div()
                        .w(px(COL_CPU))
                        .flex_shrink_0()
                        .text_sm()
                        .text_color(rgb(on_fill_text_color(
                            usage_color(cpu.min(100.0)),
                            palette().surface,
                        )))
                        .child(format::format_cpu_percent(cpu)),
                )
                .child(
                    div()
                        .w(px(COL_MEMORY))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(
                            palette().subtext,
                            palette().surface,
                        )))
                        .child(format::format_bytes(memory)),
                )
                .child(
                    div()
                        .w(px(COL_PID))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().surface)))
                        .child(pid.to_string()),
                )
                .child(
                    div()
                        .w(px(COL_USER))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(
                            palette().subtext,
                            palette().surface,
                        )))
                        .truncate()
                        .child(user),
                )
                .child(
                    div()
                        .w(px(COL_STATUS))
                        .flex_shrink_0()
                        .child(accessible_pill(
                            ("row-status", index),
                            status.label(),
                            status_color(status),
                            palette().surface,
                            format!("状態: {}", status.label()),
                        )),
                )
                .child(
                    div()
                        .w(px(COL_THREADS))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().surface)))
                        .child(threads.to_string()),
                )
                .into_any_element(),
        )
    }
}
