//! Overview cards (bar and pie chart styles) and process grouping totals.

use super::*;

impl TaskManagerApp {
    pub(super) fn compute_group_totals(&mut self) -> (GroupTotals, GroupTotals) {
        let Some(snap) = self.dashboard.snapshot() else {
            return (GroupTotals::default(), GroupTotals::default());
        };
        super::processes::accumulate_group_totals(&snap.processes, &mut self.app_icon_cache)
    }

    pub(super) fn overview(&mut self, summary: &Summary, layout: ResponsiveLayout) -> Div {
        if self.chart_style == ChartStyle::Pie {
            return self.overview_pie(summary, layout);
        }
        let max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let frequency = summary
            .frequency_mhz
            .map(|mhz| format!(" / {:.2} GHz", mhz as f32 / 1_000.0))
            .unwrap_or_default();

        let cpu_card = card(
            "CPU",
            palette().blue,
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    usage_color(summary.cpu_total),
                                    palette().mantle,
                                )))
                                .child(format::format_percent(summary.cpu_total)),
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
                                .child(format!("{} コア{}", summary.cores.len(), frequency)),
                        ),
                )
                .child(sparkline(&summary.cpu_history, 100.0, palette().blue, 34.0))
                .child(
                    h_flex().items_end().gap(px(2.0)).h(px(16.0)).children(
                        summary
                            .cores
                            .iter()
                            .map(|&percent| {
                                div()
                                    .flex_1()
                                    .h(px(((percent / 100.0) * 16.0).max(1.0)))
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
                        .child(format!(
                            "Load {}",
                            format::format_load_average(summary.load)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let memory_card = card(
            "メモリ",
            palette().mauve,
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    usage_color(summary.mem_percent),
                                    palette().mantle,
                                )))
                                .child(format::format_percent(summary.mem_percent)),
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
                                .child(format::format_used_of_total(
                                    summary.mem_used,
                                    summary.mem_total,
                                )),
                        ),
                )
                .child(metric_bar(
                    summary.mem_percent,
                    usage_color(summary.mem_percent),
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
                                .child(format::format_used_of_total(
                                    summary.swap_used,
                                    summary.swap_total,
                                )),
                        ),
                )
                .child(metric_bar(summary.swap_percent, palette().peach))
                .child(sparkline(
                    &summary.mem_history,
                    100.0,
                    palette().mauve,
                    22.0,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "空き {}",
                            format::format_bytes(
                                summary.mem_total.saturating_sub(summary.mem_used)
                            )
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let gpu_history: Vec<f32> = self.gpu_history.iter().copied().collect();
        let gpu_body = if let Some(gpu) = summary.gpus.first() {
            let util_text = gpu
                .utilization_percent
                .map(format::format_percent)
                .unwrap_or_else(|| "—".to_string());
            let util_color = gpu
                .utilization_percent
                .map(usage_color)
                .unwrap_or_else(|| palette().muted);
            let vram_pct = gpu.memory_used_percent().unwrap_or(0.0);
            let vram_text = match (gpu.memory_used_bytes, gpu.memory_total_bytes) {
                (Some(used), Some(total)) if total > 0 => format::format_used_of_total(used, total),
                _ => "—".to_string(),
            };
            let footer_text = match (gpu.temperature_c, summary.gpus.len()) {
                (Some(t), count) if count > 1 => format!("温度 {t:.0}°C · GPU {count} 基"),
                (Some(t), _) => format!("温度 {t:.0}°C"),
                (None, count) if count > 1 => format!("温度 — · GPU {count} 基"),
                (None, _) => "温度 —".to_string(),
            };
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(util_color, palette().mantle)))
                                .child(util_text),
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
                                .child(gpu.name.clone()),
                        ),
                )
                .child(sparkline(&gpu_history, 100.0, palette().peach, 28.0))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .justify_between()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(div().flex_shrink_0().child("VRAM"))
                        .child(div().min_w_0().truncate().child(vram_text)),
                )
                .child(metric_bar(vram_pct, usage_color(vram_pct)))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(footer_text),
                )
        } else {
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child("GPU 検出なし"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().dim, palette().mantle)))
                        .child("nvidia-smi / DRM sysfs から取得できません"),
                )
        };

        let gpu_card = card("GPU", palette().peach, gpu_body)
            .h(px(OVERVIEW_CARD_HEIGHT))
            .flex_1()
            .min_w_0();

        let network_card = card(
            "ネットワーク",
            palette().teal,
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(on_fill_text_color(
                                    palette().teal,
                                    palette().mantle,
                                )))
                                .child(format::format_rate(summary.rx_rate)),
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
                .child(sparkline(
                    &summary.rx_history,
                    max_rate,
                    palette().teal,
                    22.0,
                ))
                .child(
                    h_flex()
                        .items_end()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(on_fill_text_color(
                                    palette().peach,
                                    palette().mantle,
                                )))
                                .child(format::format_rate(summary.tx_rate)),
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
                .child(sparkline(
                    &summary.tx_history,
                    max_rate,
                    palette().peach,
                    14.0,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "スケール上限 {}",
                            format::format_rate(max_rate as u64)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let disk_rows: Vec<Div> = summary
            .disks
            .iter()
            .take(2)
            .map(|disk| {
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .justify_between()
                            .text_xs()
                            .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                            .child(div().min_w_0().truncate().child(disk.mount.clone()))
                            .child(div().flex_shrink_0().child(format!("{:.0}%", disk.percent))),
                    )
                    .child(metric_bar(disk.percent, usage_color(disk.percent)))
            })
            .collect();

        let mut system_body = v_flex()
            .gap_1()
            .child(kv("ホスト", summary.hostname.clone()))
            .child(kv("稼働時間", format::format_duration(summary.uptime_secs)))
            .child(kv("プロセス", format::format_count(summary.process_count)))
            .child(kv(
                "ストレージ I/O",
                format!(
                    "読 {} · 書 {}",
                    format::format_rate(summary.disk_read_rate),
                    format::format_rate(summary.disk_write_rate)
                ),
            ))
            .children(disk_rows);
        let components = self
            .dashboard
            .snapshot()
            .map(|s| s.components.as_slice())
            .unwrap_or(&[]);
        if components.is_empty() {
            system_body = system_body.child(kv("温度", "センサーなし".to_string()));
        } else {
            for component in components.iter().take(2) {
                let label = if component.label.is_empty() {
                    "センサー".to_string()
                } else {
                    self.display(&component.label)
                };
                let value = match (
                    component.temperature_c,
                    component.max_c,
                    component.critical_c,
                ) {
                    (Some(t), Some(max), Some(crit)) => {
                        format!("{t:.0}°C (max {max:.0}° / crit {crit:.0}°)")
                    }
                    (Some(t), Some(max), None) => format!("{t:.0}°C (max {max:.0}°)"),
                    (Some(t), None, Some(crit)) => format!("{t:.0}°C (crit {crit:.0}°)"),
                    (Some(t), None, None) => format!("{t:.0}°C"),
                    _ => "—".to_string(),
                };
                system_body = system_body.child(kv(&label, value));
            }
        }

        let system_card = card("システム", palette().green, system_body)
            .h(px(OVERVIEW_CARD_HEIGHT))
            .flex_1()
            .min_w_0();

        if layout.overview_columns <= 2 {
            v_flex()
                .gap_3()
                .px_4()
                .py_3()
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(cpu_card)
                        .child(memory_card),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(gpu_card)
                        .child(system_card),
                )
                .child(h_flex().gap_3().items_start().child(network_card))
        } else {
            h_flex().gap_3().px_4().py_3().items_start().children(vec![
                cpu_card,
                memory_card,
                gpu_card,
                system_card,
                network_card,
            ])
        }
    }

    pub(super) fn overview_pie(&mut self, summary: &Summary, layout: ResponsiveLayout) -> Div {
        let (app_totals, bg_totals) = self.compute_group_totals();
        let max_rate = summary
            .rx_history
            .iter()
            .chain(summary.tx_history.iter())
            .copied()
            .fold(1_024.0f32, f32::max);
        let frequency = summary
            .frequency_mhz
            .map(|mhz| format!(" / {:.2} GHz", mhz as f32 / 1_000.0))
            .unwrap_or_default();

        let idle_cpu = (100.0 - summary.cpu_total).max(0.0);
        let cpu_slices = vec![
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
                value_text: format::format_percent(idle_cpu).into(),
                value: idle_cpu,
                color: palette().surface_hi,
            },
        ];
        let cpu_card = card(
            "CPU",
            palette().blue,
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &cpu_slices,
                    76.0,
                    format::format_percent(summary.cpu_total),
                    usage_color(summary.cpu_total),
                ))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "{} コア{} · Load {}",
                            summary.cores.len(),
                            frequency,
                            format::format_load_average(summary.load)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let free_mem = summary.mem_total.saturating_sub(summary.mem_used);
        let mem_slices = vec![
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
                value_text: format::format_bytes(free_mem).into(),
                value: free_mem as f32,
                color: palette().surface_hi,
            },
        ];
        let memory_card = card(
            "メモリ",
            palette().mauve,
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &mem_slices,
                    76.0,
                    format::format_percent(summary.mem_percent),
                    usage_color(summary.mem_percent),
                ))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "スワップ {} ({})",
                            format::format_used_of_total(summary.swap_used, summary.swap_total),
                            format::format_percent(summary.swap_percent)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let gpu_pie_body = if let Some(gpu) = summary.gpus.first() {
            let (gpu_slices, center_text, center_color) =
                if let Some(util) = gpu.utilization_percent {
                    let idle = (100.0 - util).max(0.0);
                    (
                        vec![
                            PieSlice {
                                label: "使用".into(),
                                value_text: format::format_percent(util).into(),
                                value: util,
                                color: usage_color(util),
                            },
                            PieSlice {
                                label: "空き".into(),
                                value_text: format::format_percent(idle).into(),
                                value: idle,
                                color: palette().surface_hi,
                            },
                        ],
                        format::format_percent(util),
                        usage_color(util),
                    )
                } else if let Some(vram_pct) = gpu.memory_used_percent() {
                    let free_pct = (100.0 - vram_pct).max(0.0);
                    (
                        vec![
                            PieSlice {
                                label: "VRAM".into(),
                                value_text: format!("{vram_pct:.0}%").into(),
                                value: vram_pct,
                                color: palette().peach,
                            },
                            PieSlice {
                                label: "空き".into(),
                                value_text: format!("{free_pct:.0}%").into(),
                                value: free_pct,
                                color: palette().surface_hi,
                            },
                        ],
                        format!("{vram_pct:.0}%"),
                        usage_color(vram_pct),
                    )
                } else {
                    (
                        vec![PieSlice {
                            label: "不明".into(),
                            value_text: "—".into(),
                            value: 1.0,
                            color: palette().surface_hi,
                        }],
                        "—".to_string(),
                        palette().muted,
                    )
                };
            let vram_line = match (
                gpu.memory_used_bytes,
                gpu.memory_total_bytes,
                gpu.temperature_c,
            ) {
                (Some(used), Some(total), Some(t)) if total > 0 => {
                    format!(
                        "VRAM {} · {t:.0}°C",
                        format::format_used_of_total(used, total)
                    )
                }
                (Some(used), Some(total), None) if total > 0 => {
                    format!("VRAM {}", format::format_used_of_total(used, total))
                }
                (_, _, Some(t)) => format!("温度 {t:.0}°C"),
                _ => "VRAM —".to_string(),
            };
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &gpu_slices,
                    72.0,
                    center_text,
                    center_color,
                ))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(vram_line),
                )
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(gpu.name.clone()),
                )
        } else {
            v_flex().gap_2().child(
                div()
                    .text_xs()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child("GPU 検出なし"),
            )
        };
        let gpu_card = card("GPU", palette().peach, gpu_pie_body)
            .h(px(OVERVIEW_CARD_HEIGHT))
            .flex_1()
            .min_w_0();

        let total_net = summary.rx_rate.saturating_add(summary.tx_rate);
        let net_slices = vec![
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
        let network_card = card(
            "ネットワーク",
            palette().teal,
            v_flex()
                .gap_2()
                .child(pie_chart_with_legend(
                    &net_slices,
                    76.0,
                    format::format_rate(total_net),
                    palette().teal,
                ))
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                        .child(format!(
                            "スケール上限 {}",
                            format::format_rate(max_rate as u64)
                        )),
                ),
        )
        .h(px(OVERVIEW_CARD_HEIGHT))
        .flex_1()
        .min_w_0();

        let mut system_body = v_flex().gap_2();
        if let Some(disk) = summary.disks.first() {
            let free_pct = (100.0 - disk.percent).max(0.0);
            let disk_slices = vec![
                PieSlice {
                    label: disk.mount.clone().into(),
                    value_text: format!("{:.0}%", disk.percent).into(),
                    value: disk.percent,
                    color: usage_color(disk.percent),
                },
                PieSlice {
                    label: "空き".into(),
                    value_text: format!("{free_pct:.0}%").into(),
                    value: free_pct,
                    color: palette().surface_hi,
                },
            ];
            system_body = system_body.child(pie_chart_with_legend(
                &disk_slices,
                72.0,
                format!("{:.0}%", disk.percent),
                usage_color(disk.percent),
            ));
        }
        system_body = system_body
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "I/O 読 {} · 書 {}",
                        format::format_rate(summary.disk_read_rate),
                        format::format_rate(summary.disk_write_rate)
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(rgb(on_fill_text_color(palette().muted, palette().mantle)))
                    .child(format!(
                        "稼働 {} · {} プロセス",
                        format::format_duration(summary.uptime_secs),
                        format::format_count(summary.process_count)
                    )),
            );
        let system_card = card("システム", palette().green, system_body)
            .h(px(OVERVIEW_CARD_HEIGHT))
            .flex_1()
            .min_w_0();

        if layout.overview_columns <= 2 {
            v_flex()
                .gap_3()
                .px_4()
                .py_3()
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(cpu_card)
                        .child(memory_card),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(gpu_card)
                        .child(system_card),
                )
                .child(h_flex().gap_3().items_start().child(network_card))
        } else {
            h_flex().gap_3().px_4().py_3().items_start().children(vec![
                cpu_card,
                memory_card,
                gpu_card,
                system_card,
                network_card,
            ])
        }
    }
}
