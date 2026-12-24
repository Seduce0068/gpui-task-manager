#[test]
fn real_app_icons_render_without_outer_badge_frame() {
    let processes = include_str!("processes.rs");
    let branch = processes
        .split("if let Some(path) = icon.icon_path")
        .nth(1)
        .expect("real icon branch")
        .split(".into_any_element()")
        .next()
        .expect("real icon branch terminator");
    let outer = branch
        .split(".with_fallback(")
        .next()
        .expect("image element");
    for forbidden in [
        ".rounded_sm()",
        ".bg(rgb(palette().surface))",
        ".border_1()",
        ".border_color(",
    ] {
        assert!(
            !outer.contains(forbidden),
            "real icon container must not draw a badge frame ({forbidden}): {outer}"
        );
    }
    let fallback = branch
        .split(".with_fallback(")
        .nth(1)
        .expect("glyph fallback");
    for required in [
        ".rounded_sm()",
        ".bg(rgb(palette().surface))",
        ".border_1()",
        ".border_color(",
    ] {
        assert!(
            fallback.contains(required),
            "glyph fallback must keep the badge appearance ({required}): {fallback}"
        );
    }
}

#[test]
fn applications_group_deduplicates_helpers_zombies_daemons_and_children() {
    use super::processes::{accumulate_group_totals, classify_foreground_apps};
    use crate::app_icons::{AppIconCache, DesktopIconIndex};
    use tm_core::{ProcessKey, ProcessSnapshot, ProcessStatus};

    let make = |pid: u32, ppid: Option<u32>, name: &str, command: &str, status: ProcessStatus| {
        ProcessSnapshot {
            key: ProcessKey::new(pid, 100),
            name: name.to_string(),
            command: command.to_string(),
            status,
            cpu_percent: 1.0,
            memory_bytes: 1_000,
            threads: Some(2),
            parent_pid: ppid,
            ..ProcessSnapshot::default()
        }
    };

    let processes = vec![
        // Primary VS Code window
        make(1000, Some(1), "code", "/usr/share/code/code /home/u/proj", ProcessStatus::Sleeping),
        // VS Code LSP / extension helpers (--node-ipc --clientProcessId=...)
        make(
            1001,
            Some(1000),
            "code",
            "/usr/share/code/code /home/u/.vscode/extensions/eslint/server.js --node-ipc --clientProcessId=1000",
            ProcessStatus::Sleeping,
        ),
        make(
            1002,
            Some(1),
            "code",
            "/usr/share/code/code /usr/share/code/resources/app/extensions/html/serverMain --node-ipc --clientProcessId=1000",
            ProcessStatus::Sleeping,
        ),
        // Primary Edge browser + zombie children
        make(2000, Some(1), "msedge", "/opt/microsoft/msedge/msedge", ProcessStatus::Running),
        make(2001, Some(2000), "msedge", "msedge <defunct>", ProcessStatus::Zombie),
        make(2002, Some(1), "msedge", "msedge <defunct>", ProcessStatus::Zombie),
        // Reparented duplicate msedge helper without flags
        make(2003, Some(1), "msedge", "/opt/microsoft/msedge/msedge", ProcessStatus::Sleeping),
        // Remote desktop & daemon processes
        make(
            3000,
            Some(1),
            "chrome-remote-d",
            "/usr/bin/python3 /opt/google/chrome-remote-desktop/chrome-remote-desktop --child-process",
            ProcessStatus::Sleeping,
        ),
        make(
            3001,
            Some(3000),
            "chrome-remote-d",
            "/opt/google/chrome-remote-desktop/chrome-remote-desktop-host --host-config=/tmp/cfg",
            ProcessStatus::Sleeping,
        ),
        make(3002, Some(1), "kiri", "/usr/bin/kiri-daemon", ProcessStatus::Sleeping),
        // Independent foreground app
        make(4000, Some(1), "firefox-bin", "/usr/bin/firefox", ProcessStatus::Running),
        // Direct child of firefox-bin
        make(4001, Some(4000), "firefox-bin", "/usr/bin/firefox", ProcessStatus::Sleeping),
    ];

    let mut cache = AppIconCache::new(DesktopIconIndex::default(), 64);
    let flags = classify_foreground_apps(&processes, &mut cache);

    // Only the primary instances of code (1000), msedge (2000), and firefox-bin (4000)
    // belong in Applications.
    let app_pids: Vec<u32> = processes
        .iter()
        .zip(flags.iter())
        .filter_map(|(p, &is_app)| is_app.then_some(p.key.pid))
        .collect();
    assert_eq!(app_pids, vec![1000, 2000, 4000]);

    let (app_totals, bg_totals) = accumulate_group_totals(&processes, &mut cache);
    assert_eq!(app_totals.count, 3);
    assert_eq!(bg_totals.count, processes.len() - 3);
}

#[test]
fn grouped_display_rows_support_collapsing_applications_and_background_groups() {
    use super::model::{DisplayRow, ProcessGroup};
    use super::processes::build_grouped_display_rows;
    use crate::app_icons::{AppIconCache, DesktopIconIndex};
    use tm_core::{ProcessKey, ProcessSnapshot, ProcessStatus};

    let processes = vec![
        ProcessSnapshot {
            key: ProcessKey::new(100, 1),
            name: "firefox-bin".into(),
            command: "/usr/bin/firefox".into(),
            status: ProcessStatus::Running,
            cpu_percent: 5.0,
            memory_bytes: 500,
            threads: Some(4),
            ..ProcessSnapshot::default()
        },
        ProcessSnapshot {
            key: ProcessKey::new(200, 1),
            name: "systemd-journal".into(),
            command: "/usr/lib/systemd/systemd-journald".into(),
            status: ProcessStatus::Sleeping,
            cpu_percent: 0.5,
            memory_bytes: 100,
            threads: Some(1),
            ..ProcessSnapshot::default()
        },
    ];
    let visible = [0usize, 1usize];
    let mut cache = AppIconCache::new(DesktopIconIndex::default(), 64);

    let expanded = build_grouped_display_rows(&processes, &visible, &mut cache, false, false);
    assert_eq!(expanded.len(), 4);
    assert!(matches!(
        expanded[0],
        DisplayRow::GroupHeader {
            group: ProcessGroup::Applications,
            collapsed: false,
            ..
        }
    ));
    assert!(matches!(
        expanded[2],
        DisplayRow::GroupHeader {
            group: ProcessGroup::Background,
            collapsed: false,
            ..
        }
    ));

    let apps_collapsed = build_grouped_display_rows(&processes, &visible, &mut cache, true, false);
    assert_eq!(apps_collapsed.len(), 3);
    assert!(matches!(
        apps_collapsed[0],
        DisplayRow::GroupHeader {
            group: ProcessGroup::Applications,
            collapsed: true,
            ..
        }
    ));
    assert!(matches!(
        apps_collapsed[1],
        DisplayRow::GroupHeader {
            group: ProcessGroup::Background,
            collapsed: false,
            ..
        }
    ));

    let both_collapsed = build_grouped_display_rows(&processes, &visible, &mut cache, true, true);
    assert_eq!(both_collapsed.len(), 2);
}

#[test]
fn overview_renders_gpu_card_and_places_system_before_network() {
    let overview = include_str!("overview.rs");
    assert!(
        overview.contains("card(\"GPU\""),
        "GPU card must be present"
    );
    // In both bar and pie wide layouts, system_card precedes network_card.
    let wide_blocks: Vec<&str> = overview
        .split("children(vec![")
        .skip(1)
        .filter_map(|part| part.split("])").next())
        .collect();
    assert_eq!(
        wide_blocks.len(),
        2,
        "expected both bar and pie wide layouts"
    );
    for block in wide_blocks {
        let gpu_pos = block.find("gpu_card").expect("gpu_card in wide layout");
        let sys_pos = block
            .find("system_card")
            .expect("system_card in wide layout");
        let net_pos = block
            .find("network_card")
            .expect("network_card in wide layout");
        assert!(
            gpu_pos < sys_pos && sys_pos < net_pos,
            "unexpected card order: {block}"
        );
    }
}

#[test]
fn app_identity_keeps_distinct_flatpak_and_wrapped_apps_separate() {
    use crate::app_icons::app_identity;

    assert_eq!(
        app_identity("bitwarden", "flatpak run com.bitwarden.desktop"),
        "flatpak:com.bitwarden.desktop"
    );
    assert_eq!(
        app_identity(
            "firefox",
            "/usr/bin/flatpak run --branch=stable org.mozilla.firefox"
        ),
        "flatpak:org.mozilla.firefox"
    );
    assert_ne!(
        app_identity("bitwarden", "flatpak run com.bitwarden.desktop"),
        app_identity("firefox", "flatpak run org.mozilla.firefox")
    );
    assert_eq!(
        app_identity("alpha", "/usr/bin/bwrap --unshare-all alpha"),
        "alpha"
    );
    assert_eq!(app_identity("beta", "/usr/bin/env FOO=bar beta"), "beta");
}

#[test]
fn browser_aliases_pwa_app_id_and_breeze_hicolor_sizes_resolve_icons() {
    use crate::app_icons::DesktopIconIndex;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("tm-browser-icons-{unique}"));
    let apps_dir = root.join("applications");
    let icons_root = root.join("icons");
    let edge_icon_dir = icons_root.join("hicolor/128x128/apps");
    let pwa_icon_dir = icons_root.join("hicolor/48x48/apps");
    let breeze_icon_dir = icons_root.join("breeze/apps/48");

    fs::create_dir_all(&apps_dir).expect("create apps dir");
    fs::create_dir_all(&edge_icon_dir).expect("create edge icon dir");
    fs::create_dir_all(&pwa_icon_dir).expect("create pwa icon dir");
    fs::create_dir_all(&breeze_icon_dir).expect("create breeze icon dir");

    let edge_icon = edge_icon_dir.join("microsoft-edge.png");
    let pwa_icon = pwa_icon_dir.join("msedge-mgogaopoheelhpieendjcacdcaghbbpn-Default.png");
    let chromium_icon = breeze_icon_dir.join("chromium.svg");
    fs::write(&edge_icon, b"png").expect("write edge icon");
    fs::write(&pwa_icon, b"png").expect("write pwa icon");
    fs::write(&chromium_icon, b"<svg/>").expect("write chromium icon");

    fs::write(
        apps_dir.join("microsoft-edge.desktop"),
        "[Desktop Entry]\nName=Microsoft Edge\nExec=/usr/bin/microsoft-edge-stable %U\nIcon=microsoft-edge\nCategories=Network;WebBrowser;\n",
    )
    .expect("write edge desktop");
    fs::write(
        apps_dir.join("msedge-mgogaopoheelhpieendjcacdcaghbbpn-Default.desktop"),
        "[Desktop Entry]\nName=Manga PWA\nExec=/opt/microsoft/msedge/msedge --app-id=mgogaopoheelhpieendjcacdcaghbbpn\nStartupWMClass=msedge-mgogaopoheelhpieendjcacdcaghbbpn-Default\nIcon=msedge-mgogaopoheelhpieendjcacdcaghbbpn-Default\n",
    )
    .expect("write pwa desktop");

    let index = DesktopIconIndex::from_dirs(&[apps_dir], vec![icons_root]);

    // 1. msedge resolves via microsoft-edge-stable alias + 128x128/apps
    let edge = index.resolve("msedge", "/opt/microsoft/msedge/msedge");
    assert_eq!(edge.icon_name.as_deref(), Some("microsoft-edge"));
    assert_eq!(edge.icon_path.as_deref(), Some(edge_icon.as_path()));
    assert!(edge.is_app);

    // 2. Edge PWA with matching --app-id resolves its dedicated PWA icon first
    let edge_pwa = index.resolve(
        "msedge",
        "/opt/microsoft/msedge/msedge --renderer-process-limit=10 --app-id=mgogaopoheelhpieendjcacdcaghbbpn --app-url=https://example.com",
    );
    assert_eq!(
        edge_pwa.icon_name.as_deref(),
        Some("msedge-mgogaopoheelhpieendjcacdcaghbbpn-Default")
    );
    assert_eq!(edge_pwa.icon_path.as_deref(), Some(pwa_icon.as_path()));
    assert!(edge_pwa.is_app);

    // 3. Edge PWA without a local .desktop falls back to the Edge browser icon
    let unknown_pwa = index.resolve(
        "msedge",
        "/opt/microsoft/msedge/msedge --app-id=unknownpwaid12345 --app-url=https://example.org",
    );
    assert_eq!(unknown_pwa.icon_name.as_deref(), Some("microsoft-edge"));
    assert_eq!(unknown_pwa.icon_path.as_deref(), Some(edge_icon.as_path()));
    assert!(unknown_pwa.is_app);

    // 4. Playwright chrome with no .desktop entry falls back to Breeze theme chromium.svg
    let playwright_chrome = index.resolve(
        "chrome",
        "/home/koppe/.cache/ms-playwright/chromium-1260/chrome-linux64/chrome --disable-field-trial-config",
    );
    assert_eq!(playwright_chrome.icon_name.as_deref(), Some("chromium"));
    assert_eq!(
        playwright_chrome.icon_path.as_deref(),
        Some(chromium_icon.as_path())
    );
    assert!(playwright_chrome.is_app);

    let _ = fs::remove_dir_all(&root);
}
