//! Root shell rendering: chrome bars, main area, status bar and Render impl.

use super::input::{
    ActiveModal, ContextMenuState, ContextMenuTarget, FocusRegion, TabContextAction,
};
use super::runtime::{cached_summary, display_for_dashboard};
use super::*;

impl TaskManagerApp {
    /// Returns a display string with local identifiers redacted when
    /// `--redact` / `TM_REDACT=1` is active (used for public screenshots).
    pub(super) fn display(&self, value: &str) -> String {
        display_for_dashboard(&self.dashboard, self.redact, value)
    }

    pub(super) fn summary(&mut self) -> Arc<Summary> {
        cached_summary(&mut self.summary_cache, &self.dashboard, self.redact)
    }

    pub(super) fn top_bar(&mut self, summary: &Summary, cx: &mut Context<Self>) -> Stateful<Div> {
        let paused = summary.paused;
        let pause_label = if paused { "再開" } else { "一時停止" };
        let pause_color = if paused {
            palette().green
        } else {
            palette().blue
        };
        h_flex()
            .id("top-bar")
            .role(Role::Banner)
            .aria_label("システム概要バー")
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .px_4()
            .py_2()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(palette().text))
                            .child("GPUI Task Manager"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                            .child(format!("{} · {}", summary.hostname, summary.kernel)),
                    )
                    .when(self.demo_mode, |this| {
                        this.child(pill("DEMO", palette().base, palette().yellow))
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_2()
                    .child(action_button(
                        "pause-toggle",
                        pause_label,
                        pause_color,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            let paused = !this.dashboard.paused();
                            this.handle_command(Command::SetPaused(paused), cx);
                        }),
                    ))
                    .child(action_button(
                        "toggle-chart-style",
                        self.chart_style.button_label(),
                        if self.chart_style == ChartStyle::Pie {
                            palette().blue
                        } else {
                            palette().surface_hi
                        },
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.chart_style = this.chart_style.toggle();
                            this.save_settings();
                            cx.notify();
                        }),
                    ))
                    .child(action_button(
                        "toggle-details",
                        "詳細",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.handle_command(Command::ToggleDetails, cx);
                        }),
                    ))
                    .child(action_button(
                        "show-settings",
                        "設定",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.open_settings(cx);
                        }),
                    ))
                    .child(action_button(
                        "show-help",
                        "ヘルプ",
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.open_help(cx);
                        }),
                    ))
                    .child(action_button(
                        "toggle-theme",
                        crate::theme::theme().next().label(),
                        palette().surface_hi,
                        true,
                        cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            let new_theme = crate::theme::theme().next();
                            crate::theme::set_theme(new_theme);
                            this.save_settings();
                            cx.notify();
                        }),
                    )),
            )
    }

    pub(super) fn tab_bar(&mut self, cx: &mut Context<Self>) -> Stateful<Div> {
        let active_index = self.tabs.active_index();
        let can_add = self.tabs.can_add();
        let tab_items: Vec<(usize, String, bool, bool, bool, bool)> = self
            .tabs
            .tabs()
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let is_active = index == active_index;
                let has_filter = if is_active {
                    self.dashboard.filter().is_active()
                } else {
                    !tab.filter.is_empty()
                };
                let is_tree = if is_active {
                    self.dashboard.tree_view()
                } else {
                    tab.tree_view
                };
                (
                    index,
                    tab.title.clone(),
                    is_active,
                    self.tabs.can_close(index),
                    has_filter,
                    is_tree,
                )
            })
            .collect();

        let mut strip = h_flex()
            .id("view-tab-bar")
            .role(Role::TabList)
            .aria_label("ビュータブ")
            .items_center()
            .gap_1()
            .px_3()
            .py_1()
            .bg(rgb(palette().mantle))
            .border_b_1()
            .border_color(rgb(palette().surface))
            .overflow_hidden();

        for (index, title, is_active, can_close, has_filter, is_tree) in tab_items {
            let tab_bg = if is_active {
                palette().base
            } else {
                palette().surface
            };
            let tab_border = if is_active {
                palette().blue
            } else {
                palette().surface_hi
            };
            let tab_fg = on_fill_text_color(
                if is_active {
                    palette().text
                } else {
                    palette().subtext
                },
                tab_bg,
            );
            let badge_fg = on_fill_text_color(palette().blue, tab_bg);

            let mut tab_el = h_flex()
                .id(("view-tab", index))
                .role(Role::Tab)
                .aria_label(title.clone())
                .items_center()
                .gap_1()
                .px_2()
                .py(px(3.0))
                .rounded_sm()
                .bg(rgb(tab_bg))
                .border_1()
                .border_color(rgb(tab_border))
                .cursor_pointer()
                .when(!is_active, |this| {
                    this.hover(|style| style.bg(rgb(palette().surface_hi)))
                })
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.select_tab(index, cx);
                }))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _event, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.run_tab_context_action(index, TabContextAction::Close, cx);
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.focus_handle.focus(window, cx);
                        this.context_menu = Some(ContextMenuState {
                            target: ContextMenuTarget::Tab { index },
                            position: event.position,
                        });
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(rgb(tab_fg))
                        .child(title),
                );

            if has_filter {
                tab_el = tab_el.child(div().text_xs().text_color(rgb(badge_fg)).child("·絞込"));
            }
            if is_tree {
                tab_el = tab_el.child(div().text_xs().text_color(rgb(badge_fg)).child("·木"));
            }
            if can_close {
                tab_el = tab_el.child(
                    div()
                        .id(("view-tab-close", index))
                        .role(Role::Button)
                        .aria_label("タブを閉じる")
                        .px(px(3.0))
                        .rounded_sm()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, tab_bg)))
                        .hover(|style| style.bg(rgb(palette().surface_hi)))
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.run_tab_context_action(index, TabContextAction::Close, cx);
                            cx.stop_propagation();
                        }))
                        .child("×"),
                );
            }
            strip = strip.child(tab_el);
        }

        let add_bg = palette().surface;
        let add_fg = on_fill_text_color(
            if can_add {
                palette().text
            } else {
                palette().muted
            },
            add_bg,
        );
        strip.child(
            div()
                .id("view-tab-add")
                .role(Role::Button)
                .aria_label("新しいタブを追加")
                .px_2()
                .py(px(3.0))
                .rounded_sm()
                .bg(rgb(add_bg))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(add_fg))
                .when(can_add, |this| {
                    this.cursor_pointer()
                        .hover(|style| style.bg(rgb(palette().surface_hi)))
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.add_new_tab(cx);
                        }))
                })
                .child("+"),
        )
    }
}

impl TaskManagerApp {
    pub(super) fn main_area(&mut self, layout: ResponsiveLayout, cx: &mut Context<Self>) -> Div {
        let header = self.table_header(cx);
        let totals_bar = self.table_totals_bar();
        let list = self.process_list(cx);
        let details = if self.dashboard.details_visible() {
            Some(self.details_panel(layout, cx))
        } else {
            None
        };
        div()
            .flex()
            .flex_row()
            .items_stretch()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(
                v_flex()
                    .id("process-table-region")
                    .role(Role::Region)
                    .aria_label("プロセス一覧")
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .border_1()
                    .border_color(rgb(if self.focus_region == FocusRegion::Table {
                        palette().blue
                    } else {
                        palette().base
                    }))
                    .child(header)
                    .children(totals_bar)
                    .child(list),
            )
            .children(details)
    }

    pub(super) fn status_bar(&self, summary: &Summary) -> Stateful<Div> {
        let platform = self.dashboard.platform_info().label();
        let status = self.dashboard.status().cloned();
        let left = h_flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
            .child(platform)
            .child(
                div()
                    .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                    .child("|"),
            )
            .child(if summary.paused {
                "一時停止中".to_string()
            } else {
                format!("更新間隔 {} ms", summary.interval_ms)
            })
            .child(
                div()
                    .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                    .child("|"),
            )
            .child(match summary.sampled_at {
                Some(sampled_at) => format!("最終更新 {}", format_clock(sampled_at.as_secs())),
                None => "最終更新 —".to_string(),
            })
            .child(
                div()
                    .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                    .child("|"),
            )
            .child(power_summary_text(self.dashboard.snapshot()));
        let right = match status {
            Some(status) => div()
                .text_xs()
                .text_color(rgb(if status.is_error {
                    on_fill_text_color(palette().red, palette().mantle)
                } else {
                    on_fill_text_color(palette().green, palette().mantle)
                }))
                .truncate()
                // Status text may carry probe/control errors with local paths
                // or identifiers; redact it like every other display string.
                .child(self.display(&status.text))
                .into_any_element(),
            None if self.filter_editing => div()
                .text_xs()
                .text_color(rgb(on_fill_text_color(palette().blue, palette().mantle)))
                .child("日本語 IME 入力可（変換中は青+下線）· Enter で終了 · Esc で解除")
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                .child("↑↓ 選択 · Space 一時停止 · Ctrl+F 検索 · Ctrl+K 終了 · F1 ヘルプ")
                .into_any_element(),
        };
        h_flex()
            .id("status-bar")
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .h(px(26.0))
            .bg(rgb(palette().mantle))
            .border_t_1()
            .border_color(rgb(palette().surface))
            .child(left)
            .child(
                div()
                    .id("status-message")
                    .role(Role::Status)
                    .aria_label("ステータスメッセージ")
                    .child(right),
            )
    }
}

impl Render for TaskManagerApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar_width = if self.sidebar_collapsed {
            SIDEBAR_WIDTH_COLLAPSED
        } else {
            SIDEBAR_WIDTH_EXPANDED
        };
        let content_width = (f32::from(window.viewport_size().width) - sidebar_width).max(0.0);
        let layout = responsive_layout(content_width);
        let summary = self.summary();
        let top = self.top_bar(&summary, cx);
        let sidebar = self.sidebar(&summary, cx);
        let body = match self.nav_section {
            NavSection::Processes => {
                let tabs = self.tab_bar(cx);
                let overview = self.overview(&summary, layout);
                let toolbar = self.toolbar(&summary, layout, cx);
                let main = self.main_area(layout, cx);
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(tabs)
                    .child(overview)
                    .child(toolbar)
                    .child(main)
            }
            NavSection::Performance => v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(self.performance_view(&summary)),
            NavSection::Storage => v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(self.storage_view(&summary)),
            NavSection::Network => v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(self.network_view(&summary)),
        };
        let status = self.status_bar(&summary);
        let context_menu = self.context_menu_overlay(window, cx);
        let modal = match self.active_modal() {
            Some(ActiveModal::ConfirmKill) => self.kill_dialog(cx),
            Some(ActiveModal::Settings) => self.settings_overlay(cx),
            Some(ActiveModal::Help) => self.help_overlay(cx),
            None => None,
        };

        div()
            .id("task-manager-root")
            .role(Role::Main)
            .aria_label("GPUI Task Manager")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(palette().base))
            .text_color(rgb(palette().text))
            .child(top)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(sidebar)
                    .child(body),
            )
            .child(status)
            .children(context_menu)
            .children(modal)
    }
}
