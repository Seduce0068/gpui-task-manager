use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use tm_core::{GpuSnapshot, ProcessKey, ProcessSnapshot, ProcessStatus};

use super::model::{ChartStyle, DiskRow, NavSection, Summary};
use super::ui_snapshot::{assert_semantic_snapshot, render_semantic_snapshot, SemanticUiState};
use crate::app_icons::{AppIconCache, DesktopIconIndex};

struct TempIconEnv {
    root: PathBuf,
    index: DesktopIconIndex,
}

impl TempIconEnv {
    fn new(tag: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("tm-ui-snap-{tag}-{unique}"));
        let apps_dir = root.join("applications");
        let icons_root = root.join("icons");
        let edge_dir = icons_root.join("hicolor/128x128/apps");
        let firefox_dir = icons_root.join("hicolor/48x48/apps");
        let breeze_dir = icons_root.join("breeze/apps/48");

        fs::create_dir_all(&apps_dir).expect("apps dir");
        fs::create_dir_all(&edge_dir).expect("edge dir");
        fs::create_dir_all(&firefox_dir).expect("firefox dir");
        fs::create_dir_all(&breeze_dir).expect("breeze dir");

        fs::write(edge_dir.join("microsoft-edge.png"), b"png").expect("edge png");
        fs::write(firefox_dir.join("firefox.png"), b"png").expect("firefox png");
        fs::write(breeze_dir.join("chromium.svg"), b"<svg/>").expect("chromium svg");

        fs::write(
            apps_dir.join("microsoft-edge.desktop"),
            "[Desktop Entry]\nName=Microsoft Edge\nExec=/usr/bin/microsoft-edge-stable %U\nIcon=microsoft-edge\nCategories=Network;WebBrowser;\n",
        )
        .expect("edge desktop");
        fs::write(
            apps_dir.join("firefox.desktop"),
            "[Desktop Entry]\nName=Firefox\nExec=/usr/bin/firefox %U\nIcon=firefox\nCategories=Network;WebBrowser;\n",
        )
        .expect("firefox desktop");

        let index = DesktopIconIndex::from_dirs(&[apps_dir], vec![icons_root]);
        Self { root, index }
    }
}

impl Drop for TempIconEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn fixture_summary(with_gpu: bool) -> Summary {
    let gpus = if with_gpu {
        vec![GpuSnapshot {
            name: "NVIDIA GeForce GTX 1660 SUPER".to_string(),
            utilization_percent: Some(18.0),
            memory_used_bytes: Some(2_362_232_013),
            memory_total_bytes: Some(6_442_450_944),
            temperature_c: Some(44.0),
        }]
    } else {
        Vec::new()
    };

    Summary {
        cpu_total: 42.5,
        cores: vec![20.0, 45.0, 50.0, 55.0],
        load: [1.5, 1.2, 0.9],
        uptime_secs: 3600,
        frequency_mhz: Some(3950),
        mem_used: 8 * 1024 * 1024 * 1024,
        mem_total: 16 * 1024 * 1024 * 1024,
        mem_percent: 50.0,
        swap_used: 1024 * 1024 * 1024,
        swap_total: 4 * 1024 * 1024 * 1024,
        swap_percent: 25.0,
        rx_rate: 37_683,
        tx_rate: 4_096,
        disk_read_rate: 0,
        disk_write_rate: 0,
        process_count: 6,
        visible_count: 6,
        hostname: "test-host".to_string(),
        kernel: "7.0.0".to_string(),
        sampled_at: None,
        paused: false,
        interval_ms: 1000,
        disks: vec![DiskRow {
            mount: "/".to_string(),
            percent: 78.0,
            used_bytes: 780 * 1024 * 1024 * 1024,
            total_bytes: 1000 * 1024 * 1024 * 1024,
            available_bytes: 220 * 1024 * 1024 * 1024,
            read_rate: 0,
            write_rate: 0,
        }],
        gpus,
        cpu_history: vec![30.0, 42.5],
        mem_history: vec![48.0, 50.0],
        rx_history: vec![1024.0, 37_683.0],
        tx_history: vec![512.0, 4_096.0],
    }
}

fn fixture_processes() -> Vec<ProcessSnapshot> {
    let make = |pid: u32,
                ppid: Option<u32>,
                name: &str,
                command: &str,
                cpu: f32,
                mem: u64,
                status: ProcessStatus| ProcessSnapshot {
        key: ProcessKey::new(pid, 1),
        name: name.to_string(),
        command: command.to_string(),
        status,
        cpu_percent: cpu,
        memory_bytes: mem,
        threads: Some(4),
        parent_pid: ppid,
        ..ProcessSnapshot::default()
    };

    vec![
        make(
            1001,
            Some(1),
            "chrome",
            "/home/u/.cache/ms-playwright/chromium-1260/chrome-linux64/chrome",
            3.5,
            180 * 1024 * 1024,
            ProcessStatus::Sleeping,
        ),
        make(
            1002,
            Some(1),
            "msedge",
            "/opt/microsoft/msedge/msedge --app-id=unknownpwa",
            1.2,
            120 * 1024 * 1024,
            ProcessStatus::Sleeping,
        ),
        make(
            1003,
            Some(1002),
            "msedge",
            "msedge <defunct>",
            0.0,
            0,
            ProcessStatus::Zombie,
        ),
        make(
            1004,
            Some(1),
            "firefox-bin",
            "/usr/bin/firefox",
            7.5,
            512 * 1024 * 1024,
            ProcessStatus::Running,
        ),
        make(
            2001,
            Some(1),
            "kiri",
            "/usr/bin/kiri-daemon",
            0.2,
            16 * 1024 * 1024,
            ProcessStatus::Sleeping,
        ),
        make(
            2002,
            Some(1),
            "systemd-journal",
            "/usr/lib/systemd/systemd-journald",
            0.5,
            32 * 1024 * 1024,
            ProcessStatus::Sleeping,
        ),
    ]
}

#[test]
fn semantic_snapshot_processes_pie_wide_expanded() {
    let env = TempIconEnv::new("pie-wide");
    let mut cache = AppIconCache::new(env.index.clone(), 64);
    let summary = fixture_summary(true);
    let processes = fixture_processes();
    let visible: Vec<usize> = (0..processes.len()).collect();

    let snapshot = render_semantic_snapshot(
        &summary,
        &processes,
        &visible,
        &mut cache,
        SemanticUiState {
            nav_section: NavSection::Processes,
            chart_style: ChartStyle::Pie,
            viewport_width: 1280.0,
            group_by_type: true,
            apps_group_collapsed: false,
            bg_group_collapsed: false,
            show_app_icons: true,
        },
    );

    assert_semantic_snapshot("processes_pie_wide_expanded", &snapshot);
}

#[test]
fn semantic_snapshot_processes_bar_narrow_apps_collapsed() {
    let env = TempIconEnv::new("bar-narrow");
    let mut cache = AppIconCache::new(env.index.clone(), 64);
    let summary = fixture_summary(false);
    let processes = fixture_processes();
    let visible: Vec<usize> = (0..processes.len()).collect();

    let snapshot = render_semantic_snapshot(
        &summary,
        &processes,
        &visible,
        &mut cache,
        SemanticUiState {
            nav_section: NavSection::Processes,
            chart_style: ChartStyle::Bar,
            viewport_width: 800.0,
            group_by_type: true,
            apps_group_collapsed: true,
            bg_group_collapsed: false,
            show_app_icons: true,
        },
    );

    assert_semantic_snapshot("processes_bar_narrow_apps_collapsed", &snapshot);
}

#[test]
fn semantic_snapshot_detects_browser_glyph_fallback_regression() {
    let mut empty_cache = AppIconCache::new(DesktopIconIndex::default(), 64);
    let summary = fixture_summary(true);
    let processes = fixture_processes();
    let visible: Vec<usize> = (0..processes.len()).collect();

    let snapshot = render_semantic_snapshot(
        &summary,
        &processes,
        &visible,
        &mut empty_cache,
        SemanticUiState::default(),
    );

    assert!(
        snapshot.contains("[glyph:◎] chrome"),
        "missing icon index must surface ◎ fallback in semantic snapshot:\n{snapshot}"
    );
    assert!(
        snapshot.contains("[glyph:◎] msedge"),
        "missing icon index must surface ◎ fallback in semantic snapshot:\n{snapshot}"
    );
}
