//! Sidebar navigation and the performance, storage and network views.

use super::*;

impl TaskManagerApp {
    pub(super) fn sidebar(&mut self, summary: &Summary, cx: &mut Context<Self>) -> Stateful<Div> {
        let collapsed = self.sidebar_collapsed;
        let width = if collapsed {
            SIDEBAR_WIDTH_COLLAPSED
        } else {
            SIDEBAR_WIDTH_EXPANDED
        };
        let mut nav = v_flex()
            .id("sidebar-nav")
            .role(Role::Region)
            .aria_label("サイドメニュー")
            .flex_shrink_0()
            .w(px(width))
            .h_full()
            .px_2()
            .py_2()
            .gap_1()
            .bg(rgb(palette().mantle))
            .border_r_1()
            .border_color(rgb(palette().surface))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px_1()
                    .pb_2()
                    .when(!collapsed, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(on_fill_text_color(
                                    palette().muted,
                                    palette().mantle,
                                )))
                                .child("メニュー"),
                        )
                    })
                    .child(
                        div()
                            .id("sidebar-toggle")
                            .role(Role::Button)
                            .aria_label(if collapsed {
                                "サイドメニューを展開"
                            } else {
                                "サイドメニューを折りたたむ"
                            })
                            .px_2()
                            .py(px(2.0))
                            .rounded_sm()
                            .bg(rgb(palette().surface))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(on_fill_text_color(palette().text, palette().surface)))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.focus_handle.focus(window, cx);
                                this.sidebar_collapsed = !this.sidebar_collapsed;
                                cx.notify();
                            }))
                            .child(if collapsed { "»" } else { "«" }),
                    ),
            );

        for section in NavSection::ALL {
            let active = self.nav_section == section;
            let accent = section.accent();
            let row_bg = if active {
                palette().surface_hi
            } else {
                palette().mantle
            };
            let subtitle = match section {
                NavSection::Processes => {
                    format!("{} 件", format::format_count(summary.process_count))
                }
                NavSection::Performance => format!("CPU {:.0}%", summary.cpu_total),
                NavSection::Storage => {
                    format!("読 {}", format::format_rate(summary.disk_read_rate))
                }
                NavSection::Network => format!("↓ {}", format::format_rate(summary.rx_rate)),
            };
            let badge = div()
                .flex_shrink_0()
                .w(px(22.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .bg(rgb(if active { accent } else { palette().surface }))
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(if active {
                    on_fill_text_color(palette().base, accent)
                } else {
                    on_fill_text_color(accent, palette().surface)
                }))
                .child(section.badge());

            let item = h_flex()
                .id(section.id())
                .role(Role::Button)
                .aria_label(section.label())
                .items_center()
                .gap_2()
                .px_2()
                .py(px(7.0))
                .rounded_md()
                .bg(rgb(row_bg))
                .border_1()
                .border_color(rgb(if active { accent } else { palette().mantle }))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(palette().surface)))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.nav_section = section;
                    cx.notify();
                }))
                .child(badge)
                .when(!collapsed, |this| {
                    this.child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(rgb(on_fill_text_color(
                                        if active {
                                            palette().text
                                        } else {
                                            palette().subtext
                                        },
                                        row_bg,
                                    )))
                                    .truncate()
                                    .child(section.label()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(on_fill_text_color(palette().muted, row_bg)))
                                    .truncate()
                                    .child(subtitle),
                            ),
                    )
                });
            nav = nav.child(item);
        }

        nav
    }

    pub(super) fn performance_view(&mut self, summary: &Summary) -> Stateful<Div> {
        let disk_read_hist: Vec<f32> = self.disk_read_history.iter().copied().collect();
        let disk_write_hist: Vec<f32> = self.disk_write_history.iter().copied().collect();
        let disk_max_rate = disk_read_hist
            .iter()
            .chain(disk_write_hist.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let net_max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let frequency = summary
            .frequency_mhz
            .map(|mhz| format!(" / {:.2} GHz", mhz as f32 / 1_000.0))
            .unwrap_or_default();

        let (app_totals, bg_totals) = self.compute_group_totals();
        let is_pie = self.chart_style == ChartStyle::Pie;

        let cpu_body = if is_pie {
            let idle = (100.0 - summary.cpu_total).max(0.0);
            let slices = vec![
                PieSlice {
                    label: "アプリ".into(),
                    value_text: format::format_cpu_percent(app_totals.cpu_percent).into(),
                    value: app_totals.cpu_percent,
                    color: palette().blue,
                },
                PieSlice {
                    label: "バック".into(),
                    value_text: format::format_cpu_percent(bg_totals.cpu_percent).into(),
                    value: bg_totals.cpu_percent,
                    color: palette().mauve,
                },
                PieSlice {
                    label: "アイドル".into(),
                    value_text: format::format_percent(idle).into(),
                    value: idle,
                    color: palette().surface_hi,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_percent(summary.cpu_total),
                    usage_color(summary.cpu_total),
                ))
                .child(kv(
                    "コア / 周波数",
                    format!("{} コア{}", summary.cores.len(), frequency),
                ))
                .child(kv(
                    "Load Average",
                    format::format_load_average(summary.load),
                ))
        } else {
            let core_bars =
                h_flex()
                    .gap_1()
                    .items_end()
                    .h(px(32.0))
                    .children(summary.cores.iter().map(|&pct| {
                        let h = (pct.clamp(0.0, 100.0) / 100.0) * 32.0;
                        div()
                            .flex_1()
                            .h(px(h.max(2.0)))
                            .rounded_sm()
                            .bg(rgb(usage_color(pct)))
                    }));
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(on_fill_text_color(
                            usage_color(summary.cpu_total),
                            palette().mantle,
                        )))
                        .child(format::format_percent(summary.cpu_total)),
                )
                .child(sparkline(&summary.cpu_history, 100.0, palette().blue, 56.0))
                .child(core_bars)
                .child(kv(
                    "コア / 周波数",
                    format!("{} コア{}", summary.cores.len(), frequency),
                ))
                .child(kv(
                    "Load Average",
                    format::format_load_average(summary.load),
                ))
        };

        let mem_body = if is_pie {
            let free = summary.mem_total.saturating_sub(summary.mem_used);
            let slices = vec![
                PieSlice {
                    label: "アプリ".into(),
                    value_text: format::format_bytes(app_totals.memory_bytes).into(),
                    value: app_totals.memory_bytes as f32,
                    color: palette().mauve,
                },
                PieSlice {
                    label: "バック".into(),
                    value_text: format::format_bytes(bg_totals.memory_bytes).into(),
                    value: bg_totals.memory_bytes as f32,
                    color: palette().blue,
                },
                PieSlice {
                    label: "空き".into(),
                    value_text: format::format_bytes(free).into(),
                    value: free as f32,
                    color: palette().surface_hi,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_percent(summary.mem_percent),
                    usage_color(summary.mem_percent),
                ))
                .child(kv(
                    "使用量",
                    format::format_used_of_total(summary.mem_used, summary.mem_total),
                ))
                .child(kv(
                    "スワップ",
                    format!(
                        "{} ({})",
                        format::format_used_of_total(summary.swap_used, summary.swap_total),
                        format::format_percent(summary.swap_percent)
                    ),
                ))
        } else {
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(on_fill_text_color(
                            usage_color(summary.mem_percent),
                            palette().mantle,
                        )))
                        .child(format::format_percent(summary.mem_percent)),
                )
                .child(sparkline(
                    &summary.mem_history,
                    100.0,
                    palette().mauve,
                    56.0,
                ))
                .child(metric_bar(
                    summary.mem_percent,
                    usage_color(summary.mem_percent),
                ))
                .child(kv(
                    "使用量",
                    format::format_used_of_total(summary.mem_used, summary.mem_total),
                ))
                .child(kv(
                    "スワップ",
                    format!(
                        "{} ({})",
                        format::format_used_of_total(summary.swap_used, summary.swap_total),
                        format::format_percent(summary.swap_percent)
                    ),
                ))
        };

        let storage_io_body = if is_pie {
            let total_io = summary
                .disk_read_rate
                .saturating_add(summary.disk_write_rate);
            let slices = vec![
                PieSlice {
                    label: "読込".into(),
                    value_text: format::format_rate(summary.disk_read_rate).into(),
                    value: summary.disk_read_rate as f32,
                    color: palette().green,
                },
                PieSlice {
                    label: "書込".into(),
                    value_text: format::format_rate(summary.disk_write_rate).into(),
                    value: summary.disk_write_rate as f32,
                    color: palette().yellow,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_rate(total_io),
                    palette().green,
                ))
                .child(kv(
                    "スケール上限",
                    format::format_rate(disk_max_rate as u64),
                ))
        } else {
            v_flex()
                .gap_2()
                .child(kv("読込速度", format::format_rate(summary.disk_read_rate)))
                .child(sparkline(
                    &disk_read_hist,
                    disk_max_rate,
                    palette().green,
                    36.0,
                ))
                .child(kv("書込速度", format::format_rate(summary.disk_write_rate)))
                .child(sparkline(
                    &disk_write_hist,
                    disk_max_rate,
                    palette().yellow,
                    36.0,
                ))
                .child(kv(
                    "スケール上限",
                    format::format_rate(disk_max_rate as u64),
                ))
        };

        let network_io_body = if is_pie {
            let total_net = summary.rx_rate.saturating_add(summary.tx_rate);
            let slices = vec![
                PieSlice {
                    label: "受信".into(),
                    value_text: format::format_rate(summary.rx_rate).into(),
                    value: summary.rx_rate as f32,
                    color: palette().teal,
                },
                PieSlice {
                    label: "送信".into(),
                    value_text: format::format_rate(summary.tx_rate).into(),
                    value: summary.tx_rate as f32,
                    color: palette().peach,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    96.0,
                    format::format_rate(total_net),
                    palette().teal,
                ))
                .child(kv("スケール上限", format::format_rate(net_max_rate as u64)))
        } else {
            v_flex()
                .gap_2()
                .child(kv("受信速度", format::format_rate(summary.rx_rate)))
                .child(sparkline(
                    &summary.rx_history,
                    net_max_rate,
                    palette().teal,
                    36.0,
                ))
                .child(kv("送信速度", format::format_rate(summary.tx_rate)))
                .child(sparkline(
                    &summary.tx_history,
                    net_max_rate,
                    palette().peach,
                    36.0,
                ))
                .child(kv("スケール上限", format::format_rate(net_max_rate as u64)))
        };

        v_flex()
            .id("performance-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .child(section_title("パフォーマンス概要"))
            .child(
                h_flex()
                    .gap_3()
                    .items_stretch()
                    .child(card("CPU", palette().blue, cpu_body).flex_1().min_w_0())
                    .child(card("メモリ", palette().mauve, mem_body).flex_1().min_w_0()),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_stretch()
                    .child(
                        card("ストレージ I/O", palette().green, storage_io_body)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(
                        card("ネットワーク I/O", palette().teal, network_io_body)
                            .flex_1()
                            .min_w_0(),
                    ),
            )
    }

    pub(super) fn storage_view(&mut self, summary: &Summary) -> Stateful<Div> {
        let disk_read_hist: Vec<f32> = self.disk_read_history.iter().copied().collect();
        let disk_write_hist: Vec<f32> = self.disk_write_history.iter().copied().collect();
        let max_rate = disk_read_hist
            .iter()
            .chain(disk_write_hist.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let total_io = summary
            .disk_read_rate
            .saturating_add(summary.disk_write_rate);
        let is_pie = self.chart_style == ChartStyle::Pie;

        let summary_body = if is_pie {
            let slices = vec![
                PieSlice {
                    label: "読込".into(),
                    value_text: format::format_rate(summary.disk_read_rate).into(),
                    value: summary.disk_read_rate as f32,
                    color: palette().green,
                },
                PieSlice {
                    label: "書込".into(),
                    value_text: format::format_rate(summary.disk_write_rate).into(),
                    value: summary.disk_write_rate as f32,
                    color: palette().yellow,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    92.0,
                    format::format_rate(total_io),
                    palette().green,
                ))
                .child(kv(
                    "マウント数",
                    format!("{} ボリューム", summary.disks.len()),
                ))
        } else {
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_4()
                        .child(kv("合計 読込", format::format_rate(summary.disk_read_rate)))
                        .child(kv(
                            "合計 書込",
                            format::format_rate(summary.disk_write_rate),
                        ))
                        .child(kv("合計 I/O", format::format_rate(total_io))),
                )
                .child(sparkline(&disk_read_hist, max_rate, palette().green, 34.0))
                .child(sparkline(
                    &disk_write_hist,
                    max_rate,
                    palette().yellow,
                    34.0,
                ))
                .child(kv("スケール上限", format::format_rate(max_rate as u64)))
        };

        let mut container = v_flex()
            .id("storage-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .child(section_title("ストレージ"))
            .child(card("ストレージ I/O 速度", palette().green, summary_body))
            .child(section_title("ボリューム一覧"));

        if summary.disks.is_empty() {
            container = container.child(
                div()
                    .text_sm()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                    .child("検出されたストレージボリュームはありません。"),
            );
        } else {
            for disk in &summary.disks {
                let body = if is_pie {
                    let free_pct = (100.0 - disk.percent).max(0.0);
                    let slices = vec![
                        PieSlice {
                            label: "使用中".into(),
                            value_text: format::format_bytes(disk.used_bytes).into(),
                            value: disk.percent,
                            color: usage_color(disk.percent),
                        },
                        PieSlice {
                            label: "空き".into(),
                            value_text: format::format_bytes(disk.available_bytes).into(),
                            value: free_pct,
                            color: palette().surface_hi,
                        },
                    ];
                    v_flex()
                        .gap_2()
                        .child(pie_chart_with_legend(
                            &slices,
                            72.0,
                            format!("{:.0}%", disk.percent),
                            usage_color(disk.percent),
                        ))
                        .child(kv(
                            "読込 / 書込",
                            format!(
                                "読 {} · 書 {}",
                                format::format_rate(disk.read_rate),
                                format::format_rate(disk.write_rate)
                            ),
                        ))
                } else {
                    v_flex()
                        .gap_2()
                        .child(metric_bar(disk.percent, usage_color(disk.percent)))
                        .child(kv(
                            "使用容量",
                            format!(
                                "{} ({:.1}%)",
                                format::format_used_of_total(disk.used_bytes, disk.total_bytes),
                                disk.percent
                            ),
                        ))
                        .child(kv("空き容量", format::format_bytes(disk.available_bytes)))
                        .child(kv(
                            "読込 / 書込",
                            format!(
                                "読 {} · 書 {}",
                                format::format_rate(disk.read_rate),
                                format::format_rate(disk.write_rate)
                            ),
                        ))
                };
                container = container.child(card(&disk.mount, usage_color(disk.percent), body));
            }
        }
        container
    }

    pub(super) fn network_view(&mut self, summary: &Summary) -> Stateful<Div> {
        let max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let total_net = summary.rx_rate.saturating_add(summary.tx_rate);
        let is_pie = self.chart_style == ChartStyle::Pie;

        let summary_body = if is_pie {
            let slices = vec![
                PieSlice {
                    label: "受信".into(),
                    value_text: format::format_rate(summary.rx_rate).into(),
                    value: summary.rx_rate as f32,
                    color: palette().teal,
                },
                PieSlice {
                    label: "送信".into(),
                    value_text: format::format_rate(summary.tx_rate).into(),
                    value: summary.tx_rate as f32,
                    color: palette().peach,
                },
            ];
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &slices,
                    92.0,
                    format::format_rate(total_net),
                    palette().teal,
                ))
                .child(kv("スケール上限", format::format_rate(max_rate as u64)))
        } else {
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_4()
                        .child(kv("受信速度", format::format_rate(summary.rx_rate)))
                        .child(kv("送信速度", format::format_rate(summary.tx_rate)))
                        .child(kv("合計", format::format_rate(total_net))),
                )
                .child(sparkline(
                    &summary.rx_history,
                    max_rate,
                    palette().teal,
                    34.0,
                ))
                .child(sparkline(
                    &summary.tx_history,
                    max_rate,
                    palette().peach,
                    34.0,
                ))
                .child(kv("スケール上限", format::format_rate(max_rate as u64)))
        };

        let interfaces: Vec<(String, u64, u64)> = self
            .dashboard
            .snapshot()
            .map(|s| {
                s.network
                    .interfaces
                    .iter()
                    .map(|iface| {
                        (
                            iface.name.clone(),
                            iface.received_bytes,
                            iface.transmitted_bytes,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut container = v_flex()
            .id("network-view")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_3()
            .child(section_title("ネットワーク"))
            .child(card("スループット", palette().teal, summary_body))
            .child(section_title("インターフェース一覧"));

        if interfaces.is_empty() {
            container = container.child(
                div()
                    .text_sm()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().base)))
                    .child("検出されたネットワークインターフェースはありません。"),
            );
        } else {
            for (name, rx_total, tx_total) in interfaces {
                let body = v_flex()
                    .gap_1()
                    .child(kv("累積受信", format::format_bytes(rx_total)))
                    .child(kv("累積送信", format::format_bytes(tx_total)));
                let label = self.display(&name);
                container = container.child(card(&label, palette().teal, body));
            }
        }
        container
    }
}
