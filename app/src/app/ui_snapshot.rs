//! Deterministic, AI-readable YAML semantic snapshots of the GPUI shell state.
//!
//! Captures the presentation tree right before pixel rendering—card order,
//! formatted overview metrics, responsive layout geometry, process group
//! collapse state, deduplication, and icon vs. glyph fallback—without needing
//! a display server or GPU.

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use tm_core::format;
use tm_core::ProcessSnapshot;

use super::model::{
    responsive_layout, ChartStyle, DisplayRow, NavSection, OverviewCardKind, Summary,
};
use super::processes::{accumulate_group_totals, build_grouped_display_rows};
use crate::app_icons::AppIconCache;

/// Shell view options that shape the rendered semantic UI tree.
#[derive(Clone, Copy, Debug)]
pub(super) struct SemanticUiState {
    pub(super) nav_section: NavSection,
    pub(super) chart_style: ChartStyle,
    pub(super) viewport_width: f32,
    pub(super) group_by_type: bool,
    pub(super) apps_group_collapsed: bool,
    pub(super) bg_group_collapsed: bool,
    pub(super) show_app_icons: bool,
}

impl Default for SemanticUiState {
    fn default() -> Self {
        Self {
            nav_section: NavSection::Processes,
            chart_style: ChartStyle::Pie,
            viewport_width: 1280.0,
            group_by_type: true,
            apps_group_collapsed: false,
            bg_group_collapsed: false,
            show_app_icons: true,
        }
    }
}

/// Renders a deterministic YAML semantic snapshot of the overview cards and
/// process list using the exact production grouping and icon-resolution logic.
pub(super) fn render_semantic_snapshot(
    summary: &Summary,
    processes: &[ProcessSnapshot],
    visible: &[usize],
    icon_cache: &mut AppIconCache,
    state: SemanticUiState,
) -> String {
    let layout = responsive_layout(state.viewport_width);
    let (app_totals, bg_totals) = accumulate_group_totals(processes, icon_cache);

    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "view: {}", nav_key(state.nav_section));
    let _ = writeln!(out, "chart_style: {}", chart_key(state.chart_style));
    let _ = writeln!(out, "layout:");
    let _ = writeln!(out, "  viewport_width: {:.0}", state.viewport_width);
    let _ = writeln!(out, "  overview_columns: {}", layout.overview_columns);
    let _ = writeln!(out, "  filter_box_width: {:.0}", layout.filter_box_width);
    let _ = writeln!(out, "  details_width: {:.0}", layout.details_width);

    // Overview cards strictly follow the shared production `OverviewCardKind::ORDER`.
    let _ = writeln!(out, "overview_cards:");
    for kind in OverviewCardKind::ORDER {
        let title = kind.title();
        match kind {
            OverviewCardKind::Cpu => {
                let idle_cpu = (100.0 - summary.cpu_total).max(0.0);
                let _ = writeln!(
                    out,
                    "  - title: {title}\n    usage: {}\n    cores: {}\n    app_cpu: {}\n    bg_cpu: {}\n    idle_cpu: {}",
                    format::format_percent(summary.cpu_total),
                    summary.cores.len(),
                    format::format_percent(app_totals.cpu_percent),
                    format::format_percent(bg_totals.cpu_percent),
                    format::format_percent(idle_cpu),
                );
            }
            OverviewCardKind::Memory => {
                let _ = writeln!(
                    out,
                    "  - title: {title}\n    usage: {}\n    used: {}\n    swap: {}",
                    format::format_percent(summary.mem_percent),
                    format::format_used_of_total(summary.mem_used, summary.mem_total),
                    format::format_used_of_total(summary.swap_used, summary.swap_total),
                );
            }
            OverviewCardKind::Gpu => {
                if let Some(gpu) = summary.gpus.first() {
                    let util = gpu
                        .utilization_percent
                        .map(format::format_percent)
                        .unwrap_or_else(|| "—".to_string());
                    let vram = match (gpu.memory_used_bytes, gpu.memory_total_bytes) {
                        (Some(used), Some(total)) if total > 0 => {
                            format::format_used_of_total(used, total)
                        }
                        _ => "—".to_string(),
                    };
                    let temp = gpu
                        .temperature_c
                        .map(|c| format!("{c:.0}C"))
                        .unwrap_or_else(|| "—".to_string());
                    let _ = writeln!(
                        out,
                        "  - title: {title}\n    name: {}\n    usage: {}\n    vram: {}\n    temp: {}",
                        gpu.name, util, vram, temp,
                    );
                } else {
                    let _ = writeln!(out, "  - title: {title}\n    status: unavailable");
                }
            }
            OverviewCardKind::System => {
                let root_disk = summary
                    .disks
                    .first()
                    .map(|d| format!("{} ({})", d.mount, format::format_percent(d.percent)))
                    .unwrap_or_else(|| "—".to_string());
                let _ = writeln!(
                    out,
                    "  - title: {title}\n    disk: {}\n    processes: {}",
                    root_disk, summary.process_count,
                );
            }
            OverviewCardKind::Network => {
                let _ = writeln!(
                    out,
                    "  - title: {title}\n    rx: {}\n    tx: {}",
                    format::format_rate(summary.rx_rate),
                    format::format_rate(summary.tx_rate),
                );
            }
        }
    }

    if state.group_by_type {
        let rows = build_grouped_display_rows(
            processes,
            visible,
            icon_cache,
            state.apps_group_collapsed,
            state.bg_group_collapsed,
        );
        let _ = writeln!(out, "process_groups:");
        for row in rows {
            match row {
                DisplayRow::GroupHeader {
                    group,
                    totals,
                    collapsed,
                } => {
                    let state_label = if collapsed { "collapsed" } else { "expanded" };
                    let _ = writeln!(
                        out,
                        "  - group: {}\n    id: {}\n    count: {}\n    state: {}\n    cpu: {}\n    memory: {}",
                        group.label(),
                        group.id(),
                        totals.count,
                        state_label,
                        format::format_percent(totals.cpu_percent),
                        format::format_bytes(totals.memory_bytes),
                    );
                    if !collapsed && totals.count > 0 {
                        let _ = writeln!(out, "    rows:");
                    }
                }
                DisplayRow::Process { visible_index } => {
                    let proc_snap = &processes[visible[visible_index]];
                    let badge = format_icon_badge(proc_snap, icon_cache, state.show_app_icons);
                    let _ = writeln!(
                        out,
                        "      - {badge}{} (pid={}, cpu={}, mem={})",
                        proc_snap.name,
                        proc_snap.key.pid,
                        format::format_percent(proc_snap.cpu_percent),
                        format::format_bytes(proc_snap.memory_bytes),
                    );
                }
            }
        }
    } else {
        let _ = writeln!(out, "processes:");
        for &idx in visible {
            let proc_snap = &processes[idx];
            let badge = format_icon_badge(proc_snap, icon_cache, state.show_app_icons);
            let _ = writeln!(
                out,
                "  - {badge}{} (pid={}, cpu={}, mem={})",
                proc_snap.name,
                proc_snap.key.pid,
                format::format_percent(proc_snap.cpu_percent),
                format::format_bytes(proc_snap.memory_bytes),
            );
        }
    }

    out
}

fn format_icon_badge(
    proc_snap: &ProcessSnapshot,
    icon_cache: &mut AppIconCache,
    show_app_icons: bool,
) -> String {
    if !show_app_icons {
        return String::new();
    }
    let resolved = icon_cache.lookup(&proc_snap.name, &proc_snap.command);
    if resolved.icon_path.is_some() {
        let label = resolved.icon_name.as_deref().unwrap_or("resolved");
        format!("[icon:{label}] ")
    } else {
        format!("[glyph:{}] ", resolved.category.glyph())
    }
}

const fn nav_key(nav: NavSection) -> &'static str {
    match nav {
        NavSection::Processes => "processes",
        NavSection::Performance => "performance",
        NavSection::Storage => "storage",
        NavSection::Network => "network",
    }
}

const fn chart_key(style: ChartStyle) -> &'static str {
    match style {
        ChartStyle::Bar => "bar",
        ChartStyle::Pie => "pie",
    }
}

/// Compares `actual` against `app/tests/snapshots/{name}.snap.yaml`.
///
/// Set `UPDATE_SNAPSHOTS=1` to write or update the golden snapshot file.
pub(super) fn assert_semantic_snapshot(name: &str, actual: &str) {
    let path = snapshot_path(name);
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create snapshots directory");
        }
        fs::write(&path, actual).expect("write semantic snapshot");
        return;
    }

    let expected = fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "missing semantic snapshot {} ({err}); run `UPDATE_SNAPSHOTS=1 cargo test` to generate it",
            path.display()
        )
    });

    if expected != actual {
        let diff = format_line_diff(&expected, actual);
        panic!(
            "semantic UI snapshot mismatch for `{name}` ({}):\n{diff}\nRun `UPDATE_SNAPSHOTS=1 cargo test` if the UI change is intentional.",
            path.display()
        );
    }
}

fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("snapshots")
        .join(format!("{name}.snap.yaml"))
}

fn format_line_diff(expected: &str, actual: &str) -> String {
    let exp_lines: Vec<&str> = expected.lines().collect();
    let act_lines: Vec<&str> = actual.lines().collect();
    let max_len = exp_lines.len().max(act_lines.len());
    let mut out = String::new();
    for i in 0..max_len {
        let exp = exp_lines.get(i).copied();
        let act = act_lines.get(i).copied();
        if exp != act {
            if let Some(line) = exp {
                let _ = writeln!(out, "-{:>3}: {line}", i + 1);
            }
            if let Some(line) = act {
                let _ = writeln!(out, "+{:>3}: {line}", i + 1);
            }
        }
    }
    out
}
