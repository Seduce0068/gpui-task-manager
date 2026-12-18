use super::*;

impl TaskManagerApp {
    pub(super) fn details_panel(&self, layout: WebResponsiveLayout) -> Stateful<Div> {
        let selected = self.dashboard.selected_process().cloned();
        let now = self
            .dashboard
            .snapshot()
            .map(|snapshot| snapshot.sampled_at.as_secs())
            .unwrap_or(0);

        let mut content = match selected {
            Some(process) => self.details_content(&process, now),
            None => v_flex().gap_2().child(
                div()
                    .text_sm()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("行をクリックすると詳細を表示します"),
            ),
        };
        // 初回オンボーディングはデモモード（?agent= 未指定）のときだけ詳細
        // パネル末尾に出す。固定文言のみで既存の DOM 座標・a11y は不変。
        if matches!(&self.source, DataSource::Demo(_)) {
            content = content.child(onboarding_card());
        }
        // cgroup グルーピングは読み取り専用。色ではなくラベルと件数で示し、
        // 既存のセンサー / 詳細セクションの id と座標は変更しない（R1-I12）。
        content = content.child(
            section_title("cgroup グループ")
                .id("details-cgroup-title")
                .role(Role::Heading)
                .aria_level(2),
        );
        let groups = self.dashboard.cgroup_groups();
        if groups.is_empty() {
            content = content.child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("cgroup 情報なし"),
            );
        } else {
            for (index, group) in groups.iter().enumerate() {
                content = content.child(
                    div()
                        .id(("details-cgroup-row", index))
                        .text_xs()
                        .text_color(rgb(palette().text))
                        .child(cgroup_group_text(&group.label, group.members.len())),
                );
            }
        }
        content = content.child(
            section_title("センサー / 温度")
                .id("details-sensors-title")
                .role(Role::Heading)
                .aria_level(2),
        );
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
                // 詳細パネルにも色に依存しない状態テキストを添える（概要のゲージと同じ判定）。
                let severity = temperature_severity(
                    component.temperature_c,
                    component.max_c,
                    component.critical_c,
                );
                value.push_str(&format!(" ({})", severity.label()));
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
            .role(Role::Complementary)
            .aria_label("プロセス詳細パネル")
            .w(px(layout.details_width))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(palette().mantle))
            .border_1()
            .border_color(rgb(palette().surface))
            .rounded_md()
            .p_4()
            .gap_3()
            .child(
                section_title("プロセス詳細")
                    .id("details-title")
                    .role(Role::Heading)
                    .aria_level(2),
            )
            .child(
                div()
                    .id("details-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .child(content),
            )
    }

    pub(super) fn details_content(&self, process: &ProcessSnapshot, now: u64) -> Div {
        let user = process.user.clone().unwrap_or_else(|| "—".to_string());
        let threads = process
            .threads
            .map(|threads| threads.to_string())
            .unwrap_or_else(|| "—".to_string());
        let parent = process
            .parent_pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "—".to_string());
        // 詳細パネルはこのプロセスが選択されているときだけ描画されるので、
        // Dashboard の選択プロセス時系列をそのままスパークラインへ渡せる。
        let cpu_values = self.dashboard.selected_cpu_values();

        v_flex()
            .gap_2()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .truncate()
                    .child(process.name.clone()),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(accessible_pill(
                        "details-status",
                        process.status.label(),
                        status_color(process.status),
                        palette().surface,
                        format!("状態: {}", process.status.label()),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                            .child(format!("PID {}", process.key.pid)),
                    ),
            )
            .child(kv("ユーザー", user))
            .child(kv("CPU", format::format_cpu_percent(process.cpu_percent)))
            .child(
                section_title("CPU 推移")
                    .id("details-cpu-history-title")
                    .role(Role::Heading)
                    .aria_level(2),
            )
            .child(process_sparkline(
                PROCESS_CPU_SPARKLINE_ID,
                process.name.clone(),
                &cpu_values,
                palette().blue,
                28.0,
            ))
            .child(
                div()
                    .id("details-cpu-history-value")
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "最新 {} / {} サンプル",
                        process_sparkline_value_text(&cpu_values),
                        cpu_values.len()
                    )),
            )
            .child(kv(
                "メモリ (RSS)",
                format::format_bytes(process.memory_bytes),
            ))
            .child(kv(
                "仮想メモリ",
                format::format_bytes(process.virtual_memory_bytes),
            ))
            .child(kv("スレッド", threads))
            .child(kv("親 PID", parent))
            .child(kv("起動時刻", format_clock(process.key.start_time_secs)))
            .child(kv(
                "起動から",
                format::format_process_age(now, process.key.start_time_secs),
            ))
            .child(div().h(px(1.0)).w_full().bg(rgb(palette().surface)))
            .child(
                section_title("コマンド")
                    .id("details-command-title")
                    .role(Role::Heading)
                    .aria_level(2),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().subtext))
                    .child(process.command.clone()),
            )
            .child(div().h(px(1.0)).w_full().bg(rgb(palette().surface)))
            .children(
                (!self
                    .dashboard
                    .platform_info()
                    .supports(Section::ProcessControl))
                .then(|| {
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().yellow, palette().mantle)))
                        .child(READONLY_DETAIL_TEXT)
                }),
            )
    }

    // ------------------------------------------------------------ status bar

    pub(super) fn status_bar(&self) -> Stateful<Div> {
        let snapshot = self.dashboard.snapshot();
        let source_label = match &self.source {
            DataSource::Demo(_) => "データ源: デモ (tm-core DemoProbe)".to_string(),
            DataSource::Live(client) => format!(
                "データ源: エージェント {} (読み取り専用)",
                client.endpoint_label()
            ),
        };
        let last_update = snapshot
            .map(|snapshot| format!("最終更新 {}", format_clock(snapshot.sampled_at.as_secs())))
            .unwrap_or_else(|| "最終更新 —".to_string());
        let counts = match (snapshot, self.live_total) {
            (Some(snapshot), Some(total)) => format!(
                "表示 {} / 取得 {} / 全 {} 件",
                self.dashboard.visible_count(),
                snapshot.process_count(),
                total
            ),
            (Some(snapshot), None) => format!(
                "表示 {} / 全 {} 件",
                self.dashboard.visible_count(),
                snapshot.process_count()
            ),
            (None, _) => "表示 0 / 全 0 件".to_string(),
        };
        let (message, is_error) = match self.dashboard.status() {
            Some(status) => (truncate_label(&status.text, 160), status.is_error),
            None => (
                "文字入力で絞り込み · ↑↓ 選択 · Esc クリア · 列クリックでソート".to_string(),
                false,
            ),
        };
        // Read-only power / sampling / cgroup summary (R1-I10..I12). It is
        // appended after the existing fields so every CDP hook and the live
        // region text stay unchanged.
        let power_summary = match snapshot {
            Some(snapshot) => format!(
                "電源 {} / {} / cgroup {} グループ",
                snapshot.power.source.label(),
                snapshot.sampling.profile.label(),
                snapshot.cgroups.len()
            ),
            None => "電源 —".to_string(),
        };
        let show_stale = is_stale(matches!(&self.source, DataSource::Live(_)), self.stale);
        let live_text = a11y_live_text(self.dashboard.status(), show_stale);
        let announcement = live_text.clone();

        h_flex()
            .id("status-bar")
            .role(Role::Status)
            .aria_label("ステータス")
            .aria_value(live_text)
            // AccessKit has no DOM on wasm, so expose an explicit polite live
            // node here; sync_proof_dom() mirrors the same text into a hidden
            // `role=status aria-live=polite` element for real browsers.
            .a11y_synthetic_children(move |builder| {
                let mut node = Node::new(Role::Status);
                node.set_live(Live::Polite);
                node.set_label(announcement);
                builder.push_child(builder.synthetic_node_id("status-live"), node);
            })
            .justify_between()
            .gap_3()
            .px_3()
            .h(px(STATUS_HEIGHT))
            .flex_shrink_0()
            .rounded_md()
            .bg(rgb(palette().mantle))
            .border_1()
            .border_color(rgb(palette().surface))
            .child(
                h_flex()
                    .gap_2()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(source_label)
                    .child(div().text_color(rgb(status_message_color())).child("|"))
                    .child(last_update)
                    .child(div().text_color(rgb(status_message_color())).child("|"))
                    .child(counts)
                    .child(div().text_color(rgb(status_message_color())).child("|"))
                    .child(power_summary)
                    .children(show_stale.then(|| {
                        div()
                            .text_color(rgb(on_fill_text_color(palette().yellow, palette().mantle)))
                            .child("stale: 表示中のデータは古いです")
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(rgb(if is_error {
                        on_fill_text_color(palette().red, palette().mantle)
                    } else {
                        status_message_color()
                    }))
                    .truncate()
                    .text_right()
                    .child(if is_error {
                        format!("エラー: {message}")
                    } else {
                        message
                    }),
            )
    }
}

impl Render for TaskManagerApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let layout = web_responsive_layout(f32::from(window.viewport_size().width));
        let header = self.header(layout, cx);
        let overview = self.overview(layout);
        let toolbar = self.toolbar(focused, layout, cx);
        let main_area = self.main_area(layout, cx);
        let status_bar = self.status_bar();
        let row_menu = self.row_context_menu(cx);

        // IME ミラー（隠し textarea）からの composition / input をこのビューへ
        // 届けるための登録。GPUI の作法では paint 中に `Window::handle_input` を
        // 呼ぶ。フレームごとに登録し直す（`ElementInputHandler` はフレーム単位）。
        let input_view = cx.entity();
        let input_focus_handle = self.focus_handle.clone();
        let input_registration = canvas(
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
        .size_full();

        div()
            .id("tm-web-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_click(cx.listener(|this, _event, window, cx| {
                this.focus_handle.focus(window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .gap(px(GAP))
            .p(px(ROOT_PAD))
            .bg(rgb(palette().base))
            .text_color(rgb(palette().text))
            .font_family(FONT_SANS)
            .child(header)
            .child(overview)
            .child(toolbar)
            .child(main_area)
            .child(status_bar)
            .children(row_menu)
            .child(input_registration)
    }
}

// ------------------------------------------------------------------ helpers

/// Read-only cgroup grouping row: normalised label plus member count (R1-I12).
///
/// The label is already sanitised and redacted at the probe / agent boundaries;
/// this helper only formats it and never embeds user-supplied text in an id.
pub(super) fn cgroup_group_text(label: &str, members: usize) -> String {
    format!("{label} — {members} 件")
}

/// Accessible name for one process row.
///
/// The coloured status dot and usage colour are decorative; the name repeats
/// their meaning in text so it survives colour-blindness and screen readers.
pub(super) fn a11y_row_label(
    name: &str,
    status: ProcessStatus,
    cpu: f32,
    memory_bytes: u64,
    pid: u32,
    selected: bool,
) -> String {
    let suffix = if selected { "、選択中" } else { "" };
    format!(
        "プロセス {name}、状態 {status_label}、CPU {cpu_label}（{severity}）、メモリ {memory_label}、PID {pid}{suffix}",
        status_label = status.label(),
        cpu_label = format::format_cpu_percent(cpu),
        severity = usage_severity(cpu),
        memory_label = format::format_bytes(memory_bytes),
    )
}

/// Text announced by the status live region (AccessKit + DOM mirror).
///
/// Error and freshness states are spelled out instead of relying on the red /
/// yellow status-bar text colour. The text comes from `Dashboard::status()`,
/// which the agent client has already redacted before it reaches the UI.
pub(super) fn a11y_live_text(status: Option<&StatusMessage>, stale: bool) -> String {
    let mut parts = Vec::new();
    if stale {
        parts.push("表示中のデータは古いです".to_string());
    }
    if let Some(status) = status {
        // StatusMessage already carries a non-colour "[エラー]" marker; only
        // add the legacy prefix for messages that predate that marker.
        let prefix = if status.is_error && !status.text.contains("エラー") {
            "エラー: "
        } else {
            ""
        };
        parts.push(format!("{prefix}{}", truncate_label(&status.text, 160)));
    }
    if parts.is_empty() {
        "ステータス: 変更なし".to_string()
    } else {
        parts.join("。")
    }
}

/// Accessible name for a colour-coded utilisation value.
pub(super) fn a11y_usage_label(title: &str, percent: f32) -> String {
    let percent = percent.clamp(0.0, 100.0);
    format!(
        "{title} {percent:.0}%、{severity}",
        severity = usage_severity(percent)
    )
}

/// Japanese direction name for sort headers (the ▲/▼ glyph alone is not text).
pub(super) fn a11y_sort_direction(direction: SortDirection) -> &'static str {
    match direction {
        SortDirection::Ascending => "昇順",
        SortDirection::Descending => "降順",
    }
}

/// Text shown in place of a capability-gated section (R5-I04).
///
/// Fixed strings only: no user input or agent data, and no `;` / newline that
/// could corrupt the `key=value;` DOM proof if a future check mirrors them.
/// Section ids and aria labels of the surrounding cards stay untouched; the
/// explanation is an additional child node, never an aria-label override.
pub(super) fn unavailable_text(section: Section) -> &'static str {
    match section {
        Section::Network => "この環境ではネットワーク情報を取得できません",
        Section::Disks => "この環境ではディスク情報を取得できません",
        Section::ProcessControl => READONLY_PILL_ARIA,
    }
}

/// Renders the explanation for an unavailable section without changing the
/// surrounding card's geometry (CDP click coordinates stay valid).
pub(super) fn unavailable_node(section: Section, id: &'static str) -> Stateful<Div> {
    let text = unavailable_text(section);
    div()
        .id(id)
        .role(Role::Label)
        .aria_label(text)
        .text_xs()
        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
        .child(text)
}

pub(super) fn status_color(status: ProcessStatus) -> u32 {
    match status {
        ProcessStatus::Running => palette().green,
        ProcessStatus::Sleeping => palette().subtext,
        ProcessStatus::Idle => palette().muted,
        ProcessStatus::Stopped => palette().yellow,
        ProcessStatus::Zombie => palette().red,
        ProcessStatus::Tracing => palette().mauve,
        ProcessStatus::Unknown => palette().dim,
    }
}

/// First-run connection checklist shown in demo mode (R1-I16).
///
/// The strings come from the redaction-safe constants in `crate::agent`; no
/// hostname, token or agent text is ever interpolated here.
pub(super) fn onboarding_card() -> Stateful<Div> {
    v_flex()
        .id("onboarding-card")
        .role(Role::Group)
        .aria_label("初回接続ガイド")
        .gap_1()
        .child(
            section_title("初回接続ガイド")
                .id("onboarding-title")
                .role(Role::Heading)
                .aria_level(2),
        )
        .children(onboarding_steps().iter().enumerate().map(|(index, step)| {
            div()
                .id(("onboarding-step", index))
                .text_xs()
                .text_color(rgb(palette().subtext))
                .child(*step)
        }))
}

/// Truncates a status-bar label on a character boundary (the bar is one line).
pub(super) fn truncate_label(text: &str, max_chars: usize) -> String {
    // ステータスバーは 1 行なので、改行や連続空白は 1 個の空白へ畳む。
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let mut out: String = normalized
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

pub(super) fn overlay_text(message: String, color: u32) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_sm()
                .text_color(rgb(on_fill_text_color(color, palette().base)))
                .child(message),
        )
}
