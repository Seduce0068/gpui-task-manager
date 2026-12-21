use super::*;

#[test]
fn composing_keys_are_left_to_the_browser_ime() {
    // While a conversion is in flight the shell must not resolve
    // Enter/Esc/arrows: the browser IME commits with Enter, cancels
    // with Esc and moves the candidate selection with the arrows.
    for key in [
        "escape",
        "enter",
        "backspace",
        "up",
        "down",
        "pageup",
        "pagedown",
        "home",
        "end",
        "a",
    ] {
        assert_eq!(
            web_key_action(key, true),
            None,
            "{key} must reach the IME while composing"
        );
    }
    // Outside a composition the same keys resolve exactly as before.
    assert_eq!(web_key_action("escape", false), Some(WebKeyAction::Escape));
    assert_eq!(web_key_action("enter", false), Some(WebKeyAction::Enter));
    assert_eq!(
        web_key_action("up", false),
        Some(WebKeyAction::SelectRelative(-1))
    );
    assert_eq!(
        web_key_action("down", false),
        Some(WebKeyAction::SelectRelative(1))
    );
    assert_eq!(
        web_key_action("pageup", false),
        Some(WebKeyAction::SelectRelative(-10))
    );
    assert_eq!(
        web_key_action("pagedown", false),
        Some(WebKeyAction::SelectRelative(10))
    );
    assert_eq!(
        web_key_action("home", false),
        Some(WebKeyAction::SelectRelative(-1_000_000))
    );
    assert_eq!(
        web_key_action("end", false),
        Some(WebKeyAction::SelectRelative(1_000_000))
    );
    assert_eq!(web_key_action("backspace", false), None);
    assert_eq!(web_key_action("a", false), None);
}

#[test]
fn only_selection_commands_scroll_the_selected_row_into_view() {
    use std::time::Duration;

    use tm_viewmodel::FilterPresetId;

    for command in [
        Command::Select(None),
        Command::SelectRelative(-1),
        Command::ApplyFilterPreset(FilterPresetId::All),
        Command::SetFilterText("firefox".to_string()),
        Command::ClearFilter,
    ] {
        assert!(
            TaskManagerApp::should_scroll_to_selected(&command),
            "{command:?} must scroll to the selection"
        );
    }
    for command in [
        Command::Tick,
        Command::SetPaused(true),
        Command::ToggleDetails,
        Command::SetInterval(Duration::from_millis(1_000)),
        Command::SetWindowVisibility(tm_core::WindowVisibility::Hidden),
    ] {
        assert!(
            !TaskManagerApp::should_scroll_to_selected(&command),
            "{command:?} must not steal the scroll position"
        );
    }
}

#[test]
fn failed_refresh_marks_the_existing_snapshot_stale() {
    assert!(stale_after_poll(true, false));
    assert!(is_stale(true, stale_after_poll(true, false)));
}

#[test]
fn successful_refresh_clears_stale() {
    assert!(!stale_after_poll(true, true));
    assert_ne!(stale_after_poll(true, true), stale_after_poll(true, false));
}

#[test]
fn first_failure_has_no_old_snapshot_to_mark_stale() {
    assert!(!stale_after_poll(false, false));
    assert!(!stale_after_poll(false, true));
}

#[test]
fn stale_marker_is_live_only() {
    assert!(!is_stale(false, true));
    assert!(!is_stale(false, false));
    assert!(is_stale(true, true));
    assert!(!is_stale(true, false));
}

#[test]
fn row_label_always_spells_out_status_and_usage_in_text() {
    let label = a11y_row_label("systemd", ProcessStatus::Zombie, 92.0, 4_096, 1, true);
    assert!(label.contains("systemd"), "{label}");
    assert!(label.contains("ゾンビ"), "{label}");
    assert!(label.contains("高"), "{label}");
    assert!(label.contains("選択中"), "{label}");
    let unselected = a11y_row_label("idle", ProcessStatus::Idle, 1.0, 0, 2, false);
    assert!(unselected.contains("アイドル"), "{unselected}");
    assert!(unselected.contains("低"), "{unselected}");
    assert!(!unselected.contains("選択中"), "{unselected}");
}

#[test]
fn live_text_marks_errors_and_staleness_without_colour() {
    let error = StatusMessage {
        text: "接続に失敗しました".to_string(),
        is_error: true,
        persistent: false,
    };
    let text = a11y_live_text(Some(&error), true);
    assert!(text.contains("エラー:"), "{text}");
    assert!(text.contains("古い"), "{text}");
    assert!(text.contains("接続に失敗しました"), "{text}");
    assert_eq!(a11y_live_text(None, false), "ステータス: 変更なし");
}

#[test]
fn usage_label_includes_threshold_word() {
    assert!(a11y_usage_label("CPU 使用率", 90.0).contains("高"));
    assert!(a11y_usage_label("CPU 使用率", 70.0).contains("中"));
    assert!(a11y_usage_label("CPU 使用率", 10.0).contains("低"));
}

#[test]
fn sort_direction_has_a_textual_name() {
    assert_eq!(a11y_sort_direction(SortDirection::Ascending), "昇順");
    assert_eq!(a11y_sort_direction(SortDirection::Descending), "降順");
}

#[test]
fn fragment_token_scrub_removes_only_the_token_parameter() {
    // The shape the agent prints: a lone `#token=`.
    assert_eq!(fragment_without_token("token=secret"), "");
    assert_eq!(
        url_without_fragment_token(
            "http://127.0.0.1:5173/?agent=http://127.0.0.1:18787#token=secret"
        ),
        "http://127.0.0.1:5173/?agent=http://127.0.0.1:18787"
    );
    // Neighbouring parameters survive in order; only `token` goes.
    assert_eq!(
        fragment_without_token("foo=1&token=secret&bar=2"),
        "foo=1&bar=2"
    );
    assert_eq!(
        url_without_fragment_token("http://127.0.0.1:5173/#token=secret&x=1"),
        "http://127.0.0.1:5173/#x=1"
    );
    // No token parameter: unchanged, including look-alike names.
    assert_eq!(fragment_without_token("tokenx=1&other"), "tokenx=1&other");
    assert_eq!(
        url_without_fragment_token("http://127.0.0.1:5173/#tokenx=1"),
        "http://127.0.0.1:5173/#tokenx=1"
    );
    assert_eq!(
        url_without_fragment_token("http://127.0.0.1:5173/?agent=a"),
        "http://127.0.0.1:5173/?agent=a"
    );
    // A bare `token` flag is scrubbed too and cannot linger as a secret.
    assert_eq!(fragment_without_token("token&x=1"), "x=1");
}

#[test]
fn sampler_wait_tracks_the_applied_interval_and_clamps() {
    // UI / 復元後の interval_ms がサンプラーへそのまま渡ること。
    assert_eq!(
        sampler_wait(Duration::from_millis(2_000)),
        Duration::from_millis(2_000)
    );
    assert_eq!(sampler_wait(Duration::from_millis(1)), MIN_REFRESH_INTERVAL);
    assert_eq!(
        sampler_wait(Duration::from_secs(3_600)),
        MAX_REFRESH_INTERVAL
    );
}

#[test]
fn sampler_poll_wait_backs_off_exponentially_and_caps() {
    let base = Duration::from_secs(1);
    // Healthy cadence and the first failure keep the configured interval.
    assert_eq!(sampler_poll_wait(base, 0), base);
    assert_eq!(sampler_poll_wait(base, 1), base);
    // Each further consecutive failure doubles the wait.
    assert_eq!(sampler_poll_wait(base, 2), Duration::from_secs(2));
    assert_eq!(sampler_poll_wait(base, 3), Duration::from_secs(4));
    assert_eq!(sampler_poll_wait(base, 4), Duration::from_secs(8));
    assert_eq!(sampler_poll_wait(base, 5), Duration::from_secs(16));
    // The cap bounds the wait even for a long outage (and huge counts
    // cannot overflow the shift or the multiplication).
    assert_eq!(sampler_poll_wait(base, 6), SAMPLER_MAX_BACKOFF);
    assert_eq!(sampler_poll_wait(base, u32::MAX), SAMPLER_MAX_BACKOFF);
    // The base itself is clamped first, at both ends of the range.
    assert_eq!(
        sampler_poll_wait(Duration::from_millis(1), 2),
        MIN_REFRESH_INTERVAL * 2
    );
    assert_eq!(
        sampler_poll_wait(Duration::from_secs(3_600), 3),
        SAMPLER_MAX_BACKOFF
    );
}

#[test]
fn interval_presets_produce_distinct_sampler_waits() {
    let waits: Vec<Duration> = INTERVAL_PRESETS_MS
        .iter()
        .map(|&millis| sampler_wait(Duration::from_millis(millis)))
        .collect();
    assert_eq!(waits.len(), INTERVAL_PRESETS_MS.len());
    assert!(waits.windows(2).all(|pair| pair[0] != pair[1]));
    for (&millis, wait) in INTERVAL_PRESETS_MS.iter().zip(waits) {
        assert_eq!(wait, Duration::from_millis(millis));
    }
}

#[test]
fn temperature_gauge_state_is_textual_and_dom_proof_stays_additive() {
    use crate::widgets::{temperature_a11y_label, temperature_value_text};

    // ゲージが色で示す「危険」は、アクセシブル名にもテキストで現れる。
    let value = temperature_value_text(Some(101.0), Some(68.0), Some(100.0));
    let label = temperature_a11y_label("CPU Packages", &value);
    assert!(label.contains("危険"), "{label}");
    assert!(label.contains("max 68°C"), "{label}");
    assert!(label.contains("crit 100°C"), "{label}");

    // ゲージを追加しても既存 DOM hook の key=value; は壊さない（末尾追加のみ）。
    let legacy = "mode=demo;tick=7;rows=3;theme=dark;";
    let proof = proof_with_interval(legacy, 2_000);
    assert!(proof.starts_with(legacy), "{proof}");
}

#[test]
fn dom_proof_interval_field_is_additive_and_token_free() {
    // 既存 DOM hook の key=value; は壊さず、末尾に interval を足すだけ。
    // エージェントのトークンは数値フィールドへ一切入らない。
    let token = "super-secret-agent-token";
    let legacy = "mode=demo;tick=7;rows=3;theme=dark;";
    let proof = proof_with_interval(legacy, 2_000);
    assert!(proof.starts_with(legacy), "{proof}");
    assert_eq!(proof, "mode=demo;tick=7;rows=3;theme=dark;interval=2000;");
    assert!(!proof.contains(token), "{proof}");
    for field in [
        "mode=demo",
        "tick=7",
        "rows=3",
        "theme=dark",
        "interval=2000",
    ] {
        assert!(
            proof.split(';').any(|part| part == field),
            "{field} missing from {proof}"
        );
    }
}

fn export_sample_snapshot() -> SystemSnapshot {
    SystemSnapshot {
        hostname: Some("host".into()),
        os_name: Some("Linux".into()),
        kernel_version: Some("6.11-generic".into()),
        processes: vec![ProcessSnapshot {
            key: tm_core::ProcessKey::new(4242, 1_700_000_000),
            name: "worker".into(),
            command: "worker --endpoint https://host.tail1234.ts.net:8443".into(),
            user: Some("user".into()),
            status: ProcessStatus::Running,
            cpu_percent: 1.5,
            memory_bytes: 1_024,
            virtual_memory_bytes: 2_048,
            threads: Some(4),
            parent_pid: None,
        }],
        ..SystemSnapshot::default()
    }
}

#[test]
fn export_document_delegates_to_pure_tm_core_exporters_without_mutation() {
    let snapshot = export_sample_snapshot();
    let before = format!("{snapshot:?}");
    let ids = export_identifiers();
    for (format, expected) in [
        (
            ExportFormat::Csv,
            tm_core::export::snapshot_to_csv(&snapshot, &ids),
        ),
        (
            ExportFormat::Json,
            tm_core::export::snapshot_to_json(&snapshot, &ids),
        ),
    ] {
        assert_eq!(export_document(&snapshot, format), expected);
    }
    assert_eq!(
        format!("{snapshot:?}"),
        before,
        "export must not mutate the dashboard snapshot"
    );
}

#[test]
fn export_output_applies_redaction_and_never_carries_the_agent_token() {
    let snapshot = export_sample_snapshot();
    let token = "super-secret-agent-token";
    for format in [ExportFormat::Csv, ExportFormat::Json] {
        let text = export_document(&snapshot, format);
        // 識別子非依存の redact がエクスポート時にも適用されること。
        for secret in ["tail1234", "ts.net"] {
            assert!(!text.contains(secret), "{format:?} leaked {secret}: {text}");
        }
        assert!(text.contains("host"), "{format:?}: {text}");
        // トークンは AgentClient に留まり、エクスポート関数へ渡さない。
        assert!(!text.contains(token), "{format:?} leaked the token");
    }
}

#[test]
fn export_filenames_are_fixed_and_status_uses_the_existing_live_contract() {
    assert_eq!(
        ExportFormat::Csv.filename(),
        "gpui-task-manager-snapshot.csv"
    );
    assert_eq!(
        ExportFormat::Json.filename(),
        "gpui-task-manager-snapshot.json"
    );
    assert!(ExportFormat::Csv.mime().starts_with("text/csv"));
    assert!(ExportFormat::Json.mime().starts_with("application/json"));

    let status = export_status_message(ExportFormat::Csv, 28, 1_234);
    assert!(status.contains("CSV"), "{status}");
    assert!(status.contains("28 件"), "{status}");
    assert!(status.contains("1234 バイト"), "{status}");
    assert!(status.contains("redact 済み"), "{status}");
    // 既存の aria-live 契約: 成功ステータスは「エラー:」を付けず読み上げる。
    let announced = a11y_live_text(
        Some(&StatusMessage {
            text: status,
            is_error: false,
            persistent: false,
        }),
        false,
    );
    assert!(announced.contains("エクスポートしました"), "{announced}");
    assert!(!announced.starts_with("エラー:"), "{announced}");
}

#[test]
fn dom_proof_export_field_is_additive_and_token_free() {
    let token = "super-secret-agent-token";
    let legacy = "mode=demo;tick=7;rows=3;theme=dark;interval=2000;";
    for (format, expected) in [
        (None, "none"),
        (Some(ExportFormat::Csv), "csv"),
        (Some(ExportFormat::Json), "json"),
    ] {
        let proof = proof_with_export(legacy, format);
        assert!(proof.starts_with(legacy), "{proof}");
        assert_eq!(proof, format!("{legacy}export={expected};"));
        assert!(!proof.contains(token), "{proof}");
    }
    for field in [
        "mode=demo",
        "tick=7",
        "rows=3",
        "theme=dark",
        "interval=2000",
    ] {
        let proof = proof_with_export(legacy, Some(ExportFormat::Csv));
        assert!(
            proof.split(';').any(|part| part == field),
            "{field} missing from {proof}"
        );
    }
}

#[test]
fn demo_mode_notice_is_fixed_actionable_and_dom_safe() {
    // URL 未指定の初回起動では、何も起きずにデモへ落ちるのではなく
    // 「どの URL を指定すれば実データになるか」を必ず通知する（R3-S05）。
    assert!(DEMO_MODE_NOTICE.contains("デモ"));
    assert!(DEMO_MODE_NOTICE.contains("?agent="));
    assert!(DEMO_MODE_NOTICE.contains("#token="));
    // 固定文言なので `;` / 改行 / トークンは入らず、DOM hook と redact
    // 契約を壊さない。
    assert!(!DEMO_MODE_NOTICE.contains(';'));
    assert!(!DEMO_MODE_NOTICE.contains('\n'));
    assert!(!DEMO_MODE_NOTICE.contains("super-secret-agent-token"));
    // 永続通知は [エラー] 付きの a11y テキストでも全文が読み上げられる。
    let announced = a11y_live_text(
        Some(&StatusMessage {
            text: format!("[エラー] {DEMO_MODE_NOTICE}"),
            is_error: true,
            persistent: true,
        }),
        false,
    );
    assert!(announced.contains("?agent="), "{announced}");
    assert!(announced.contains("#token="), "{announced}");

    assert!(!RELOAD_NOTICE.contains(';'));
    assert!(!RELOAD_NOTICE.contains('\n'));
    assert!(RELOAD_NOTICE.contains("再読込"));
}

#[test]
fn auth_failure_guidance_is_announced_and_token_free() {
    let guidance = crate::agent::RECONNECT_GUIDANCE;
    assert!(crate::agent::requires_reconnect(guidance));
    let status_text = format!("エージェントから取得できません: {guidance}");
    // ステータスバーの 160 字切り詰めでも再入力の導線が残ること。
    let displayed = truncate_label(&status_text, 160);
    assert!(displayed.contains("#token="), "{displayed}");
    assert!(displayed.contains("貼り付けて"), "{displayed}");

    let announced = a11y_live_text(
        Some(&StatusMessage {
            text: status_text,
            is_error: true,
            persistent: false,
        }),
        false,
    );
    assert!(announced.contains("エラー:"), "{announced}");
    assert!(announced.contains("#token="), "{announced}");
    assert!(
        !announced.contains("super-secret-agent-token"),
        "{announced}"
    );
}

#[test]
fn dom_proof_reconnect_field_is_additive_and_token_free() {
    let token = "super-secret-agent-token";
    let legacy = "mode=live;tick=5;rows=3;theme=dark;interval=2000;export=none;";
    for required in [false, true] {
        let proof = proof_with_reconnect(legacy, required);
        assert!(proof.starts_with(legacy), "{proof}");
        assert_eq!(proof, format!("{legacy}reconnect={};", u8::from(required)));
        assert!(!proof.contains(token), "{proof}");
        assert!(!proof.contains("エラー"), "{proof}");
        for field in ["mode=live", "tick=5", "interval=2000", "export=none"] {
            assert!(
                proof.split(';').any(|part| part == field),
                "{field} missing from {proof}"
            );
        }
    }
    // 既存フックは末尾追加だけなので不変（interval/export との連結も確認）。
    let proof = proof_with_reconnect(
        &proof_with_export(&proof_with_interval("mode=demo;tick=7;", 2_000), None),
        false,
    );
    assert_eq!(
        proof,
        "mode=demo;tick=7;interval=2000;export=none;reconnect=0;"
    );
}

#[test]
fn capability_gating_preserves_existing_dom_aria_and_cdp_constants() {
    // CDP 検証スクリプトはこれらの数値からクリック座標を再計算する。
    // 取得不可セクションを追加してもカード枠を残すので、値は不変。
    assert_eq!(HEADER_HEIGHT, 52.0);
    assert_eq!(OVERVIEW_HEIGHT, 260.0);
    assert_eq!(TOOLBAR_HEIGHT, 36.0);
    assert_eq!(STATUS_HEIGHT, 26.0);
    assert_eq!(GAP, 12.0);
    assert_eq!(ROOT_PAD, 12.0);
    assert_eq!(DETAILS_WIDTH, 320.0);

    // 既存 DOM hook の key=value; はバイト単位で不変（末尾追加のみ）。
    let proof = proof_with_export(&proof_with_interval("mode=demo;tick=7;", 2_000), None);
    assert_eq!(proof, "mode=demo;tick=7;interval=2000;export=none;");
    assert_eq!(A11Y_LIVE_DOM_ID, "tm-web-a11y-live");
    assert_eq!(READONLY_PILL_ARIA, "ブラウザ版ではプロセスを操作できません");
    assert_eq!(
        READONLY_DETAIL_TEXT,
        "ブラウザ版は読み取り専用です。プロセス操作（シグナル送信）は提供しません。"
    );
}

#[test]
fn unavailable_section_text_is_fixed_and_dom_safe() {
    for section in [Section::Network, Section::Disks, Section::ProcessControl] {
        let text = unavailable_text(section);
        assert!(!text.is_empty(), "{section:?}");
        assert!(!text.contains(';'), "{section:?}: {text}");
        assert!(!text.contains('\n'), "{section:?}: {text}");
    }
    assert!(unavailable_text(Section::Network).contains("ネットワーク"));
    assert!(unavailable_text(Section::Disks).contains("ディスク"));
    assert_eq!(
        unavailable_text(Section::ProcessControl),
        READONLY_PILL_ARIA
    );
}

#[test]
fn web_shell_sections_follow_platform_capabilities() {
    // web の実データソース（デモ / エージェント経由）は network/disks を
    // 提供し、プロセス制御だけが無効。カード枠は残し中身だけ差し替える。
    for info in [
        PlatformInfo::demo(),
        PlatformInfo::native_read_only("Linux (エージェント経由)"),
    ] {
        assert!(info.supports(Section::Network));
        assert!(info.supports(Section::Disks));
        assert!(!info.supports(Section::ProcessControl));
    }
    let capable = PlatformInfo::native("Linux");
    assert!(capable.supports(Section::Network));
    assert!(capable.supports(Section::Disks));
    assert!(capable.supports(Section::ProcessControl));
}

// --------------------------------------------------------- R1-I16 / I19

#[test]
fn proof_with_menu_keeps_legacy_hook_bytes() {
    let legacy = "mode=demo;tick=7;rows=3;theme=dark;";
    for (menu, value) in [
        (MenuProof::None, "none"),
        (MenuProof::Open, "open"),
        (MenuProof::Select, "select"),
        (MenuProof::CopyPid, "copy_pid"),
    ] {
        let proof = proof_with_menu(legacy, menu);
        assert_eq!(proof, format!("{legacy}menu={value};"));
        assert!(proof.starts_with(legacy));
        assert_eq!(proof.matches("menu=").count(), 1);
    }
}

#[test]
fn row_menu_status_is_redaction_and_dom_safe() {
    for copied in [true, false] {
        let status = row_menu_pid_status(4242, copied);
        assert!(status.contains("4242"));
        // Numeric PID only: no path, separator, token or agent-supplied text.
        assert!(!status.contains(';'));
        assert!(!status.contains('\n'));
        assert!(!status.contains('/'));
        assert!(!status.contains("token"));
    }
    // The async clipboard Promise outcome is not observable synchronously, so
    // the dispatched-write branch must stay neutral instead of claiming success.
    let dispatched = row_menu_pid_status(4242, true);
    assert!(dispatched.contains("コピーを要求しました"), "{dispatched}");
    assert!(!dispatched.contains("コピーしました"), "{dispatched}");
    assert!(row_menu_pid_status(4242, false).contains("コピーできませんでした"));
}

#[test]
fn row_menu_position_clamps_to_viewport_edges() {
    assert_eq!(
        clamp_row_menu_position(120.0, 200.0, 1280.0, 800.0),
        (120.0, 200.0)
    );
    assert_eq!(
        clamp_row_menu_position(0.0, 0.0, 1280.0, 800.0),
        (ROW_MENU_MARGIN, ROW_MENU_MARGIN)
    );
    assert_eq!(
        clamp_row_menu_position(1270.0, 790.0, 1280.0, 800.0),
        (
            1280.0 - ROW_MENU_WIDTH - ROW_MENU_MARGIN,
            800.0 - ROW_MENU_HEIGHT - ROW_MENU_MARGIN
        )
    );
}

#[test]
fn hidden_visibility_suppresses_web_notifications() {
    assert!(should_notify_for_visibility(WindowVisibility::Visible));
    assert!(!should_notify_for_visibility(WindowVisibility::Hidden));
}

#[test]
fn web_key_action_maps_left_and_right_for_tree_nodes() {
    assert_eq!(
        web_key_action("left", false),
        Some(WebKeyAction::CollapseTreeNode)
    );
    assert_eq!(
        web_key_action("right", false),
        Some(WebKeyAction::ExpandTreeNode)
    );
    assert_eq!(web_key_action("left", true), None);
    assert_eq!(web_key_action("right", true), None);
}

#[test]
fn onboarding_checklist_is_fixed_and_hook_safe() {
    let steps = onboarding_steps();
    assert_eq!(steps.len(), 4);
    for step in steps {
        assert!(!step.contains(';'), "{step}");
        assert!(!step.contains('\n'), "{step}");
        assert!(!step.contains("secret"), "{step}");
    }
}

// ------------------------------------------------- R1-I06 / R1-I08 配線

#[test]
fn filter_preset_chip_row_keeps_cdp_geometry_and_legacy_hook_bytes() {
    // プリセット行はツールバー中央の余白に追加するだけなので、CDP が
    // クリック座標を再計算する定数と検索欄の幅は一切変わらない。
    assert_eq!(TOOLBAR_HEIGHT, 36.0);
    assert_eq!(ROOT_PAD, 12.0);
    assert_eq!(OVERVIEW_HEIGHT, 260.0);
    assert_eq!(FILTER_BOX_WIDTH, 340.0);
    assert_eq!(DETAILS_WIDTH, 320.0);
    assert_eq!(FILTER_PRESETS_GROUP_ID, "filter-presets");
    assert_eq!(PROCESS_CPU_SPARKLINE_ID, "process-cpu-sparkline");
    assert_ne!(PROCESS_CPU_SPARKLINE_ID, "cpu-sparkline");

    // 既存フックの key=value; はバイト単位で不変（末尾追加のみ）。
    let legacy = "mode=demo;tick=7;rows=3;theme=dark;";
    let proof = proof_with_preset(&proof_with_menu(legacy, MenuProof::None), None);
    assert!(proof.starts_with(legacy), "{proof}");
    assert_eq!(
        proof,
        "mode=demo;tick=7;rows=3;theme=dark;menu=none;preset=none;"
    );
    assert_eq!(A11Y_LIVE_DOM_ID, "tm-web-a11y-live");
}

#[test]
fn filter_preset_wiring_covers_every_builtin_and_clears_the_text_filter() {
    use crate::widgets::{filter_preset_a11y_label, filter_preset_text};

    assert_eq!(FILTER_PRESETS.len(), 5);
    let mut ids = std::collections::HashSet::new();
    for preset in FILTER_PRESETS {
        assert!(
            ids.insert(preset.id),
            "duplicate preset id: {:?}",
            preset.id
        );
        assert_eq!(preset.label, preset.id.label());
        // 全プリセットの filter.text が空なので、チップ押下時に IME ミラーの
        // 表示テキストもクリアして不一致を作らない（apply_filter_preset）。
        assert!(preset.filter.text.is_empty(), "{:?}", preset.id);
        // active は色ではなく ✓ とアクセシブルなラベルで示す。
        let active = filter_preset_text(preset, true);
        assert!(active.contains('✓'), "{active}");
        assert!(active.contains(preset.label), "{active}");
        assert_eq!(filter_preset_text(preset, false), preset.label);
        assert!(
            filter_preset_a11y_label(preset, true).contains("適用中"),
            "{preset:?}"
        );
    }

    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    for preset in FILTER_PRESETS {
        let effects = dashboard.apply(Command::ApplyFilterPreset(preset.id));
        assert!(effects.is_empty(), "preset command must be effect-free");
        assert_eq!(dashboard.active_filter_preset(), Some(preset.id));
        assert_eq!(dashboard.filter_text(), "");
    }
    // 直接の文字入力は active 印を消す（チップの ✓ が残らない）。
    dashboard.apply(Command::SetFilterText("firefox".to_string()));
    assert_eq!(dashboard.active_filter_preset(), None);
}

#[test]
fn selected_cpu_sparkline_uses_dashboard_series_and_fixed_id() {
    use crate::widgets::process_sparkline_a11y_label;

    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    let mut probe = DemoProbe::new();
    let first = probe.sample().expect("demo snapshot");
    let key = first.processes[0].key;
    let name = first.processes[0].name.clone();
    dashboard.ingest(first);
    dashboard.apply(Command::Select(Some(key)));
    assert!(
        dashboard.selected_cpu_values().is_empty(),
        "選択変更で時系列はリセットされる"
    );
    dashboard.ingest(probe.sample().expect("demo snapshot"));
    let values = dashboard.selected_cpu_values();
    assert_eq!(values.len(), 1);
    // 詳細パネルに渡すラベルにプロセス名・最新値・サンプル数が載ること。
    let label = process_sparkline_a11y_label(&name, &values);
    assert!(label.starts_with(&name), "{label}");
    assert!(
        label.contains(&process_sparkline_value_text(&values)),
        "{label}"
    );
    assert!(label.contains("1 サンプル"), "{label}");
}

#[test]
fn dom_proof_preset_field_is_additive_and_token_free() {
    let token = "super-secret-agent-token";
    let legacy =
        "mode=live;tick=5;rows=3;theme=dark;interval=2000;export=none;reconnect=0;menu=none;";
    for (preset, value) in [
        (None, "none"),
        (Some(FilterPresetId::All), "all"),
        (Some(FilterPresetId::HighCpu), "high_cpu"),
        (Some(FilterPresetId::HighMemory), "high_memory"),
        (
            Some(FilterPresetId::LargeVirtualMemory),
            "large_virtual_memory",
        ),
        (Some(FilterPresetId::Running), "running"),
    ] {
        let proof = proof_with_preset(legacy, preset);
        assert!(proof.starts_with(legacy), "{proof}");
        assert_eq!(proof, format!("{legacy}preset={value};"));
        assert!(!proof.contains(token), "{proof}");
        // 固定 ASCII 識別子のみ（日本語ラベルやユーザー入力は鏡像しない）。
        assert!(!proof.contains(' '), "{proof}");
        assert_eq!(proof.matches("preset=").count(), 1);
    }
}

// ------------------------------------------ R1-I10 / R1-I11 / R1-I12 配線

#[test]
fn dom_proof_sampling_fields_are_additive_and_token_free() {
    use tm_core::demo::demo_snapshot;

    let token = "super-secret-agent-token";
    let legacy = "mode=demo;tick=7;interval=2000;preset=none;";
    let snapshot = demo_snapshot(0);
    let proof = proof_with_sampling(legacy, Some(&snapshot), 2_500);
    assert!(proof.starts_with(legacy), "{proof}");
    assert_eq!(
        proof,
        "mode=demo;tick=7;interval=2000;preset=none;\
         power=ac;sampling=interactive;sampling_ms=2500;cgroups=2;"
    );
    assert_eq!(
        proof_with_sampling(legacy, None, 1_000),
        format!("{legacy}power=none;sampling=none;sampling_ms=1000;cgroups=0;")
    );
    assert!(!proof.contains(token), "{proof}");
    assert!(!proof.contains(' '), "{proof}");
    assert_eq!(proof.matches("power=").count(), 1);
    assert_eq!(proof.matches("sampling_ms=").count(), 1);
}

#[test]
fn legacy_wire_snapshot_without_new_fields_still_deserialises() {
    // 既存エージェントが power/sampling/cgroups を送らない場合でも、
    // serde(default) で安全に読め、サンプリングを遅くしないこと。
    let original = tm_core::demo::demo_snapshot(0);
    let mut value = serde_json::to_value(&original).expect("serialise");
    let object = value.as_object_mut().expect("snapshot object");
    for field in ["power", "sampling", "cgroups"] {
        assert!(object.remove(field).is_some(), "fixture had {field}");
    }
    let restored: SystemSnapshot = serde_json::from_value(value).expect("legacy wire");
    assert_eq!(restored.power.source.id(), "unknown");
    assert!(restored.power.batteries.is_empty());
    assert!(restored.cgroups.is_empty());
    assert_eq!(restored.sampling.profile.id(), "interactive");
    assert_eq!(restored.processes.len(), original.processes.len());
    assert_eq!(restored.hostname, original.hostname);

    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    dashboard.ingest(restored);
    assert_eq!(dashboard.effective_interval(), DEFAULT_REFRESH_INTERVAL);
}

#[test]
fn cgroup_grouping_is_displayed_from_the_dashboard_snapshot() {
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    assert!(dashboard.cgroup_groups().is_empty());
    dashboard.ingest(tm_core::demo::demo_snapshot(0));
    let groups = dashboard.cgroup_groups();
    assert_eq!(groups.len(), 2);
    for group in groups {
        let row = cgroup_group_text(&group.label, group.members.len());
        assert!(row.contains(&group.label), "{row}");
        assert!(
            row.contains(&format!("{} 件", group.members.len())),
            "{row}"
        );
        assert!(group.label.chars().all(|ch| !ch.is_control()));
    }
    assert_eq!(
        cgroup_group_text("demo.slice/system.service", 3),
        "demo.slice/system.service — 3 件"
    );
}

#[test]
fn web_visibility_observer_updates_dashboard_only() {
    // 可視性は表示状態だけを変え、effect を出さない（probe / sampler / snapshot は無変更）。
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    assert_eq!(dashboard.window_visibility(), WindowVisibility::Visible);
    for visibility in [WindowVisibility::Hidden, WindowVisibility::Visible] {
        let effects = dashboard.apply(Command::SetWindowVisibility(visibility));
        assert!(
            effects.is_empty(),
            "visibility must be effect-free: {effects:?}"
        );
        assert_eq!(dashboard.window_visibility(), visibility);
    }

    // Web に probe はないため `snapshot.sampling` 由来の実効間隔は変わらない。
    // DOM proof の加法契約（既存キーの意味・並び）も壊さない。
    let proof = proof_with_sampling("ticks=1;", Some(&tm_core::demo::demo_snapshot(0)), 2500);
    assert!(proof.starts_with("ticks=1;power="), "{proof}");
    assert!(proof.contains("sampling_ms=2500;"), "{proof}");

    let lib = include_str!("../lib.rs");
    let shell = include_str!("runtime.rs");
    // lib.rs が GPUI の初期値と observer を detach で配線すること。
    assert!(lib.contains(concat!("window.", "visibility()")));
    assert!(lib.contains(concat!(".observe_window_", "visibility(")));
    assert!(lib.contains(".detach()"));
    // gpui-pre-web が正規化済みなので web-sys 直接購読はしない。
    assert!(!lib.contains("VisibilityState"));
    assert!(!lib.contains("add_event_listener"));
    // 変換は 2 臂の明示 match（ワイルドカード禁止）。
    let helper = lib
        .split(concat!("fn window_visibility_", "for("))
        .nth(1)
        .expect("window_visibility_for must exist")
        .split("\n}\n")
        .next()
        .expect("helper slice must end");
    assert!(helper.contains(concat!("gpui::WindowVisibility::", "Visible")));
    assert!(helper.contains(concat!("gpui::WindowVisibility::", "Hidden")));
    assert!(!helper.contains("=> _"), "no wildcard conversion arm");
    // shell.rs は dashboard へ Command を適用して notify するだけ。
    assert!(shell.contains(concat!("Command::", "SetWindowVisibility(")));
    assert!(shell.contains(concat!("dashboard.", "window_visibility()")));
    assert!(shell.contains(concat!("cx.", "notify()")));
}

#[test]
fn web_responsive_layout_preserves_desktop_geometry_and_adapts_when_narrow() {
    // 1440x1000 desktop CDP viewport must keep exact legacy constants.
    let desktop = web_responsive_layout(1440.0);
    assert!(!desktop.narrow);
    assert_eq!(desktop.overview_columns, 4);
    assert_eq!(desktop.filter_box_width, FILTER_BOX_WIDTH);
    assert_eq!(desktop.details_width, DETAILS_WIDTH);

    // Zero/uninitialized viewport also keeps desktop defaults.
    let zero = web_responsive_layout(0.0);
    assert!(!zero.narrow);
    assert_eq!(zero.overview_columns, 4);

    // Narrow viewport switches overview to 2x2 and narrows filter/details.
    let narrow = web_responsive_layout(800.0);
    assert!(narrow.narrow);
    assert_eq!(narrow.overview_columns, 2);
    assert_eq!(narrow.filter_box_width, NARROW_FILTER_BOX_WIDTH);
    assert!(narrow.details_width >= MIN_DETAILS_WIDTH);
    assert!(narrow.details_width < DETAILS_WIDTH);
}

#[test]
fn web_responsive_layout_boundary_at_960px() {
    assert_eq!(NARROW_VIEWPORT_WIDTH, 960.0);

    let just_below = web_responsive_layout(959.0);
    assert!(just_below.narrow);
    assert_eq!(just_below.overview_columns, 2);
    assert_eq!(just_below.filter_box_width, NARROW_FILTER_BOX_WIDTH);
    assert_eq!(
        just_below.details_width,
        (959.0_f32 * 0.34).clamp(MIN_DETAILS_WIDTH, DETAILS_WIDTH)
    );

    let at_boundary = web_responsive_layout(960.0);
    assert!(!at_boundary.narrow);
    assert_eq!(at_boundary.overview_columns, 4);
    assert_eq!(at_boundary.filter_box_width, FILTER_BOX_WIDTH);
    assert_eq!(at_boundary.details_width, DETAILS_WIDTH);

    let negative = web_responsive_layout(-1.0);
    assert!(!negative.narrow);
    assert_eq!(negative.overview_columns, 4);
    assert_eq!(negative.filter_box_width, FILTER_BOX_WIDTH);
    assert_eq!(negative.details_width, DETAILS_WIDTH);

    let very_narrow = web_responsive_layout(400.0);
    assert!(very_narrow.narrow);
    assert_eq!(very_narrow.overview_columns, 2);
    assert_eq!(very_narrow.details_width, MIN_DETAILS_WIDTH);
}

#[test]
fn web_header_is_responsive_and_menu_item_restores_focus() {
    let overview = include_str!("overview.rs");
    let header_fn = overview
        .split("fn header(&self, layout: WebResponsiveLayout, cx: &mut Context<Self>) -> Div {")
        .nth(1)
        .expect("responsive header must exist")
        .split("fn overview(&self, layout: WebResponsiveLayout) -> Div {")
        .next()
        .expect("header slice must end");
    assert!(
        header_fn.contains("if layout.narrow"),
        "header must adapt for narrow viewports"
    );
    assert!(
        header_fn.contains(".flex_wrap()"),
        "narrow header must wrap to avoid horizontal clipping"
    );

    let input = include_str!("input.rs");
    let menu_fn = input
        .split("fn menu_item(")
        .nth(1)
        .expect("menu_item must exist")
        .split("fn apply_input_outcome(")
        .next()
        .expect("menu_item slice must end");
    assert!(
        menu_fn.contains("this.focus_handle.focus(window, cx);"),
        "row context menu actions must restore keyboard focus"
    );
}

#[test]
fn persist_settings_preserves_loaded_display_options_when_saving_other_fields() {
    let stored = r#"{"version":2,"interval_ms":1000,"theme":"Dark","show_app_icons":false,"group_by_type":false,"chart_style":"Pie"}"#;
    let loaded = crate::settings::test_parse_document(stored).expect("parse stored settings");
    assert!(!loaded.settings.show_app_icons);
    assert!(!loaded.settings.group_by_type);
    assert_eq!(loaded.settings.chart_style, tm_viewmodel::ChartStyle::Pie);

    let mut dashboard = Dashboard::new(
        PlatformInfo::native_read_only("Linux"),
        DEFAULT_REFRESH_INTERVAL,
    );
    for command in [
        Command::SetInterval(Duration::from_millis(loaded.settings.interval_ms)),
        Command::SetSortSpec(loaded.settings.sort),
        Command::SetDetailsVisible(loaded.settings.details_visible),
        Command::SetTreeView(loaded.settings.tree_view),
    ] {
        let _ = dashboard.apply(command);
    }

    // 1. User changes theme in the Web shell without touching native-only display options.
    let to_save_first =
        build_persisted_settings(&dashboard, tm_viewmodel::Theme::Light, &loaded.settings);
    let merged =
        crate::settings::test_merged_for_save(&to_save_first, Some(stored), Some(&loaded.raw));

    assert_eq!(merged.get("theme"), Some(&serde_json::json!("Light")));
    assert_eq!(
        merged.get("show_app_icons"),
        Some(&serde_json::json!(false))
    );
    assert_eq!(merged.get("group_by_type"), Some(&serde_json::json!(false)));
    assert_eq!(merged.get("chart_style"), Some(&serde_json::json!("Pie")));

    // 2. Another tab changes chart_style to Bar after this tab loaded. First save keeps Bar
    // because ours == baseline, and LAST_LOADED advances to merged_first.
    let updated_on_storage = r#"{"version":2,"interval_ms":1000,"theme":"Dark","show_app_icons":false,"group_by_type":false,"chart_style":"Bar"}"#;
    let merged_first = crate::settings::test_merged_for_save(
        &to_save_first,
        Some(updated_on_storage),
        Some(&loaded.raw),
    );
    assert_eq!(
        merged_first.get("chart_style"),
        Some(&serde_json::json!("Bar"))
    );

    // 3. Second save (changing interval) derives preserved display options from the updated
    // LAST_LOADED baseline, so it must NOT roll chart_style back to the stale startup Pie.
    let stored_after_first = serde_json::to_string(&merged_first).expect("serialize first save");
    let preserved_after_first =
        crate::settings::settings_from_baseline(&merged_first).expect("parse updated baseline");
    assert_eq!(
        preserved_after_first.chart_style,
        tm_viewmodel::ChartStyle::Bar
    );

    let _ = dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
    let to_save_second = build_persisted_settings(
        &dashboard,
        tm_viewmodel::Theme::Light,
        &preserved_after_first,
    );
    let merged_second = crate::settings::test_merged_for_save(
        &to_save_second,
        Some(&stored_after_first),
        Some(&merged_first),
    );
    assert_eq!(
        merged_second.get("interval_ms"),
        Some(&serde_json::json!(2_000))
    );
    assert_eq!(
        merged_second.get("theme"),
        Some(&serde_json::json!("Light"))
    );
    assert_eq!(
        merged_second.get("chart_style"),
        Some(&serde_json::json!("Bar"))
    );
    assert_eq!(
        merged_second.get("show_app_icons"),
        Some(&serde_json::json!(false))
    );
    assert_eq!(
        merged_second.get("group_by_type"),
        Some(&serde_json::json!(false))
    );
}
