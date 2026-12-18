//! Process toolbar, virtualised table, grouping headers, rows and details panel.

use super::input::{accepts_filter_text_input, ContextMenuState, ContextMenuTarget, FocusRegion};
use super::runtime::now_unix_secs;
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
        let mut apps = Vec::new();
        let mut background = Vec::new();
        let mut app_totals = GroupTotals::default();
        let mut bg_totals = GroupTotals::default();
        for visible_index in 0..visible_count {
            let proc_info = self.dashboard.snapshot().and_then(|snap| {
                let row_index = *self.dashboard.visible_indices().get(visible_index)?;
                let proc = snap.processes.get(row_index)?;
                Some((
                    proc.name.clone(),
                    proc.command.clone(),
                    proc.cpu_percent,
                    proc.memory_bytes,
                    proc.threads,
                ))
            });
            let (is_app, cpu_percent, memory_bytes, threads) = match proc_info {
                Some((name, command, cpu, mem, threads)) => (
                    self.app_icon_cache
                        .lookup(&name, &command)
                        .is_foreground_app(),
                    cpu,
                    mem,
                    threads,
                ),
                None => (false, 0.0, 0, None),
            };
            if is_app {
                apps.push(visible_index);
                app_totals.add_process(cpu_percent, memory_bytes, threads);
            } else {
                background.push(visible_index);
                bg_totals.add_process(cpu_percent, memory_bytes, threads);
            }
        }
        let mut rows = Vec::with_capacity(visible_count + 2);
        if !apps.is_empty() {
            rows.push(DisplayRow::GroupHeader {
                label: "アプリケーション",
                totals: app_totals,
            });
            rows.extend(
                apps.into_iter()
                    .map(|visible_index| DisplayRow::Process { visible_index }),
            );
        }
        if !background.is_empty() {
            rows.push(DisplayRow::GroupHeader {
                label: "バックグラウンド プロセス",
                totals: bg_totals,
            });
            rows.extend(
                background
                    .into_iter()
                    .map(|visible_index| DisplayRow::Process { visible_index }),
            );
        }
        rows
    }

    pub(super) fn display_row_index_for_visible(&mut self, target_visible_index: usize) -> usize {
        if !self.group_by_type || self.dashboard.tree_view() {
            return target_visible_index;
        }
        let rows = self.build_display_rows();
        rows.iter()
            .position(|row| {
                matches!(
                    row,
                    DisplayRow::Process { visible_index } if *visible_index == target_visible_index
                )
            })
            .unwrap_or(target_visible_index)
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
        label: &'static str,
        totals: GroupTotals,
    ) -> AnyElement {
        let header_bg = palette().mantle;
        let label_fg = on_fill_text_color(palette().blue, header_bg);
        let value_fg = on_fill_text_color(palette().text, header_bg);
        let muted_fg = on_fill_text_color(palette().muted, header_bg);
        div()
            .w_full()
            .h(px(ROW_HEIGHT))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(rgb(header_bg))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.0))
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(label_fg))
                    .child(format!("{label} ({})", totals.count)),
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
                            DisplayRow::GroupHeader { label, totals } => {
                                Some(this.process_group_header(label, totals))
                            }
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
                self.display(&process.name),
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
                            let badge = div()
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
                                .overflow_hidden();
                            if let Some(path) = icon.icon_path {
                                badge
                                    .child(
                                        img(path)
                                            .w(px(14.0))
                                            .h(px(14.0))
                                            .object_fit(ObjectFit::Contain)
                                            .with_fallback(move || {
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(glyph_fg))
                                                    .child(glyph)
                                                    .into_any_element()
                                            }),
                                    )
                                    .into_any_element()
                            } else {
                                badge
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

    pub(super) fn details_panel(
        &mut self,
        layout: ResponsiveLayout,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.dashboard.selected_process().cloned();
        let platform = self.dashboard.platform_info();
        let supports_control = platform.supports_process_control;
        let mut content = v_flex().gap_2();

        match selected {
            Some(process) => {
                let key = process.key;
                let protected = self.dashboard.is_protected(key);
                let now = self
                    .dashboard
                    .snapshot()
                    .map(|snapshot| snapshot.sampled_at.as_secs())
                    .unwrap_or_else(now_unix_secs);
                content = content
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(self.display(&process.name)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(pill(
                                process.status.label(),
                                status_color(process.status),
                                palette().surface,
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(
                                        palette().muted,
                                        palette().mantle,
                                    )))
                                    .child(format!("PID {}", process.key.pid)),
                            ),
                    )
                    .child(kv(
                        "ユーザー",
                        self.display(&process.user.clone().unwrap_or_else(|| "—".to_string())),
                    ))
                    .child(kv(
                        "起動から",
                        format::format_process_age(now, process.key.start_time_secs),
                    ))
                    .child(kv(
                        "スレッド",
                        process
                            .threads
                            .map(|threads| threads.to_string())
                            .unwrap_or_else(|| "—".to_string()),
                    ))
                    .child(kv(
                        "メモリ",
                        format!(
                            "{} / {}",
                            format::format_bytes(process.memory_bytes),
                            format::format_bytes(process.virtual_memory_bytes)
                        ),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                            .child("コマンド"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().subtext))
                            .child(self.display(&process.command)),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(palette().surface)))
                    .child(section_title("シグナル"))
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(action_button(
                                        "signal-term",
                                        "終了",
                                        palette().blue,
                                        signal_enabled(platform, protected, Signal::Terminate),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Terminate,
                                                },
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(action_button(
                                        "signal-kill",
                                        "強制終了",
                                        palette().red,
                                        signal_enabled(platform, protected, Signal::Kill),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Kill,
                                                },
                                                cx,
                                            );
                                        }),
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(action_button(
                                        "signal-stop",
                                        "一時停止",
                                        palette().yellow,
                                        signal_enabled(platform, protected, Signal::Stop),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Stop,
                                                },
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(action_button(
                                        "signal-cont",
                                        "再開",
                                        palette().green,
                                        signal_enabled(platform, protected, Signal::Continue),
                                        cx.listener(move |this, _event, window, cx| {
                                            this.focus_handle.focus(window, cx);
                                            this.handle_command(
                                                Command::RequestSignal {
                                                    key,
                                                    signal: Signal::Continue,
                                                },
                                                cx,
                                            );
                                        }),
                                    )),
                            ),
                    )
                    .when(
                        supports_control
                            && (!platform.supports_signal(Signal::Stop)
                                || !platform.supports_signal(Signal::Continue)),
                        |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(
                                        palette().yellow,
                                        palette().mantle,
                                    )))
                                    .child("この OS では一時停止 / 再開は利用できません"),
                            )
                        },
                    )
                    .when(!supports_control, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().yellow,
                                    palette().mantle,
                                )))
                                .child("この環境は読み取り専用です（デモ / ブラウザ）"),
                        )
                    })
                    .when(protected, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().yellow,
                                    palette().mantle,
                                )))
                                .child("PID 1 と自分自身は保護されています"),
                        )
                    });
            }
            None => {
                content = content.child(
                    div()
                        .text_sm()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child("行を選択すると詳細を表示します"),
                );
            }
        }
        // cgroup グルーピングは読み取り専用。既存の詳細セクションを消さず、
        // ラベルと件数だけを追加する（R1-I12）。
        content = content.child(section_title("cgroup グループ"));
        let groups = self.dashboard.cgroup_groups();
        if groups.is_empty() {
            content = content.child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("cgroup 情報なし"),
            );
        } else {
            for group in groups {
                content = content.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text))
                        .child(cgroup_group_text(&group.label, group.members.len())),
                );
            }
        }
        content = content.child(section_title("センサー / 温度"));
        let components = self
            .dashboard
            .snapshot()
            .map(|s| s.components.as_slice())
            .unwrap_or(&[]);
        if components.is_empty() {
            content = content.child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("センサーなし"),
            );
        } else {
            for component in components {
                let mut value = component
                    .temperature_c
                    .map(|t| format!("{t:.0}°C"))
                    .unwrap_or_else(|| "—".to_string());
                if let Some(max) = component.max_c {
                    value.push_str(&format!(" / max {max:.0}°C"));
                }
                if let Some(critical) = component.critical_c {
                    value.push_str(&format!(" / crit {critical:.0}°C"));
                }
                let label = if component.label.is_empty() {
                    "センサー".to_string()
                } else {
                    component.label.clone()
                };
                content = content.child(kv(label, value));
            }
        }
        v_flex()
            .id("details-panel")
            .role(Role::Region)
            .aria_label("プロセス詳細")
            .w(px(layout.details_width))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(palette().mantle))
            .border_1()
            .border_color(rgb(if self.focus_region == FocusRegion::Details {
                palette().blue
            } else {
                palette().surface
            }))
            .p_4()
            .gap_3()
            .child(section_title("プロセス詳細"))
            .child(
                div()
                    .id("details-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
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

pub(super) fn accumulate_group_totals<'a>(
    processes: impl IntoIterator<Item = &'a tm_core::ProcessSnapshot>,
    app_icon_cache: &mut crate::app_icons::AppIconCache,
) -> (GroupTotals, GroupTotals) {
    let mut app_totals = GroupTotals::default();
    let mut bg_totals = GroupTotals::default();
    for proc in processes {
        if app_icon_cache
            .lookup(&proc.name, &proc.command)
            .is_foreground_app()
        {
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
        accumulate_group_totals(
            visible_indices
                .iter()
                .filter_map(|&row_index| snap.processes.get(row_index)),
            app_icon_cache,
        )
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
