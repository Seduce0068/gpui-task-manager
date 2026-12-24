//! Process toolbar, virtualised table, grouping headers and rows.

use super::input::{accepts_filter_text_input, ContextMenuState, ContextMenuTarget};
use super::*;

impl TaskManagerApp {
    pub(super) fn toolbar(
        &mut self,
        summary: &Summary,
        layout: ResponsiveLayout,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let editing = self.filter_editing;
        let sort = self.dashboard.sort_spec();
        let active_interval = self.dashboard.interval();

        // 表示は「確定前 + 変換中 + 確定後」の 3 分割。IME 変換中の文字列は
        // 青 + 下線で見せ、Dashboard の絞り込みにはまだ渡さない。
        // 編集中でなければ Dashboard の確定文字列をそのまま表示する。
        let (before, composing, after) = if editing {
            let (before, composing, after) = self.filter_input.display_parts();
            (before.to_string(), composing.to_string(), after.to_string())
        } else {
            (
                self.dashboard.filter_text().to_string(),
                String::new(),
                String::new(),
            )
        };
        let composing_active = !composing.is_empty();
        let field_is_empty = before.is_empty() && composing.is_empty() && after.is_empty();

        let mut field_children: Vec<Div> = Vec::new();
        if field_is_empty {
            field_children.push(div().child("名前・コマンド・ユーザー・PID"));
        } else {
            if !before.is_empty() {
                field_children.push(div().child(before));
            }
            if composing_active {
                field_children.push(
                    div()
                        .text_color(rgb(on_fill_text_color(palette().blue, palette().base)))
                        .underline()
                        .child(composing),
                );
            }
            if !after.is_empty() {
                field_children.push(div().child(after));
            }
        }

        // IME ハンドラは絞り込み編集中だけ、フィルタボックスの bounds に対して登録する。
        // `Window::handle_input` は paint 中に呼ぶのが GPUI の作法。
        let input_view = cx.entity();
        let input_focus_handle = self.focus_handle.clone();

        let filter_box = div()
            .id("filter-box")
            .role(Role::SearchInput)
            .aria_label("プロセスフィルター")
            .aria_keyshortcuts("Control+F")
            .relative()
            .flex()
            .items_center()
            .gap_2()
            .w(px(layout.filter_box_width))
            .h(px(30.0))
            .px_3()
            .rounded_md()
            .bg(rgb(palette().base))
            .border_1()
            .border_color(rgb(if editing {
                palette().blue
            } else {
                palette().surface
            }))
            .cursor_pointer()
            .on_click(cx.listener(|this, _event, window, cx| {
                this.begin_filter_editing(window, cx);
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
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
                        on_fill_text_color(palette().dim, palette().base)
                    } else {
                        palette().text
                    }))
                    .truncate()
                    .children(field_children),
            )
            .when(editing, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().blue, palette().base)))
                        .child(if composing_active { "変換中" } else { "▌" }),
                )
            })
            .when(
                accepts_filter_text_input(editing, self.active_modal()),
                |this| {
                    this.child(
                        canvas(
                            |bounds, _window, _cx| bounds,
                            move |bounds, _prepaint, window, cx| {
                                window.handle_input(
                                    &input_focus_handle,
                                    ElementInputHandler::new(bounds, input_view.clone()),
                                    cx,
                                );
                            },
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                },
            );

        let clear_button = action_button(
            "filter-clear",
            "クリア",
            palette().surface_hi,
            self.dashboard.filter().is_active(),
            cx.listener(|this, _event, window, cx| {
                this.focus_handle.focus(window, cx);
                this.filter_editing = false;
                this.filter_input.clear();
                this.handle_command(Command::ClearFilter, cx);
            }),
        );

        let mut interval_buttons = Vec::new();
        for (millis, label) in [
            (500u64, "0.5s"),
            (1_000, "1s"),
            (2_000, "2s"),
            (5_000, "5s"),
        ] {
            let active = active_interval == Duration::from_millis(millis);
            interval_buttons.push(action_button(
                format!("interval-{millis}"),
                label,
                if active {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.handle_command(Command::SetInterval(Duration::from_millis(millis)), cx);
                }),
            ));
        }

        h_flex()
            .id("toolbar")
            .role(Role::Toolbar)
            .aria_label("フィルターと操作")
            .flex_wrap()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .child(filter_box)
            .child(clear_button)
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "並び: {} {}",
                        sort.key.label(),
                        sort.direction.arrow()
                    )),
            )
            .child(h_flex().items_center().gap_1().children(interval_buttons))
            .child(div().flex_1())
            .child(
                div()
                    .id("toggle-tree")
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
                        // Blue on a surface fill is ~3.18:1 in the light
                        // palette. Use the shared WCAG AA guard, as the
                        // browser shell's filled buttons do.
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
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "表示 {} / 全 {} 件",
                        summary.visible_count, summary.process_count
                    )),
            )
    }

    pub(super) fn table_header(&mut self, cx: &mut Context<Self>) -> Div {
        let sort = self.dashboard.sort_spec();
        let columns: [(&'static str, SortKey, Option<f32>); 7] = [
            ("名前", SortKey::Name, None),
            ("CPU", SortKey::Cpu, Some(COL_CPU)),
            ("メモリ", SortKey::Memory, Some(COL_MEMORY)),
            ("PID", SortKey::Pid, Some(COL_PID)),
            ("ユーザー", SortKey::User, Some(COL_USER)),
            ("状態", SortKey::Status, Some(COL_STATUS)),
            ("スレッド", SortKey::Threads, Some(COL_THREADS)),
        ];
        let mut headers = Vec::new();
        for (index, (label, key, width)) in columns.iter().enumerate() {
            let active = sort.key == *key;
            let text = if active {
                format!("{label}{}", sort.direction.arrow())
            } else {
                (*label).to_string()
            };
            let key = *key;
            let mut cell = div()
                .id(("header", index))
                .flex()
                .items_center()
                .when(is_numeric_column(key), |this| this.justify_end().px_1())
                .cursor_pointer()
                .text_xs()
                .when(active, |this| this.font_weight(FontWeight::SEMIBOLD))
                .text_color(rgb(if active {
                    on_fill_text_color(palette().blue, palette().mantle)
                } else {
                    on_fill_text_color(palette().muted, palette().mantle)
                }))
                .hover(|style| style.text_color(rgb(palette().text)))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.handle_command(Command::SetSortKey(key), cx);
                }))
                .child(text);
            cell = match width {
                Some(width) => cell.w(px(*width)),
                None => cell.flex_1().min_w(px(200.0)),
            };
            headers.push(cell);
        }
        h_flex()
            .w_full()
            .h(px(30.0))
            .px_3()
            .gap_2()
            .items_center()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .children(headers)
    }

    pub(super) fn build_display_rows(&mut self) -> Vec<DisplayRow> {
        let visible_count = self.dashboard.visible_count();
        if !self.group_by_type || self.dashboard.tree_view() {
            return (0..visible_count)
                .map(|visible_index| DisplayRow::Process { visible_index })
                .collect();
        }
        let Some(snap) = self.dashboard.snapshot() else {
            return Vec::new();
        };
        let visible_indices = self.dashboard.visible_indices();
        build_grouped_display_rows(
            &snap.processes,
            visible_indices,
            &mut self.app_icon_cache,
            self.apps_group_collapsed,
            self.bg_group_collapsed,
        )
    }

    pub(super) fn display_row_index_for_visible(&mut self, target_visible_index: usize) -> usize {
        if !self.group_by_type || self.dashboard.tree_view() {
            return target_visible_index;
        }
        let rows = self.build_display_rows();
        if let Some(pos) = rows.iter().position(|row| {
            matches!(
                row,
                DisplayRow::Process { visible_index } if *visible_index == target_visible_index
            )
        }) {
            return pos;
        }
        // Target process is inside a collapsed group: clamp to a valid display row.
        rows.len().saturating_sub(1).min(target_visible_index)
    }

    pub(super) fn table_totals_bar(&mut self) -> Option<Stateful<Div>> {
        let (is_filtered, visible_count, total_process_count, app_totals, bg_totals) =
            collect_table_totals(&self.dashboard, &mut self.app_icon_cache)?;

        let combined_cpu = app_totals.cpu_percent + bg_totals.cpu_percent;
        let combined_mem = app_totals
            .memory_bytes
            .saturating_add(bg_totals.memory_bytes);
        let combined_threads = app_totals.threads.saturating_add(bg_totals.threads);

        let label = format_table_totals_label(is_filtered, visible_count, total_process_count);
        let breakdown =
            format_table_totals_breakdown(app_totals.cpu_percent, bg_totals.cpu_percent);

        let bar_bg = palette().surface;
        let label_fg = on_fill_text_color(
            if is_filtered {
                palette().yellow
            } else {
                palette().text
            },
            bar_bg,
        );
        let value_fg = on_fill_text_color(palette().text, bar_bg);
        let muted_fg = on_fill_text_color(palette().muted, bar_bg);

        Some(
            div()
                .id("table-totals-bar")
                .w_full()
                .h(px(26.0))
                .px_3()
                .flex()
                .items_center()
                .gap_2()
                .bg(rgb(bar_bg))
                .border_b_1()
                .border_color(rgb(palette().surface_hi))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.0))
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(label_fg))
                        .child(label),
                )
                .child(
                    div()
                        .w(px(COL_CPU))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(value_fg))
                        .child(format::format_cpu_percent(combined_cpu)),
                )
                .child(
                    div()
                        .w(px(COL_MEMORY))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(value_fg))
                        .child(format::format_bytes(combined_mem)),
                )
                .child(
                    div()
                        .w(px(COL_PID + COL_USER + COL_STATUS + 16.0))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .truncate()
                        .text_xs()
                        .text_color(rgb(muted_fg))
                        .child(breakdown),
                )
                .child(
                    div()
                        .w(px(COL_THREADS))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .text_color(rgb(muted_fg))
                        .child(combined_threads.to_string()),
                ),
        )
    }

    pub(super) fn process_group_header(
        &self,
        group: ProcessGroup,
        totals: GroupTotals,
        collapsed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = group.label();
        let chevron = if collapsed { "▸" } else { "▾" };
        let header_bg = palette().mantle;
        let label_fg = on_fill_text_color(palette().blue, header_bg);
        let value_fg = on_fill_text_color(palette().text, header_bg);
        let muted_fg = on_fill_text_color(palette().muted, header_bg);
        div()
            .id(group.id())
            .role(Role::Button)
            .aria_label(if collapsed {
                format!("{label} を展開")
            } else {
                format!("{label} を折りたたむ")
            })
            .aria_expanded(!collapsed)
            .w_full()
            .h(px(ROW_HEIGHT))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .bg(rgb(header_bg))
            .hover(|style| style.bg(rgb(palette().surface)))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .on_click(cx.listener(move |this, _event, window, cx| {
                this.focus_handle.focus(window, cx);
                match group {
                    ProcessGroup::Applications => {
                        this.apps_group_collapsed = !this.apps_group_collapsed;
                    }
                    ProcessGroup::Background => {
                        this.bg_group_collapsed = !this.bg_group_collapsed;
                    }
                }
                cx.notify();
            }))
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.0))
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(label_fg))
                    .child(format!("{chevron} {label} ({})", totals.count)),
            )
            .child(
                div()
                    .w(px(COL_CPU))
                    .px_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(value_fg))
                    .child(format::format_cpu_percent(totals.cpu_percent)),
            )
            .child(
                div()
                    .w(px(COL_MEMORY))
                    .px_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(value_fg))
                    .child(format::format_bytes(totals.memory_bytes)),
            )
            .child(div().w(px(COL_PID)).px_1())
            .child(div().w(px(COL_USER)))
            .child(div().w(px(COL_STATUS)))
            .child(
                div()
                    .w(px(COL_THREADS))
                    .px_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .text_xs()
                    .text_color(rgb(muted_fg))
                    .child(totals.threads.to_string()),
            )
            .into_any_element()
    }

    pub(super) fn process_list(&mut self, cx: &mut Context<Self>) -> Div {
        let count = self.dashboard.visible_count();
        let display_rows = self.build_display_rows();
        let display_count = display_rows.len();
        let list = uniform_list(
            "process-list",
            display_count,
            cx.processor(
                move |this: &mut Self, range: std::ops::Range<usize>, _window, cx| {
                    range
                        .filter_map(|index| match display_rows.get(index).copied()? {
                            DisplayRow::GroupHeader {
                                group,
                                totals,
                                collapsed,
                            } => Some(this.process_group_header(group, totals, collapsed, cx)),
                            DisplayRow::Process { visible_index } => {
                                this.process_row(visible_index, cx)
                            }
                        })
                        .collect::<Vec<_>>()
                },
            ),
        )
        .h_full()
        .track_scroll(&self.scroll_handle);

        let overlay = if self.probe_unavailable {
            // Reuse the shared failure message from the status bar so the error
            // is explicit and the wording stays aligned with `main.rs`.
            self.dashboard
                .status()
                .map(|status| overlay_text(self.display(&status.text), palette().red))
        } else if self.dashboard.snapshot().is_none() {
            Some(overlay_text(
                "システム情報を取得しています…",
                palette().muted,
            ))
        } else if count == 0 {
            Some(overlay_text(
                "一致するプロセスがありません",
                palette().muted,
            ))
        } else {
            None
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .bg(rgb(palette().base))
            .child(list)
            .children(overlay)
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
                process.threads,
                self.dashboard.selected_key() == Some(process.key),
                depth,
                has_children,
            )
        };

        let tree_view = self.dashboard.tree_view();
        let collapsed = self.dashboard.is_collapsed(key);
        let resolved_icon = self
            .show_app_icons
            .then(|| self.app_icon_cache.lookup(&name, &command));
        let user = self.display(&user);
        let command = self.display(&command);
        let name = self.display(&name);
        let indent_px = if tree_view {
            (depth as f32) * 14.0
        } else {
            0.0
        };
        let row_bg = if selected {
            palette().surface
        } else {
            palette().base
        };
        let cpu_tint = cpu_cell_bg(cpu, selected);
        let cpu_bg = cpu_tint.unwrap_or(row_bg);
        let mem_tint = memory_cell_bg(memory, selected);
        let mem_bg = mem_tint.unwrap_or(row_bg);
        let status_cell = if status_uses_pill(status) {
            div().w(px(COL_STATUS)).flex().items_center().child(pill(
                status.label(),
                status_color(status),
                palette().surface,
            ))
        } else {
            div()
                .w(px(COL_STATUS))
                .flex()
                .items_center()
                .px_2()
                .text_xs()
                .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                .child(status.label())
        };

        Some(
            div()
                .id(("row", index))
                .flex()
                .items_center()
                .w_full()
                .h(px(ROW_HEIGHT))
                .px_3()
                .gap_2()
                .cursor_pointer()
                .when(selected, |this| this.bg(rgb(palette().surface)))
                .when(!selected, |this| {
                    this.hover(|style| style.bg(rgb(palette().mantle)))
                })
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.context_menu = None;
                    this.handle_command(Command::Select(Some(key)), cx);
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener({
                        let row_name = name.clone();
                        let row_command = command.clone();
                        move |this, event: &MouseDownEvent, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.handle_command(Command::Select(Some(key)), cx);
                            this.context_menu = Some(ContextMenuState {
                                target: ContextMenuTarget::Process {
                                    key,
                                    pid,
                                    name: row_name.clone(),
                                    command: row_command.clone(),
                                },
                                position: event.position,
                            });
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.0))
                        .flex()
                        .items_center()
                        .gap_2()
                        .overflow_hidden()
                        .when(indent_px > 0.0, |this| this.pl(px(indent_px)))
                        .child(if let Some(icon) = resolved_icon {
                            let accent = app_icon_color(icon.category);
                            let glyph_fg = on_fill_text_color(accent, palette().surface);
                            let glyph = icon.category.glyph();
                            if let Some(path) = icon.icon_path {
                                div()
                                    .id(("app-icon", index))
                                    .aria_label(icon.category.label())
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(path)
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .object_fit(ObjectFit::Contain)
                                            .with_fallback(move || {
                                                div()
                                                    .w(px(18.0))
                                                    .h(px(18.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded_sm()
                                                    .bg(rgb(palette().surface))
                                                    .border_1()
                                                    .border_color(rgb(status_color(status)))
                                                    .text_xs()
                                                    .text_color(rgb(glyph_fg))
                                                    .child(glyph)
                                                    .into_any_element()
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .id(("app-icon", index))
                                    .aria_label(icon.category.label())
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_sm()
                                    .bg(rgb(palette().surface))
                                    .border_1()
                                    .border_color(rgb(status_color(status)))
                                    .overflow_hidden()
                                    .text_xs()
                                    .text_color(rgb(glyph_fg))
                                    .child(glyph)
                                    .into_any_element()
                            }
                        } else {
                            div()
                                .w(px(6.0))
                                .h(px(6.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(rgb(status_color(status)))
                                .into_any_element()
                        })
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
                                    .text_color(rgb(on_fill_text_color(palette().subtext, row_bg)))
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
                                .text_sm()
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(rgb(on_fill_text_color(palette().text, row_bg)))
                                .max_w(px(200.0))
                                .truncate()
                                .child(name),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(palette().dim, row_bg)))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(command),
                        ),
                )
                .child(
                    div()
                        .w(px(COL_CPU))
                        .h(px(ROW_HEIGHT - 6.0))
                        .px_1()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_end()
                        .when_some(cpu_tint, |this, tint| this.bg(rgb(tint)))
                        .text_sm()
                        .when(cpu >= CPU_ELEVATED_PERCENT, |this| {
                            this.font_weight(FontWeight::SEMIBOLD)
                        })
                        // `f32::min(NaN, 100.0)` returns 100.0 (red) while the
                        // label shows 0.0%; cpu_cell_color already handles NaN.
                        .text_color(rgb(on_fill_text_color(cpu_cell_color(cpu), cpu_bg)))
                        .child(format::format_cpu_percent(cpu)),
                )
                .child(
                    div()
                        .w(px(COL_MEMORY))
                        .h(px(ROW_HEIGHT - 6.0))
                        .px_1()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_end()
                        .when_some(mem_tint, |this, tint| this.bg(rgb(tint)))
                        .text_sm()
                        .when(memory >= MEMORY_ELEVATED_BYTES, |this| {
                            this.font_weight(FontWeight::SEMIBOLD)
                        })
                        .text_color(rgb(on_fill_text_color(memory_usage_color(memory), mem_bg)))
                        .child(format::format_bytes(memory)),
                )
                .child(
                    div()
                        .w(px(COL_PID))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                        .child(pid.to_string()),
                )
                .child(
                    div()
                        .w(px(COL_USER))
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().subtext, row_bg)))
                        .truncate()
                        .child(user),
                )
                .child(status_cell)
                .child(
                    div()
                        .w(px(COL_THREADS))
                        .px_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                        .child(
                            threads
                                .map(|threads| threads.to_string())
                                .unwrap_or_else(|| "—".to_string()),
                        ),
                )
                .into_any_element(),
        )
    }
}

pub(super) fn format_table_totals_label(
    is_filtered: bool,
    visible_count: usize,
    total_count: usize,
) -> String {
    if is_filtered {
        format!("絞り込み合計 ({visible_count}/{total_count})")
    } else {
        format!("全プロセス合計 ({total_count})")
    }
}

pub(super) fn format_table_totals_breakdown(app_cpu: f32, bg_cpu: f32) -> String {
    format!(
        "アプリ {} / バック {}",
        format::format_cpu_percent(app_cpu),
        format::format_cpu_percent(bg_cpu)
    )
}

/// Classifies each process in `processes` as foreground (`true`) or background
/// (`false`), excluding zombies, helper/daemon processes, child processes of
/// an already-foreground instance of the same application, and duplicate
/// reparented helper instances sharing the same application identity.
pub(super) fn classify_foreground_apps(
    processes: &[tm_core::ProcessSnapshot],
    app_icon_cache: &mut crate::app_icons::AppIconCache,
) -> Vec<bool> {
    let mut is_candidate = Vec::with_capacity(processes.len());
    let mut identities = Vec::with_capacity(processes.len());
    let mut by_pid: std::collections::HashMap<u32, (Option<u32>, usize)> =
        std::collections::HashMap::with_capacity(processes.len());

    for (idx, proc) in processes.iter().enumerate() {
        let candidate = proc.status != tm_core::ProcessStatus::Zombie
            && app_icon_cache
                .lookup(&proc.name, &proc.command)
                .is_foreground_app();
        is_candidate.push(candidate);
        identities.push(crate::app_icons::app_identity(&proc.name, &proc.command));
        by_pid.insert(proc.key.pid, (proc.parent_pid, idx));
    }

    let mut result = is_candidate.clone();
    for (idx, proc) in processes.iter().enumerate() {
        if !is_candidate[idx] {
            continue;
        }
        let my_id = &identities[idx];
        let mut cursor = proc.parent_pid;
        for _ in 0..16 {
            let Some(parent_pid) = cursor else {
                break;
            };
            if parent_pid == 0 || parent_pid == proc.key.pid {
                break;
            }
            let Some(&(grandparent_pid, parent_idx)) = by_pid.get(&parent_pid) else {
                break;
            };
            if is_candidate[parent_idx] && identities[parent_idx] == *my_id {
                result[idx] = false;
                break;
            }
            cursor = grandparent_pid;
        }
    }

    let mut seen_primary: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (idx, proc) in processes.iter().enumerate() {
        if !result[idx] {
            continue;
        }
        let id = &identities[idx];
        if let Some(&prev_idx) = seen_primary.get(id) {
            if proc.key.pid < processes[prev_idx].key.pid {
                result[prev_idx] = false;
                seen_primary.insert(id.clone(), idx);
            } else {
                result[idx] = false;
            }
        } else {
            seen_primary.insert(id.clone(), idx);
        }
    }

    result
}

pub(super) fn build_grouped_display_rows(
    processes: &[tm_core::ProcessSnapshot],
    visible_indices: &[usize],
    app_icon_cache: &mut crate::app_icons::AppIconCache,
    apps_collapsed: bool,
    bg_collapsed: bool,
) -> Vec<DisplayRow> {
    let is_foreground = classify_foreground_apps(processes, app_icon_cache);
    let mut apps = Vec::new();
    let mut background = Vec::new();
    let mut app_totals = GroupTotals::default();
    let mut bg_totals = GroupTotals::default();
    for (visible_index, &row_index) in visible_indices.iter().enumerate() {
        let Some(proc) = processes.get(row_index) else {
            continue;
        };
        if is_foreground.get(row_index).copied().unwrap_or(false) {
            apps.push(visible_index);
            app_totals.add_process(proc.cpu_percent, proc.memory_bytes, proc.threads);
        } else {
            background.push(visible_index);
            bg_totals.add_process(proc.cpu_percent, proc.memory_bytes, proc.threads);
        }
    }
    let mut rows = Vec::with_capacity(visible_indices.len() + 2);
    if !apps.is_empty() {
        rows.push(DisplayRow::GroupHeader {
            group: ProcessGroup::Applications,
            totals: app_totals,
            collapsed: apps_collapsed,
        });
        if !apps_collapsed {
            rows.extend(
                apps.into_iter()
                    .map(|visible_index| DisplayRow::Process { visible_index }),
            );
        }
    }
    if !background.is_empty() {
        rows.push(DisplayRow::GroupHeader {
            group: ProcessGroup::Background,
            totals: bg_totals,
            collapsed: bg_collapsed,
        });
        if !bg_collapsed {
            rows.extend(
                background
                    .into_iter()
                    .map(|visible_index| DisplayRow::Process { visible_index }),
            );
        }
    }
    rows
}

pub(super) fn accumulate_group_totals(
    processes: &[tm_core::ProcessSnapshot],
    app_icon_cache: &mut crate::app_icons::AppIconCache,
) -> (GroupTotals, GroupTotals) {
    let is_foreground = classify_foreground_apps(processes, app_icon_cache);
    let mut app_totals = GroupTotals::default();
    let mut bg_totals = GroupTotals::default();
    for (idx, proc) in processes.iter().enumerate() {
        if is_foreground[idx] {
            app_totals.add_process(proc.cpu_percent, proc.memory_bytes, proc.threads);
        } else {
            bg_totals.add_process(proc.cpu_percent, proc.memory_bytes, proc.threads);
        }
    }
    (app_totals, bg_totals)
}

pub(super) fn collect_table_totals(
    dashboard: &Dashboard,
    app_icon_cache: &mut crate::app_icons::AppIconCache,
) -> Option<(bool, usize, usize, GroupTotals, GroupTotals)> {
    let snap = dashboard.snapshot()?;
    let total_process_count = snap.processes.len();
    let is_filtered = dashboard.filter().is_active();
    let visible_indices = dashboard.visible_indices();
    let visible_count = visible_indices.len();

    let (app_totals, bg_totals) = if is_filtered {
        let is_foreground = classify_foreground_apps(&snap.processes, app_icon_cache);
        let mut apps = GroupTotals::default();
        let mut bg = GroupTotals::default();
        for &row_index in visible_indices {
            let Some(proc) = snap.processes.get(row_index) else {
                continue;
            };
            if is_foreground.get(row_index).copied().unwrap_or(false) {
                apps.add_process(proc.cpu_percent, proc.memory_bytes, proc.threads);
            } else {
                bg.add_process(proc.cpu_percent, proc.memory_bytes, proc.threads);
            }
        }
        (apps, bg)
    } else {
        accumulate_group_totals(&snap.processes, app_icon_cache)
    };

    Some((
        is_filtered,
        visible_count,
        total_process_count,
        app_totals,
        bg_totals,
    ))
}
