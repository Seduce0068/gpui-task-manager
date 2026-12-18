use super::*;

impl TaskManagerApp {
    // ---------------------------------------------------------------- header

    pub(super) fn header(&self, layout: WebResponsiveLayout, cx: &mut Context<Self>) -> Div {
        let snapshot = self.dashboard.snapshot();
        let hostname = snapshot
            .and_then(|snapshot| snapshot.hostname.clone())
            .unwrap_or_else(|| "—".to_string());
        let os = snapshot
            .and_then(|snapshot| snapshot.os_name.clone())
            .unwrap_or_else(|| "—".to_string());
        let kernel = snapshot
            .and_then(|snapshot| snapshot.kernel_version.clone())
            .unwrap_or_else(|| "—".to_string());
        let live = matches!(&self.source, DataSource::Live(_));
        let (mode_label, mode_color) = match &self.source {
            DataSource::Demo(_) => ("デモ", palette().yellow),
            DataSource::Live(_) => ("ライブ", palette().teal),
        };
        let platform = self.dashboard.platform_info();
        let show_stale = is_stale(live, self.stale);
        let current_theme = theme();
        let theme_now = current_theme.label();
        let theme_next = current_theme.next().label();

        let bar = h_flex().justify_between().flex_shrink_0();
        let bar = if layout.narrow {
            bar.flex_wrap().gap_2().min_h(px(HEADER_HEIGHT))
        } else {
            bar.h(px(HEADER_HEIGHT))
        };
        bar.child(
            v_flex()
                .min_w_0()
                .items_start()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .id("header-title")
                                .role(Role::Heading)
                                .aria_level(1)
                                .aria_label("GPUI タスクマネージャー（Web 版）")
                                .text_xl()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child("GPUI タスクマネージャー"),
                        )
                        .child(accessible_pill(
                            "header-browser",
                            "ブラウザ版",
                            palette().base,
                            palette().blue,
                            "ブラウザ版（読み取り専用）",
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                        .child(
                            "gpui 0.3.0 / wasm32-unknown-unknown / wgpu (WebGPU→WebGL2 fallback)",
                        ),
                ),
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    v_flex()
                        .items_end()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(palette().text))
                                .child(hostname),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().base,
                                )))
                                .child(format!("{os} / {kernel}")),
                        ),
                )
                .child(accessible_pill(
                    "header-mode",
                    mode_label,
                    palette().base,
                    mode_color,
                    if live {
                        "データ源: ライブ（エージェント経由）"
                    } else {
                        "データ源: デモ"
                    },
                ))
                .children(show_stale.then(|| {
                    accessible_pill(
                        "header-stale",
                        "stale (旧データ)",
                        palette().base,
                        palette().yellow,
                        "表示中のデータは古いです",
                    )
                }))
                .children((!platform.supports(Section::ProcessControl)).then(|| {
                    accessible_pill(
                        "header-readonly",
                        "読み取り専用",
                        palette().base,
                        palette().red,
                        READONLY_PILL_ARIA,
                    )
                }))
                .child(
                    // 固定幅にしてヘッダー右端からの座標を決め打ちできるようにする
                    // （CDP 検証スクリプトがこのボタンをクリックする）。
                    div()
                        .id("toggle-theme-web")
                        .role(Role::Button)
                        .aria_label(format!(
                            "テーマを切り替える。現在 {theme_now}、押すと {theme_next} に変更"
                        ))
                        .w(px(56.0))
                        .py_1()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .border_1()
                        .border_color(rgb(palette().surface))
                        .bg(rgb(palette().surface_hi))
                        .text_color(rgb(on_fill_text_color(
                            palette().text,
                            palette().surface_hi,
                        )))
                        .hover(|style| style.bg(rgb(palette().surface)))
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.focus_handle.focus(window, cx);
                            let new_theme = theme().next();
                            set_theme(new_theme);
                            this.persist_settings();
                            this.sync_proof_dom();
                            cx.notify();
                        }))
                        .child(theme_next),
                ),
        )
    }

    // -------------------------------------------------------------- overview

    pub(super) fn overview(&self, layout: WebResponsiveLayout) -> Div {
        let snapshot = self.dashboard.snapshot();
        let history = self.dashboard.history();

        let cpu_total = snapshot.map(|s| s.cpu.total_percent).unwrap_or(0.0);
        let cores: Vec<f32> = snapshot
            .map(|s| s.cpu.per_core_percent.clone())
            .unwrap_or_default();
        let load = snapshot.map(|s| s.cpu.load_average).unwrap_or([0.0; 3]);
        let frequency = snapshot.and_then(|s| s.cpu.frequency_mhz);
        let cpu_history = history.cpu_percent.to_vec();

        let memory = snapshot.map(|s| &s.memory);
        let mem_percent = memory.map(|m| m.used_percent()).unwrap_or(0.0);
        let mem_used = memory.map(|m| m.used_bytes).unwrap_or(0);
        let mem_total = memory.map(|m| m.total_bytes).unwrap_or(0);
        let mem_free = memory.map(|m| m.available_bytes).unwrap_or(0);
        let swap_percent = memory.map(|m| m.swap_used_percent()).unwrap_or(0.0);
        let swap_used = memory.map(|m| m.swap_used_bytes).unwrap_or(0);
        let swap_total = memory.map(|m| m.swap_total_bytes).unwrap_or(0);
        let mem_history = history.memory_percent.to_vec();

        let (rx_rate, tx_rate) = self.dashboard.network_rates();
        let rx_history: Vec<f32> = history
            .network_rx_rate
            .iter()
            .map(|&value| value as f32)
            .collect();
        let tx_history: Vec<f32> = history
            .network_tx_rate
            .iter()
            .map(|&value| value as f32)
            .collect();
        let max_rate = rx_history
            .iter()
            .chain(tx_history.iter())
            .copied()
            .fold(1_024.0_f32, f32::max);

        let hostname = snapshot
            .and_then(|s| s.hostname.clone())
            .unwrap_or_else(|| "—".to_string());
        let uptime = snapshot.map(|s| s.cpu.uptime_secs).unwrap_or(0);
        let process_count = snapshot.map(|s| s.process_count()).unwrap_or(0);
        let disks: Vec<(String, f32)> = snapshot
            .map(|s| {
                s.disks
                    .iter()
                    .take(2)
                    .map(|disk| (disk.mount_point.clone(), disk.used_percent()))
                    .collect()
            })
            .unwrap_or_default();

        let frequency_label = frequency
            .map(|mhz| format!(" / {:.2} GHz", mhz as f32 / 1_000.0))
            .unwrap_or_default();

        let cpu_card = card(
            "CPU",
            palette().blue,
            v_flex()
                .gap_1()
                .child(trend_badge(
                    "trend-cpu-web",
                    "CPU",
                    &self.dashboard.cpu_trend(),
                ))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .justify_between()
                        .items_end()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xl()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    usage_color(cpu_total),
                                    palette().mantle,
                                )))
                                .child(format::format_percent(cpu_total)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child(format!("{} コア{}", cores.len(), frequency_label)),
                        ),
                )
                .child(
                    sparkline(&cpu_history, 100.0, palette().blue, 28.0)
                        .id("cpu-sparkline")
                        .role(Role::Image)
                        .aria_label(format!(
                            "CPU 使用率の推移、現在 {label}",
                            label = a11y_usage_label("CPU", cpu_total)
                        )),
                )
                .child(
                    h_flex().items_end().gap(px(2.0)).h(px(18.0)).children(
                        cores
                            .iter()
                            .map(|&percent| {
                                div()
                                    .flex_1()
                                    .h(px(((percent / 100.0) * 18.0).max(1.0)))
                                    .rounded_sm()
                                    .bg(rgb(usage_color(percent)))
                            })
                            .collect::<Vec<_>>(),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!("Load {}", format::format_load_average(load))),
                ),
        )
        .h_full()
        .flex_1()
        .min_w_0()
        .id("overview-cpu")
        .role(Role::Group)
        .aria_label(a11y_usage_label("CPU 使用率", cpu_total));

        let memory_card = card(
            "メモリ",
            palette().mauve,
            v_flex()
                .gap_1()
                .child(trend_badge(
                    "trend-memory-web",
                    "メモリ",
                    &self.dashboard.memory_trend(),
                ))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .justify_between()
                        .items_end()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xl()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    usage_color(mem_percent),
                                    palette().mantle,
                                )))
                                .child(format::format_percent(mem_percent)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child(format::format_used_of_total(mem_used, mem_total)),
                        ),
                )
                .child(accessible_metric_bar(
                    "memory-usage-bar",
                    mem_percent,
                    usage_color(mem_percent),
                    a11y_usage_label("メモリ使用率", mem_percent),
                ))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .justify_between()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(div().flex_shrink_0().child("スワップ"))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(format::format_used_of_total(swap_used, swap_total)),
                        ),
                )
                .child(accessible_metric_bar(
                    "swap-usage-bar",
                    swap_percent,
                    palette().peach,
                    a11y_usage_label("スワップ使用率", swap_percent),
                ))
                .child(
                    sparkline(&mem_history, 100.0, palette().mauve, 18.0)
                        .id("memory-sparkline")
                        .role(Role::Image)
                        .aria_label(format!(
                            "メモリ使用率の推移、現在 {label}",
                            label = a11y_usage_label("メモリ", mem_percent)
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!("空き {}", format::format_bytes(mem_free))),
                ),
        )
        .h_full()
        .flex_1()
        .min_w_0()
        .id("overview-memory")
        .role(Role::Group)
        .aria_label(a11y_usage_label("メモリ使用率", mem_percent));

        // 取得不可でもカード枠と既存の id / aria は残す（CDP の座標定数を壊さない）。
        // 中身を説明へ差し替えるだけで、4 枚のカード構成は常に不変。
        let network_body = if self.dashboard.platform_info().supports(Section::Network) {
            v_flex()
                .gap_1()
                .child(trend_badge(
                    "trend-network-web",
                    "ネットワーク",
                    &self.dashboard.network_trend(),
                ))
                .child(
                    h_flex()
                        .justify_between()
                        .items_end()
                        .child(
                            div()
                                .text_xl()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    palette().teal,
                                    palette().mantle,
                                )))
                                .child(format::format_rate(rx_rate)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child("受信"),
                        ),
                )
                .child(
                    sparkline(&rx_history, max_rate, palette().teal, 20.0)
                        .id("network-rx-sparkline")
                        .role(Role::Image)
                        .aria_label(format!(
                            "ネットワーク受信レートの推移、現在 {}",
                            format::format_rate(rx_rate)
                        )),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .items_end()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(on_fill_text_color(
                                    palette().peach,
                                    palette().mantle,
                                )))
                                .child(format::format_rate(tx_rate)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child("送信"),
                        ),
                )
                .child(
                    sparkline(&tx_history, max_rate, palette().peach, 12.0)
                        .id("network-tx-sparkline")
                        .role(Role::Image)
                        .aria_label(format!(
                            "ネットワーク送信レートの推移、現在 {}",
                            format::format_rate(tx_rate)
                        )),
                )
        } else {
            v_flex()
                .gap_1()
                .justify_center()
                .child(unavailable_node(Section::Network, "network-unavailable"))
        };
        let network_card = card("ネットワーク", palette().teal, network_body)
            .h_full()
            .flex_1()
            .min_w_0()
            .id("overview-network")
            .role(Role::Group)
            .aria_label(format!(
                "ネットワーク、受信 {rx}、送信 {tx}",
                rx = format::format_rate(rx_rate),
                tx = format::format_rate(tx_rate),
            ));

        let mut system_body = v_flex()
            .gap_1()
            .child(kv("ホスト", hostname.clone()))
            .child(kv("稼働時間", format::format_duration(uptime)))
            .child(kv("プロセス", format::format_count(process_count)));
        if self.dashboard.platform_info().supports(Section::Disks) {
            for (index, (mount, percent)) in disks.into_iter().enumerate() {
                system_body = system_body.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_1()
                                .justify_between()
                                .text_xs()
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child(div().min_w_0().truncate().child(mount.clone()))
                                .child(div().flex_shrink_0().child(format!("{percent:.0}%"))),
                        )
                        .child(accessible_metric_bar(
                            ("disk-usage-bar", index),
                            percent,
                            usage_color(percent),
                            a11y_usage_label(&format!("ディスク {mount} 使用率"), percent),
                        )),
                );
            }
        } else {
            system_body = system_body.child(unavailable_node(Section::Disks, "disks-unavailable"));
        }
        let components = snapshot.map(|s| s.components.as_slice()).unwrap_or(&[]);
        if components.is_empty() {
            system_body = system_body.child(kv("温度", "センサーなし".to_string()));
        } else {
            // 温度行をしきい値ゲージに置き換える。値・max/crit・状態をテキストで
            // 表示し、バーと AccessKit 名にも同じ状態を載せる（色だけに依存しない）。
            for (index, component) in components.iter().take(3).enumerate() {
                let label = if component.label.is_empty() {
                    "センサー".to_string()
                } else {
                    component.label.clone()
                };
                system_body = system_body.child(temperature_gauge(
                    ("temperature-gauge", index),
                    label,
                    component.temperature_c,
                    component.max_c,
                    component.critical_c,
                ));
            }
        }
        let system_card = card("システム", palette().green, system_body)
            .h_full()
            .flex_1()
            .min_w_0()
            .id("overview-system")
            .role(Role::Group)
            .aria_label(format!(
                "システム概要、ホスト {hostname}、プロセス {process_count} 件"
            ));

        if layout.overview_columns <= 2 {
            v_flex()
                .gap_3()
                .flex_shrink_0()
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .h(px(OVERVIEW_HEIGHT))
                        .child(cpu_card)
                        .child(memory_card),
                )
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .h(px(OVERVIEW_HEIGHT))
                        .child(network_card)
                        .child(system_card),
                )
        } else {
            div()
                .flex()
                .gap_3()
                .h(px(OVERVIEW_HEIGHT))
                .flex_shrink_0()
                .child(cpu_card)
                .child(memory_card)
                .child(network_card)
                .child(system_card)
        }
    }
}
