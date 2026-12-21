//! Modal overlays: kill confirmation, help, settings and context menu.

use super::input::{
    clamp_menu_position, ContextMenuTarget, FocusRegion, ProcessContextAction, TabContextAction,
};
use super::*;

impl TaskManagerApp {
    pub(super) fn kill_dialog(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let pending = self.dashboard.pending_kill().cloned()?;
        let age = self
            .dashboard
            .snapshot()
            .map(|snapshot| {
                format::format_process_age(
                    snapshot.sampled_at.as_secs(),
                    pending.key.start_time_secs,
                )
            })
            .unwrap_or_else(|| "—".to_string());
        let user = self.display(pending.user.as_deref().unwrap_or("—"));
        let command = self.display(&pending.command);
        let (color, label) = match pending.signal {
            Signal::Kill => (palette().red, "強制終了"),
            Signal::Terminate => (palette().red, "終了"),
            Signal::Stop => (palette().yellow, "一時停止"),
            Signal::Continue => (palette().green, "再開"),
        };
        // R2X-P4: keep the stable label for DOM hooks, but state what Windows
        // actually does (`taskkill /F`) before the user confirms.
        let terminate_is_forceful = pending.signal == Signal::Terminate
            && !Signal::terminate_is_graceful_on(&self.dashboard.platform_info().os);
        Some(
            div()
                .id("kill-overlay")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                // Guarantee that clicks never reach the process table behind
                // the modal (review s10): `occlude` is GPUI's explicit
                // hitbox-blocking API, unlike the no-op listener alone.
                .occlude()
                .on_click(cx.listener(|_this, _event, _window, _cx| {}))
                .child(
                    v_flex()
                        .id("kill-dialog")
                        .role(Role::AlertDialog)
                        .aria_label("プロセス終了の確認")
                        .w(px(470.0))
                        .p_5()
                        .gap_3()
                        .rounded_lg()
                        .bg(rgb(palette().mantle))
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .shadow_lg()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(FontWeight::BOLD)
                                .child("プロセスの操作確認"),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(palette().subtext))
                                .child(format!(
                                    "「{}」（PID {} / ユーザー {} / 起動から {}）に {} を送信します。",
                                    self.display(&pending.name),
                                    pending.key.pid,
                                    user,
                                    age,
                                    pending.signal.label()
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                                .child("コマンド（対象確認用）"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().subtext))
                                .max_h(px(80.0))
                                .overflow_hidden()
                                .child(command),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                                .child(
                                    format!(
                                        "{} Enter でキャンセル、Ctrl+Enter または「{}」ボタンで確定します。",
                                        pending.confirmation_note, label
                                    ),
                                ),
                        )
                        .when(terminate_is_forceful, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(palette().yellow, palette().mantle)))
                                    .child("この OS では「終了」も強制終了 (taskkill /F) として実行されます。"),
                            )
                        })
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(action_button(
                                    "kill-cancel",
                                    "キャンセル",
                                    palette().surface_hi,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.handle_command(Command::CancelKill, cx);
                                    }),
                                ))
                                .child(action_button(
                                    "kill-confirm",
                                    label,
                                    color,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.handle_command(Command::ConfirmKill, cx);
                                    }),
                                )),
                        ),
                ),
        )
    }

    pub(super) fn help_overlay(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if !self.show_help {
            return None;
        }
        let shortcuts = [
            ("↑ / ↓", "行の選択"),
            ("← / →", "ツリーノードの折りたたみ・展開"),
            ("PgUp / PgDn", "10 行移動"),
            ("Home / End", "先頭 / 末尾"),
            ("Space", "更新の一時停止・再開"),
            ("Ctrl+F / Cmd+F", "絞り込み入力"),
            ("Tab / Shift+Tab", "フィルタ・一覧・詳細のフォーカス移動"),
            ("Ctrl+K / Cmd+K", "選択プロセスの終了"),
            ("Ctrl+T / Cmd+T", "新しいタブを追加"),
            ("Ctrl+W / Cmd+W", "現在のタブを閉じる"),
            ("F2", "詳細パネルの表示切替"),
            ("F5", "今すぐ更新"),
            ("Ctrl+, / Cmd+,", "設定画面を開く / 閉じる"),
            ("F1 / Esc", "このヘルプを開く / 閉じる"),
            ("Enter", "確認ダイアログをキャンセル（安全側）"),
            ("Ctrl/Cmd+Enter", "確認ダイアログでシグナルを実行"),
            ("Esc", "絞り込み解除 / ダイアログを閉じる"),
        ];
        let rows: Vec<Div> = shortcuts
            .iter()
            .map(|(keys, description)| {
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .text_sm()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(palette().surface))
                            .text_xs()
                            .text_color(rgb(palette().text))
                            .child(*keys),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().subtext))
                            .child(*description),
                    )
            })
            .collect();
        Some(
            div()
                .id("help-overlay")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                .occlude()
                .on_click(cx.listener(|this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.close_help(cx);
                }))
                .child(
                    v_flex()
                        .id("help-dialog")
                        .role(Role::Dialog)
                        .aria_label("キーボードショートカット一覧")
                        .on_click(cx.listener(|_this, _event, _window, cx| {
                            cx.stop_propagation();
                        }))
                        .w(px(520.0))
                        .p_5()
                        .gap_3()
                        .rounded_lg()
                        .bg(rgb(palette().mantle))
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .shadow_lg()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .child("キーボード操作"),
                                )
                                .child(action_button(
                                    "help-close",
                                    "閉じる",
                                    palette().surface_hi,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.close_help(cx);
                                    }),
                                )),
                        )
                        .children(rows),
                ),
        )
    }
    pub(super) fn settings_overlay(&mut self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        self.settings_snapshot?;
        let current_theme = crate::theme::theme();
        let active_interval = self.dashboard.interval();
        let details_visible = self.dashboard.details_visible();
        let tree_view = self.dashboard.tree_view();
        let show_app_icons = self.show_app_icons;
        let group_by_type = self.group_by_type;
        let chart_style = self.chart_style;
        let update_status = self.update_status.clone();

        let mut theme_rows: Vec<Div> = Vec::new();
        for pair in tm_viewmodel::Theme::ALL.chunks(2) {
            let mut row = h_flex().gap_2().items_stretch();
            for &candidate in pair {
                let active = candidate == current_theme;
                let preview = palette_for(candidate);
                let swatches = [
                    preview.base,
                    preview.mantle,
                    preview.blue,
                    preview.green,
                    preview.red,
                ];
                let card_bg = if active {
                    palette().surface
                } else {
                    palette().base
                };
                let swatch_row =
                    h_flex()
                        .items_center()
                        .gap_1()
                        .children(swatches.into_iter().map(|color| {
                            div()
                                .w(px(14.0))
                                .h(px(14.0))
                                .rounded_sm()
                                .bg(rgb(color))
                                .border_1()
                                .border_color(rgb(palette().surface_hi))
                        }));
                row = row.child(
                    v_flex()
                        .id(format!("settings-theme-{}", candidate.slug()))
                        .role(Role::Button)
                        .aria_label(format!("テーマ: {}", candidate.label()))
                        .flex_1()
                        .min_w_0()
                        .p_3()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(rgb(card_bg))
                        .border_1()
                        .border_color(rgb(if active {
                            palette().blue
                        } else {
                            palette().surface
                        }))
                        .hover(|style| style.bg(rgb(palette().surface)))
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            crate::theme::set_theme(candidate);
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(if active {
                                            FontWeight::BOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(rgb(palette().text))
                                        .child(candidate.label()),
                                )
                                .when(active, |this| {
                                    this.child(pill(
                                        "使用中",
                                        filled_button_text_color(palette().base, palette().blue),
                                        palette().blue,
                                    ))
                                }),
                        )
                        .child(swatch_row),
                );
            }
            theme_rows.push(row);
        }

        let interval_buttons: Vec<Stateful<Div>> = [
            (500u64, "0.5s"),
            (1_000, "1s"),
            (2_000, "2s"),
            (5_000, "5s"),
        ]
        .into_iter()
        .map(|(millis, label)| {
            let active = active_interval == Duration::from_millis(millis);
            action_button(
                format!("settings-interval-{millis}"),
                label,
                if active {
                    palette().blue
                } else {
                    palette().surface_hi
                },
                true,
                cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    let _ = this
                        .dashboard
                        .apply(Command::SetInterval(Duration::from_millis(millis)));
                    cx.notify();
                }),
            )
        })
        .collect();

        Some(
            div()
                .id("settings-overlay")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000A6))
                .occlude()
                .on_click(cx.listener(|this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.cancel_settings(cx);
                }))
                .child(
                    v_flex()
                        .id("settings-dialog")
                        .role(Role::Dialog)
                        .aria_label("表示設定")
                        .on_click(cx.listener(|_this, _event, _window, cx| {
                            cx.stop_propagation();
                        }))
                        .w(px(580.0))
                        .p_5()
                        .gap_4()
                        .rounded_lg()
                        .bg(rgb(palette().mantle))
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .shadow_lg()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .child("設定"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(on_fill_text_color(
                                            palette().muted,
                                            palette().mantle,
                                        )))
                                        .child(
                                            "変更は即座にプレビューされます。Ctrl/Cmd+Enter または「保存して閉じる」で永続化し、Esc またはキャンセルで元に戻します。",
                                        ),
                                ),
                        )
                        .when_some(self.settings_error, |this, message| {
                            this.child(
                                div()
                                    .id("settings-error")
                                    .role(Role::Alert)
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .bg(rgb(palette().base))
                                    .border_1()
                                    .border_color(rgb(palette().red))
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(
                                        palette().red,
                                        palette().base,
                                    )))
                                    .child(message),
                            )
                        })
                        .child(
                            v_flex()
                                .gap_2()
                                .child(section_title("テーマ（カラーモード）"))
                                .children(theme_rows),
                        )
                        .child(
                            v_flex()
                                .gap_2()
                                .child(section_title("更新間隔"))
                                .child(h_flex().items_center().gap_2().children(interval_buttons)),
                        )
                        .child(
                            v_flex()
                                .gap_2()
                                .child(section_title("表示オプション"))
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("詳細パネルを表示（F2）"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-details",
                                            if details_visible { "ON" } else { "OFF" },
                                            if details_visible {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                let next = !this.dashboard.details_visible();
                                                let _ = this
                                                    .dashboard
                                                    .apply(Command::SetDetailsVisible(next));
                                                if !next
                                                    && this.focus_region == FocusRegion::Details
                                                {
                                                    this.focus_region = FocusRegion::Table;
                                                }
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("プロセスツリー表示"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-tree",
                                            if tree_view { "ON" } else { "OFF" },
                                            if tree_view {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                let next = !this.dashboard.tree_view();
                                                let _ =
                                                    this.dashboard.apply(Command::SetTreeView(next));
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("アプリアイコンを表示"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-app-icons",
                                            if show_app_icons { "ON" } else { "OFF" },
                                            if show_app_icons {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.show_app_icons = !this.show_app_icons;
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("アプリ／バックグラウンドを分類表示"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-group-by-type",
                                            if group_by_type { "ON" } else { "OFF" },
                                            if group_by_type {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.group_by_type = !this.group_by_type;
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text))
                                                .child("概要グラフ表示形式"),
                                        )
                                        .child(action_button(
                                            "settings-toggle-chart-style",
                                            chart_style.button_label(),
                                            if chart_style == ChartStyle::Pie {
                                                palette().blue
                                            } else {
                                                palette().surface_hi
                                            },
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.chart_style = this.chart_style.toggle();
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child({
                                    let (status_label, status_color) = match &update_status {
                                        UpdateStatus::Idle => (
                                            format!("現在: v{}", env!("CARGO_PKG_VERSION")),
                                            palette().subtext,
                                        ),
                                        UpdateStatus::Checking => {
                                            ("更新を確認中…".to_string(), palette().blue)
                                        }
                                        UpdateStatus::UpToDate { latest } => {
                                            (format!("最新です ({latest})"), palette().green)
                                        }
                                        UpdateStatus::Available { version, .. } => (
                                            format!("新バージョン {version} が利用可能"),
                                            palette().yellow,
                                        ),
                                        UpdateStatus::Installing { version } => (
                                            format!("{version} をダウンロード・検証中…"),
                                            palette().blue,
                                        ),
                                        UpdateStatus::Installed { version } => (
                                            format!("{version} を設置済み（再起動で反映）"),
                                            palette().green,
                                        ),
                                        UpdateStatus::Error(err) => {
                                            (self.display(&format!("エラー: {err}")), palette().red)
                                        }
                                    };
                                    let is_available =
                                        matches!(update_status, UpdateStatus::Available { .. });
                                    let is_busy = matches!(
                                        update_status,
                                        UpdateStatus::Checking | UpdateStatus::Installing { .. }
                                    );
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(rgb(palette().base))
                                        .border_1()
                                        .border_color(rgb(palette().surface))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(palette().text))
                                                        .child("アップデート (GitHub Releases)"),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(status_color))
                                                        .overflow_hidden()
                                                        .child(status_label),
                                                ),
                                        )
                                        .child(if is_available {
                                            action_button(
                                                "settings-install-update",
                                                "更新をインストール",
                                                palette().blue,
                                                true,
                                                cx.listener(|this, _event, window, cx| {
                                                    this.focus_handle.focus(window, cx);
                                                    this.install_available_update(cx);
                                                }),
                                            )
                                        } else {
                                            action_button(
                                                "settings-check-update",
                                                "アップデート確認",
                                                palette().surface_hi,
                                                !is_busy,
                                                cx.listener(|this, _event, window, cx| {
                                                    this.focus_handle.focus(window, cx);
                                                    this.check_for_updates(cx);
                                                }),
                                            )
                                        })
                                }),
                        )
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .pt_1()
                                .child(action_button(
                                    "settings-reset",
                                    "デフォルトに戻す",
                                    palette().surface_hi,
                                    true,
                                    cx.listener(|this, _event, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.reset_settings_preview(cx);
                                    }),
                                ))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(action_button(
                                            "settings-cancel",
                                            "キャンセル",
                                            palette().surface_hi,
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.cancel_settings(cx);
                                            }),
                                        ))
                                        .child(action_button(
                                            "settings-save",
                                            "保存して閉じる",
                                            palette().blue,
                                            true,
                                            cx.listener(|this, _event, window, cx| {
                                                this.focus_handle.focus(window, cx);
                                                this.commit_settings(cx);
                                            }),
                                        )),
                                ),
                        ),
                ),
        )
    }

    pub(super) fn context_menu_overlay(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        if self.active_modal().is_some() {
            return None;
        }
        let menu = self.context_menu.clone()?;
        let menu_bg = palette().surface;
        let menu_border = palette().surface_hi;
        let item_hover = palette().surface_hi;

        type MenuClickHandler = Box<
            dyn Fn(&mut TaskManagerApp, &ClickEvent, &mut Window, &mut Context<TaskManagerApp>),
        >;
        let make_item = |id: &'static str,
                         label: &'static str,
                         enabled: bool,
                         danger: bool,
                         on_click: MenuClickHandler| {
            let fg = if !enabled {
                on_fill_text_color(palette().muted, menu_bg)
            } else if danger {
                on_fill_text_color(palette().red, menu_bg)
            } else {
                on_fill_text_color(palette().text, menu_bg)
            };
            div()
                .id(id)
                .role(Role::MenuItem)
                .aria_label(label)
                .w_full()
                .px_3()
                .py(px(6.0))
                .rounded_sm()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(fg))
                .when(enabled, |this| {
                    this.cursor_pointer()
                        .hover(move |style| style.bg(rgb(item_hover)))
                        .on_click(cx.listener(move |this, event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            on_click(this, event, window, cx);
                            cx.stop_propagation();
                        }))
                })
                .child(label)
        };

        let (estimated_height, aria_label, items_box): (f32, &'static str, Div) = match menu.target
        {
            ContextMenuTarget::Tab { index } => {
                let can_add = self.tabs.can_add();
                let can_close = self.tabs.can_close(index);
                let can_close_others = self.tabs.can_close_others(index);
                let can_close_right = self.tabs.can_close_right(index);

                let items = v_flex()
                    .gap(px(2.0))
                    .child(make_item(
                        "ctx-tab-duplicate",
                        "タブを複製",
                        can_add,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::Duplicate, cx);
                        }),
                    ))
                    .child(make_item(
                        "ctx-tab-close",
                        "タブを閉じる",
                        can_close,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::Close, cx);
                        }),
                    ))
                    .child(make_item(
                        "ctx-tab-close-others",
                        "他のタブを閉じる",
                        can_close_others,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::CloseOthers, cx);
                        }),
                    ))
                    .child(make_item(
                        "ctx-tab-close-right",
                        "右側のタブを閉じる",
                        can_close_right,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_tab_context_action(index, TabContextAction::CloseRight, cx);
                        }),
                    ));
                (144.0, "タブ操作メニュー", items)
            }
            ContextMenuTarget::Process {
                key,
                pid,
                name,
                command,
            } => {
                let platform = self.dashboard.platform_info();
                let protected = self.dashboard.is_protected(key);
                let can_term = signal_enabled(platform, protected, Signal::Terminate);
                let can_kill = signal_enabled(platform, protected, Signal::Kill);
                let has_cmd = !command.is_empty();
                let has_name = !name.is_empty();

                let name_for_copy = name.clone();
                let cmd_for_copy = command.clone();

                let items = v_flex()
                    .gap(px(2.0))
                    .child(make_item(
                        "ctx-proc-details",
                        "詳細を表示",
                        true,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::ShowDetails,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-copy-pid",
                        "PID をコピー",
                        true,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::CopyPid,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-copy-name",
                        "プロセス名をコピー",
                        has_name,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                name_for_copy.clone(),
                                String::new(),
                                ProcessContextAction::CopyName,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-copy-command",
                        "コマンドをコピー",
                        has_cmd,
                        false,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                cmd_for_copy.clone(),
                                ProcessContextAction::CopyCommand,
                                cx,
                            );
                        }),
                    ))
                    .child(div().h(px(1.0)).my(px(2.0)).bg(rgb(menu_border)))
                    .child(make_item(
                        "ctx-proc-terminate",
                        "終了 (SIGTERM)",
                        can_term,
                        true,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::Terminate,
                                cx,
                            );
                        }),
                    ))
                    .child(make_item(
                        "ctx-proc-force-kill",
                        "強制終了 (SIGKILL)",
                        can_kill,
                        true,
                        Box::new(move |this, _, _, cx| {
                            this.run_process_context_action(
                                key,
                                pid,
                                String::new(),
                                String::new(),
                                ProcessContextAction::ForceKill,
                                cx,
                            );
                        }),
                    ));
                (216.0, "プロセス操作メニュー", items)
            }
        };

        let clamped = clamp_menu_position(
            menu.position,
            window.viewport_size(),
            CONTEXT_MENU_WIDTH,
            estimated_height,
        );

        Some(
            div()
                .id("context-menu-backdrop")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event, _window, cx| {
                        this.dismiss_context_menu(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _event, _window, cx| {
                        this.dismiss_context_menu(cx);
                    }),
                )
                .child(
                    div()
                        .id("context-menu")
                        .role(Role::Menu)
                        .aria_label(aria_label)
                        .absolute()
                        .left(clamped.x)
                        .top(clamped.y)
                        .w(px(CONTEXT_MENU_WIDTH))
                        .p_1()
                        .rounded_md()
                        .bg(rgb(menu_bg))
                        .border_1()
                        .border_color(rgb(menu_border))
                        .shadow_lg()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _event, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|_this, _event, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .child(items_box),
                ),
        )
    }
}
