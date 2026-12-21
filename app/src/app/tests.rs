// Explicit imports: the crate-root `use gpui_kit::*` re-exports a `test`
// attribute macro that would shadow the built-in `#[test]` if `super::*`
// were imported here.
use super::input::{
    accepts_filter_text_input, clamp_menu_position, dialog_command, finish_settings_commit,
    key_action, resolve_active_modal, settings_modal_action, ActiveModal, FocusRegion, KeyAction,
    SettingsModalAction,
};
use super::runtime::{build_summary, cached_summary, redact_text};
use super::{
    cached_redaction_env, cgroup_group_text, init_native_visibility, power_summary_text,
    resolve_redaction_env, responsive_layout, signal_enabled, startup_window_visibility,
    BackendInit, ChartStyle, GroupTotals, SettingsSnapshot, SummaryCache, CONTEXT_MENU_MARGIN,
    DETAILS_WIDTH, FILTER_BOX_WIDTH, MIN_DETAILS_WIDTH, NARROW_FILTER_BOX_WIDTH,
    NARROW_LAYOUT_WIDTH, OVERVIEW_CARD_HEIGHT,
};
use gpui_kit::{point, px, size, Modifiers};
use std::sync::Arc;
use std::time::Duration;
use tm_core::demo::DemoProbe;
use tm_core::{PlatformInfo, Signal, SystemProbe, WindowVisibility};
use tm_viewmodel::{Command, Dashboard, DEFAULT_REFRESH_INTERVAL};

fn plain() -> Modifiers {
    Modifiers::default()
}

fn ctrl() -> Modifiers {
    Modifiers {
        control: true,
        ..Modifiers::default()
    }
}

fn cmd() -> Modifiers {
    Modifiers {
        platform: true,
        ..Modifiers::default()
    }
}

#[test]
fn enter_cancels_the_confirmation_dialog() {
    assert_eq!(dialog_command("enter", plain()), Some(Command::CancelKill));
}

#[test]
fn ctrl_enter_confirms_the_confirmation_dialog() {
    assert_eq!(dialog_command("enter", ctrl()), Some(Command::ConfirmKill));
}

#[test]
fn cmd_enter_confirms_the_confirmation_dialog() {
    assert_eq!(dialog_command("enter", cmd()), Some(Command::ConfirmKill));
}

#[test]
fn escape_cancels_the_confirmation_dialog() {
    assert_eq!(dialog_command("escape", plain()), Some(Command::CancelKill));
}

#[test]
fn other_keys_are_ignored_while_the_dialog_is_open() {
    assert_eq!(dialog_command("down", plain()), None);
    assert_eq!(dialog_command("space", plain()), None);
    assert_eq!(dialog_command("enter", ctrl()), Some(Command::ConfirmKill));
    assert_eq!(dialog_command("enter", cmd()), Some(Command::ConfirmKill));
}

#[test]
fn left_and_right_arrows_map_to_tree_collapse_and_expand() {
    assert_eq!(
        key_action("left", plain(), false, false),
        Some(KeyAction::CollapseTreeNode)
    );
    assert_eq!(
        key_action("right", plain(), false, false),
        Some(KeyAction::ExpandTreeNode)
    );
    assert_eq!(key_action("left", plain(), true, false), None);
    assert_eq!(key_action("right", plain(), true, false), None);
    assert_eq!(key_action("left", plain(), false, true), None);
    assert_eq!(key_action("right", plain(), false, true), None);
}

#[test]
fn ctrl_and_cmd_start_filter_editing() {
    assert_eq!(
        key_action("f", ctrl(), false, false),
        Some(KeyAction::BeginFilter)
    );
    assert_eq!(
        key_action("f", cmd(), false, false),
        Some(KeyAction::BeginFilter)
    );
}

#[test]
fn ctrl_and_cmd_request_termination() {
    assert_eq!(
        key_action("k", ctrl(), false, false),
        Some(KeyAction::RequestTerminate)
    );
    assert_eq!(
        key_action("k", cmd(), false, false),
        Some(KeyAction::RequestTerminate)
    );
}

#[test]
fn plain_keys_resolve_to_navigation_and_shell_commands() {
    let expected = [
        ("up", KeyAction::SelectRelative(-1)),
        ("down", KeyAction::SelectRelative(1)),
        ("pageup", KeyAction::SelectRelative(-10)),
        ("pagedown", KeyAction::SelectRelative(10)),
        ("home", KeyAction::SelectRelative(-1_000_000)),
        ("end", KeyAction::SelectRelative(1_000_000)),
        ("space", KeyAction::TogglePaused),
        ("f2", KeyAction::ToggleDetails),
        ("f5", KeyAction::Refresh),
        ("f1", KeyAction::ShowHelp),
        ("escape", KeyAction::ClearFilter),
    ];
    for (key, action) in expected {
        assert_eq!(
            key_action(key, plain(), false, false),
            Some(action),
            "{key}"
        );
    }
}

#[test]
fn navigation_never_fires_while_filter_text_is_being_edited() {
    // R3-A02: arrows, page keys and Home/End are IME candidate / caret keys.
    for key in [
        "up", "down", "pageup", "pagedown", "home", "end", "space", "f1", "f2", "f5",
    ] {
        assert_eq!(
            key_action(key, plain(), true, false),
            None,
            "{key} must not navigate during text input"
        );
    }
}

#[test]
fn shell_shortcuts_never_fire_while_filter_text_is_being_edited() {
    for modifiers in [ctrl(), cmd()] {
        for key in ["f", "k", "up", "f2", "f5"] {
            assert_eq!(
                key_action(key, modifiers, true, false),
                None,
                "shortcut must not fire during text input: {key}"
            );
        }
    }
}

#[test]
fn editing_keys_still_work_while_filter_text_is_being_edited() {
    assert_eq!(
        key_action("escape", plain(), true, false),
        Some(KeyAction::CancelFilter)
    );
    assert_eq!(
        key_action("enter", plain(), true, false),
        Some(KeyAction::CommitFilter)
    );
    assert_eq!(
        key_action("backspace", plain(), true, false),
        Some(KeyAction::BackspaceFilter)
    );
    // Text keystrokes stay with the platform IME / browser input mirror.
    assert_eq!(key_action("a", plain(), true, false), None);
    assert_eq!(key_action("あ", plain(), true, false), None);
}

#[test]
fn modified_editing_keys_are_left_to_the_platform() {
    for modifiers in [ctrl(), cmd()] {
        assert_eq!(key_action("backspace", modifiers, true, false), None);
    }
}

#[test]
fn composing_keys_are_left_to_the_input_method() {
    // During an uncommitted conversion every editing/navigation key must
    // resolve to nothing so the platform IME receives it: Enter commits
    // the candidate, Esc cancels it, Backspace edits the marked range
    // and arrows move the candidate selection.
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
        "space",
        "f1",
        "f2",
        "f5",
        "f",
        "k",
        "a",
    ] {
        for editing in [true, false] {
            assert_eq!(
                key_action(key, plain(), editing, true),
                None,
                "{key} must reach the IME while composing (editing={editing})"
            );
        }
    }
    for modifiers in [ctrl(), cmd()] {
        for key in ["escape", "enter", "backspace", "f", "k"] {
            assert_eq!(key_action(key, modifiers, true, true), None, "{key}");
        }
    }
    // Once the composition commits, the ordinary editing keys resolve
    // again: the guard is scoped to the marked range, not to edit mode.
    assert_eq!(
        key_action("enter", plain(), true, false),
        Some(KeyAction::CommitFilter)
    );
    assert_eq!(
        key_action("escape", plain(), true, false),
        Some(KeyAction::CancelFilter)
    );
    assert_eq!(
        key_action("backspace", plain(), true, false),
        Some(KeyAction::BackspaceFilter)
    );
}

#[test]
fn only_selection_commands_scroll_the_selected_row_into_view() {
    use tm_viewmodel::FilterPresetId;

    for command in [
        Command::Select(None),
        Command::SelectRelative(-1),
        Command::SelectRelative(1),
        Command::ApplyFilterPreset(FilterPresetId::All),
        Command::SetFilterText("firefox".to_string()),
        Command::ClearFilter,
    ] {
        assert!(
            super::TaskManagerApp::should_scroll_to_selected(&command),
            "{command:?} must scroll to the selection"
        );
    }
    // The sampling tick (and every presentation-only command) must never
    // steal the scroll position from a user who scrolled away to read.
    for command in [
        Command::Tick,
        Command::SetPaused(true),
        Command::ToggleDetails,
        Command::SetDetailsVisible(false),
        Command::ToggleTreeView,
        Command::SetTreeView(true),
        Command::SetInterval(Duration::from_millis(1_000)),
        Command::SetWindowVisibility(WindowVisibility::Hidden),
        Command::CancelKill,
    ] {
        assert!(
            !super::TaskManagerApp::should_scroll_to_selected(&command),
            "{command:?} must not steal the scroll position"
        );
    }
}

#[test]
fn shift_alt_and_function_keys_are_not_shortcuts() {
    for modifiers in [
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
        Modifiers {
            alt: true,
            ..Modifiers::default()
        },
        Modifiers {
            function: true,
            ..Modifiers::default()
        },
    ] {
        for key in ["f", "k", "up", "f2"] {
            assert_eq!(key_action(key, modifiers, false, false), None, "{key}");
        }
    }
}

#[test]
fn windows_signal_buttons_disable_only_stop_and_continue() {
    // R2X-P2: the gate is per signal, not per section. Terminate/Kill keep
    // working on Windows while SIGSTOP/SIGCONT are disabled.
    let platform = PlatformInfo::native("Windows 11 Pro");
    assert!(signal_enabled(&platform, false, Signal::Terminate));
    assert!(signal_enabled(&platform, false, Signal::Kill));
    assert!(!signal_enabled(&platform, false, Signal::Stop));
    assert!(!signal_enabled(&platform, false, Signal::Continue));
}

#[test]
fn linux_signal_buttons_all_enabled_when_unprotected() {
    let platform = PlatformInfo::native("Linux");
    for signal in [
        Signal::Terminate,
        Signal::Kill,
        Signal::Stop,
        Signal::Continue,
    ] {
        assert!(signal_enabled(&platform, false, signal), "{signal:?}");
    }
}

#[test]
fn protected_process_disables_every_signal() {
    let platform = PlatformInfo::native("Linux");
    for signal in [
        Signal::Terminate,
        Signal::Kill,
        Signal::Stop,
        Signal::Continue,
    ] {
        assert!(!signal_enabled(&platform, true, signal), "{signal:?}");
    }
}

#[test]
fn read_only_backend_disables_every_signal() {
    for platform in [
        PlatformInfo::native_read_only("Linux (エージェント経由)"),
        PlatformInfo::demo(),
    ] {
        for signal in [
            Signal::Terminate,
            Signal::Kill,
            Signal::Stop,
            Signal::Continue,
        ] {
            assert!(!signal_enabled(&platform, false, signal), "{signal:?}");
        }
    }
}

#[test]
fn explicit_demo_stays_demo_without_creating_a_native_probe() {
    // R3-S02B: `--demo` remains the explicit opt-in and must not depend on
    // native probe availability, matching the `main.rs` preflight.
    let called = std::cell::Cell::new(false);
    let init = BackendInit::resolve(true, || {
        called.set(true);
        Ok::<_, tm_core::ProbeError>(())
    });
    assert_eq!(init, BackendInit::Demo);
    assert!(init.is_demo());
    assert_eq!(init.startup_status(), None);
    assert!(!called.get(), "demo mode must not create a native probe");
}

#[test]
fn native_probe_success_starts_live_without_error_status() {
    let init = BackendInit::resolve(false, || Ok::<_, tm_core::ProbeError>(()));
    assert_eq!(init, BackendInit::Native(()));
    assert!(!init.is_demo());
    assert_eq!(init.startup_status(), None);
}

#[test]
fn probe_failure_is_an_explicit_error_not_an_implicit_demo() {
    // R3-S02B: app::new() must not substitute demo data when the native
    // probe fails. The failure becomes a persistent status using the same
    // shared message as the GUI preflight and `--export`.
    let error = tm_core::ProbeError::Io("初期化失敗".to_string());
    let expected = tm_core::demo::probe_failure_message(&error);
    let init = BackendInit::resolve(false, || Err::<(), _>(error));
    assert_eq!(init, BackendInit::Failed(expected.clone()));
    assert!(
        !init.is_demo(),
        "a failed probe must show neither demo data nor a DEMO badge"
    );
    assert_eq!(init.startup_status(), Some(expected.as_str()));
    assert!(expected.contains("初期化失敗"), "{expected}");
}

#[test]
fn probe_failure_status_uses_the_shared_preflight_wording() {
    // The status text must be byte-for-byte the message `main.rs` prints
    // on the preflight path, for every classified probe error.
    for error in [
        tm_core::ProbeError::Io("I/O 失敗".to_string()),
        tm_core::ProbeError::Permission("権限不足".to_string()),
        tm_core::ProbeError::Unsupported("未対応".to_string()),
    ] {
        let expected = tm_core::demo::probe_failure_message(&error);
        let init = BackendInit::resolve(false, || Err::<(), _>(error));
        assert_eq!(init.startup_status(), Some(expected.as_str()));
        assert!(!init.is_demo());
    }
}

#[test]
fn power_and_cgroup_display_text_is_read_only_and_bounded() {
    assert_eq!(power_summary_text(None), "電源 —");
    let demo = tm_core::demo::demo_snapshot(0);
    let text = power_summary_text(Some(&demo));
    assert!(text.contains("AC 電源"), "{text}");
    assert!(text.contains("通常"), "{text}");
    assert!(text.contains("cgroup 2 グループ"), "{text}");
    assert!(!text.contains('\n'), "{text}");
    assert_eq!(
        cgroup_group_text("demo.slice/system.service", 3),
        "demo.slice/system.service — 3 件"
    );
}

#[test]
fn native_timer_floor_follows_the_snapshot_power_plan() {
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    // No snapshot yet: startup cadence is unchanged.
    assert_eq!(dashboard.effective_interval(), DEFAULT_REFRESH_INTERVAL);
    dashboard.ingest(tm_core::demo::demo_snapshot(0));
    assert_eq!(dashboard.effective_interval(), DEFAULT_REFRESH_INTERVAL);

    let mut battery = tm_core::demo::demo_snapshot(1);
    battery.power = tm_core::PowerSnapshot {
        source: tm_core::PowerSource::Battery,
        batteries: vec![tm_core::BatterySnapshot {
            name: "BAT0".into(),
            capacity_percent: Some(80),
            state: tm_core::BatteryState::Discharging,
        }],
    };
    battery.sampling =
        tm_core::recommended_sampling_plan(&battery.power, tm_core::WindowVisibility::Visible);
    dashboard.ingest(battery);
    assert_eq!(
        dashboard.effective_interval(),
        Duration::from_millis(tm_core::BATTERY_INTERVAL_MS)
    );
}

#[test]
fn startup_visibility_default_is_applied_to_the_concrete_probe() {
    let mut probe = tm_platform::NativeProbe::new().expect("native probe");
    // Start from the opposite value so the assertion proves the setter is
    // called rather than merely observing the constructor's default.
    probe.set_window_visibility(WindowVisibility::Hidden);
    init_native_visibility(&mut probe);
    assert_eq!(startup_window_visibility(), WindowVisibility::Visible);
    assert_eq!(probe.window_visibility(), startup_window_visibility());
}

#[test]
fn startup_visibility_command_is_effect_free_and_aligns_the_dashboard() {
    let command = Command::SetWindowVisibility(startup_window_visibility());
    assert!(command.is_effect_free());
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    dashboard.set_window_visibility(WindowVisibility::Hidden);
    assert!(dashboard.apply(command).is_empty());
    assert_eq!(dashboard.window_visibility(), WindowVisibility::Visible);
}

/// Guards the original defect: the new APIs existed but the shell never
/// called them. Defining the helpers is not enough; `new` must use them.
#[test]
fn startup_wiring_reaches_the_new_viewmodel_and_probe_apis() {
    let source = include_str!("runtime.rs");
    let new_fn = source
        .split("pub fn new(cx: &mut Context<Self>, demo: bool, redact: bool) -> Self {")
        .nth(1)
        .expect("TaskManagerApp::new must exist")
        .split("pub fn focus_handle(&self) -> &FocusHandle {")
        .next()
        .expect("new() slice must end");
    assert!(new_fn.contains("init_native_visibility(&mut probe);"));
    assert!(
        new_fn.contains("probe.window_visibility_handle()"),
        "new() must capture the lock-free visibility handle before boxing"
    );
    assert!(new_fn.contains("Command::SetWindowVisibility(startup_window_visibility())"));
}

/// I4-R3B: startup wiring is covered by
/// `startup_wiring_reaches_the_new_viewmodel_and_probe_apis`; this test
/// covers the runtime helper invoked by the GPUI visibility observer.
#[test]
fn visibility_change_updates_probe_then_dashboard() {
    let source = include_str!("runtime.rs");
    let helper = source
        .split("pub fn apply_window_visibility(")
        .nth(1)
        .expect("apply_window_visibility must exist")
        .split("fn debug_save_settings_once")
        .next()
        .expect("helper slice must end");
    let probe_needle = concat!("handle.", "set_window_visibility(visibility)");
    let command_needle = concat!("Command::Set", "WindowVisibility(visibility)");
    let probe = helper.find(probe_needle).expect("probe setter");
    let command = helper.find(command_needle).expect("dashboard command");
    let notify = helper.find("cx.notify()").expect("repaint");
    assert!(
        probe < command && command < notify,
        "probe -> dashboard -> notify: {helper}"
    );
    // The UI thread must never take the probe mutex for a visibility
    // change: the update is a single atomic store through the handle.
    assert!(
        !helper.contains(".lock()"),
        "apply_window_visibility must stay lock-free: {helper}"
    );

    // The command is effect-free, so the same value reaches the dashboard
    // with no sampling side effect.
    let command = Command::SetWindowVisibility(WindowVisibility::Hidden);
    assert!(command.is_effect_free());
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    dashboard.set_window_visibility(WindowVisibility::Visible);
    assert!(dashboard.apply(command).is_empty());
    assert_eq!(dashboard.window_visibility(), WindowVisibility::Hidden);
}

#[test]
fn summary_cache_reuses_arc_until_generation_advances() {
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    let mut probe = DemoProbe::new();
    dashboard.ingest(probe.sample().expect("demo snapshot 1"));

    let mut cache: Option<SummaryCache> = None;
    let first = cached_summary(&mut cache, &dashboard, false);
    let second = cached_summary(&mut cache, &dashboard, false);
    assert!(
        Arc::ptr_eq(&first, &second),
        "unchanged generation must reuse the cached Summary allocation"
    );

    // Selection and details toggles must not invalidate the Summary cache.
    dashboard.apply(Command::SelectRelative(1));
    dashboard.apply(Command::ToggleDetails);
    let third = cached_summary(&mut cache, &dashboard, false);
    assert!(Arc::ptr_eq(&first, &third));

    // Changing interval invalidates the cache and reflects the new interval.
    dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
    let fourth = cached_summary(&mut cache, &dashboard, false);
    assert!(!Arc::ptr_eq(&first, &fourth));
    assert_eq!(fourth.interval_ms, 2_000);

    // A new snapshot invalidates the cache again.
    dashboard.ingest(probe.sample().expect("demo snapshot 2"));
    let fifth = cached_summary(&mut cache, &dashboard, false);
    assert!(!Arc::ptr_eq(&fourth, &fifth));
}

#[test]
fn cached_redaction_env_returns_stable_reference_and_masks_hostname() {
    let first = cached_redaction_env();
    let second = cached_redaction_env();
    assert!(std::ptr::eq(first, second));
    assert_eq!(redact_text("workstation-01", "workstation-01"), "host");
}

#[test]
fn responsive_layout_uses_260px_cards_and_adapts_for_narrow_viewports() {
    assert_eq!(OVERVIEW_CARD_HEIGHT, 260.0);

    let wide = responsive_layout(1440.0);
    assert_eq!(wide.overview_columns, 4);
    assert_eq!(wide.filter_box_width, FILTER_BOX_WIDTH);
    assert_eq!(wide.details_width, DETAILS_WIDTH);

    let zero = responsive_layout(0.0);
    assert_eq!(zero.overview_columns, 4);

    let narrow = responsive_layout(800.0);
    assert_eq!(narrow.overview_columns, 2);
    assert_eq!(narrow.filter_box_width, NARROW_FILTER_BOX_WIDTH);
    assert!(narrow.details_width >= MIN_DETAILS_WIDTH);
    assert!(narrow.details_width < DETAILS_WIDTH);
}

#[test]
fn summary_cache_invalidates_when_redact_flips() {
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    let mut snapshot = DemoProbe::new().sample().expect("demo snapshot");
    snapshot.hostname = Some("workstation-01".to_string());
    dashboard.ingest(snapshot);

    let mut cache: Option<SummaryCache> = None;
    let unredacted = cached_summary(&mut cache, &dashboard, false);
    assert_eq!(unredacted.hostname, "workstation-01");

    // Flipping `redact` at the same summary_generation must miss the cache.
    let redacted = cached_summary(&mut cache, &dashboard, true);
    assert!(
        !Arc::ptr_eq(&unredacted, &redacted),
        "toggling redact must invalidate the Summary cache"
    );
    assert_eq!(redacted.hostname, "host");

    // Calling again with `redact = true` reuses the cached allocation.
    let redacted_again = cached_summary(&mut cache, &dashboard, true);
    assert!(Arc::ptr_eq(&redacted, &redacted_again));

    // Flipping back to `redact = false` invalidates again.
    let restored = cached_summary(&mut cache, &dashboard, false);
    assert!(!Arc::ptr_eq(&redacted, &restored));
    assert_eq!(restored.hostname, "workstation-01");
}

#[test]
fn redacted_summary_masks_kernel_identifier() {
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    let mut snapshot = DemoProbe::new().sample().expect("demo snapshot");
    snapshot.hostname = Some("workstation-01".to_string());
    snapshot.kernel_version = Some("6.11.0-workstation-01".to_string());
    dashboard.ingest(snapshot);

    let unredacted = build_summary(&dashboard, false);
    assert_eq!(unredacted.kernel, "6.11.0-workstation-01");
    let redacted = build_summary(&dashboard, true);
    assert_eq!(redacted.hostname, "host");
    assert_eq!(redacted.kernel, "6.11.0-host");
}

#[test]
fn redaction_env_falls_back_from_user_to_logname_and_empty() {
    let primary = resolve_redaction_env(|key| match key {
        "HOME" => Some("/home/alice".to_string()),
        "USER" => Some("alice".to_string()),
        "LOGNAME" => Some("fallback".to_string()),
        _ => None,
    });
    assert_eq!(primary, ("/home/alice".to_string(), "alice".to_string()));

    let logname_missing_user = resolve_redaction_env(|key| match key {
        "HOME" => Some("/home/bob".to_string()),
        "LOGNAME" => Some("bob".to_string()),
        _ => None,
    });
    assert_eq!(
        logname_missing_user,
        ("/home/bob".to_string(), "bob".to_string())
    );

    let logname_empty_user = resolve_redaction_env(|key| match key {
        "HOME" => Some("/home/bob".to_string()),
        "USER" => Some(String::new()),
        "LOGNAME" => Some("bob".to_string()),
        _ => None,
    });
    assert_eq!(
        logname_empty_user,
        ("/home/bob".to_string(), "bob".to_string())
    );

    let empty = resolve_redaction_env(|_| None);
    assert_eq!(empty, (String::new(), String::new()));
}

#[test]
fn responsive_layout_boundary_at_960px() {
    assert_eq!(NARROW_LAYOUT_WIDTH, 960.0);

    let just_below = responsive_layout(959.0);
    assert_eq!(just_below.overview_columns, 2);
    assert_eq!(just_below.filter_box_width, NARROW_FILTER_BOX_WIDTH);
    assert_eq!(
        just_below.details_width,
        (959.0_f32 * 0.34).clamp(MIN_DETAILS_WIDTH, DETAILS_WIDTH)
    );

    let at_boundary = responsive_layout(960.0);
    assert_eq!(at_boundary.overview_columns, 4);
    assert_eq!(at_boundary.filter_box_width, FILTER_BOX_WIDTH);
    assert_eq!(at_boundary.details_width, DETAILS_WIDTH);

    let negative = responsive_layout(-1.0);
    assert_eq!(negative.overview_columns, 4);
    assert_eq!(negative.filter_box_width, FILTER_BOX_WIDTH);
    assert_eq!(negative.details_width, DETAILS_WIDTH);

    let very_narrow = responsive_layout(400.0);
    assert_eq!(very_narrow.overview_columns, 2);
    assert_eq!(very_narrow.details_width, MIN_DETAILS_WIDTH);
}

#[test]
fn focus_region_cycles_forward_and_backward() {
    assert_eq!(FocusRegion::Filter.step(false, true), FocusRegion::Table);
    assert_eq!(FocusRegion::Table.step(false, true), FocusRegion::Details);
    assert_eq!(FocusRegion::Details.step(false, true), FocusRegion::Filter);

    assert_eq!(FocusRegion::Filter.step(true, true), FocusRegion::Details);
    assert_eq!(FocusRegion::Details.step(true, true), FocusRegion::Table);
    assert_eq!(FocusRegion::Table.step(true, true), FocusRegion::Filter);

    // Details hidden: cycle strictly between Filter and Table.
    assert_eq!(FocusRegion::Filter.step(false, false), FocusRegion::Table);
    assert_eq!(FocusRegion::Table.step(false, false), FocusRegion::Filter);
    assert_eq!(FocusRegion::Details.step(false, false), FocusRegion::Filter);
    assert_eq!(FocusRegion::Table.step(true, false), FocusRegion::Filter);
}

#[test]
fn tab_and_shift_tab_resolve_unless_composing_or_modified() {
    let plain = Modifiers::default();
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    let ctrl = Modifiers {
        control: true,
        ..Modifiers::default()
    };

    assert_eq!(
        key_action("tab", plain, false, false),
        Some(KeyAction::FocusNextRegion)
    );
    assert_eq!(
        key_action("tab", shift, false, false),
        Some(KeyAction::FocusPrevRegion)
    );
    assert_eq!(
        key_action("tab", plain, true, false),
        Some(KeyAction::FocusNextRegion)
    );
    assert_eq!(
        key_action("tab", shift, true, false),
        Some(KeyAction::FocusPrevRegion)
    );
    assert_eq!(key_action("tab", plain, true, true), None);
    assert_eq!(key_action("tab", ctrl, false, false), None);
}

#[::core::prelude::v1::test]
fn active_modal_prioritizes_confirm_kill_over_settings_and_help() {
    assert_eq!(resolve_active_modal(false, false, false), None);
    assert_eq!(
        resolve_active_modal(false, false, true),
        Some(ActiveModal::Help)
    );
    assert_eq!(
        resolve_active_modal(false, true, false),
        Some(ActiveModal::Settings)
    );
    assert_eq!(
        resolve_active_modal(false, true, true),
        Some(ActiveModal::Settings)
    );
    assert_eq!(
        resolve_active_modal(true, false, false),
        Some(ActiveModal::ConfirmKill)
    );
    // Even if multiple flags were somehow set, ConfirmKill strictly wins
    // so visual stacking and key routing never disagree.
    assert_eq!(
        resolve_active_modal(true, true, true),
        Some(ActiveModal::ConfirmKill)
    );
}

#[::core::prelude::v1::test]
fn ctrl_or_cmd_comma_opens_settings_only_outside_text_editing() {
    assert_eq!(
        key_action(",", ctrl(), false, false),
        Some(KeyAction::ShowSettings)
    );
    assert_eq!(
        key_action(",", cmd(), false, false),
        Some(KeyAction::ShowSettings)
    );
    assert_eq!(key_action(",", plain(), false, false), None);
    assert_eq!(key_action(",", ctrl(), true, false), None);
    assert_eq!(key_action(",", ctrl(), false, true), None);
}

#[::core::prelude::v1::test]
fn settings_snapshot_captures_restores_and_resets_defaults() {
    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    let _ = dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
    let _ = dashboard.apply(Command::SetDetailsVisible(false));
    let _ = dashboard.apply(Command::SetTreeView(true));

    let snapshot = SettingsSnapshot::capture(
        &dashboard,
        tm_viewmodel::Theme::Nord,
        false,
        false,
        ChartStyle::Pie,
    );
    assert_eq!(snapshot.theme, tm_viewmodel::Theme::Nord);
    assert!(!snapshot.show_app_icons);
    assert!(!snapshot.group_by_type);
    assert_eq!(snapshot.chart_style, ChartStyle::Pie);
    assert_eq!(snapshot.interval, Duration::from_millis(2_000));
    assert!(!snapshot.details_visible);
    assert!(snapshot.tree_view);

    // Preview factory defaults on the dashboard.
    let defaults = SettingsSnapshot::defaults();
    let default_theme = defaults.apply_to_dashboard(&mut dashboard);
    assert_eq!(default_theme, tm_viewmodel::Theme::Dark);
    assert_eq!(dashboard.interval(), Duration::from_millis(1_000));
    assert!(dashboard.details_visible());
    assert!(!dashboard.tree_view());
    assert!(defaults.show_app_icons);
    assert!(defaults.group_by_type);
    assert_eq!(defaults.chart_style, ChartStyle::Bar);

    let mut totals = GroupTotals::default();
    totals.add_process(12.5, 1024, Some(4));
    totals.add_process(f32::NAN, 2048, None);
    assert_eq!(totals.count, 2);
    assert!((totals.cpu_percent - 12.5).abs() < 1e-4);
    assert_eq!(totals.memory_bytes, 3072);
    assert_eq!(totals.threads, 4);

    // Cancel restores the exact pre-modal snapshot.
    let restored_theme = snapshot.apply_to_dashboard(&mut dashboard);
    assert_eq!(restored_theme, tm_viewmodel::Theme::Nord);
    assert_eq!(dashboard.interval(), Duration::from_millis(2_000));
    assert!(!dashboard.details_visible());
    assert!(dashboard.tree_view());
}

#[::core::prelude::v1::test]
fn finish_settings_commit_preserves_snapshot_on_save_error() {
    let original = SettingsSnapshot::defaults();
    let mut snapshot = Some(original);
    let mut error = None;

    // Failed save keeps modal open (snapshot intact) and sets redacted notice.
    let closed = finish_settings_commit(
        &mut snapshot,
        &mut error,
        Err(crate::settings::NOTICE_SAVE_FAILED),
    );
    assert!(!closed);
    assert_eq!(snapshot, Some(original));
    assert_eq!(error, Some(crate::settings::NOTICE_SAVE_FAILED));

    // Subsequent successful save closes modal and clears error.
    let closed = finish_settings_commit(&mut snapshot, &mut error, Ok(()));
    assert!(closed);
    assert_eq!(snapshot, None);
    assert_eq!(error, None);
}

#[::core::prelude::v1::test]
fn settings_modal_action_handles_cancel_and_commit_safely() {
    assert_eq!(
        settings_modal_action("escape", plain()),
        Some(SettingsModalAction::Cancel)
    );
    assert_eq!(
        settings_modal_action(",", ctrl()),
        Some(SettingsModalAction::Cancel)
    );
    assert_eq!(
        settings_modal_action(",", cmd()),
        Some(SettingsModalAction::Cancel)
    );
    assert_eq!(
        settings_modal_action("enter", ctrl()),
        Some(SettingsModalAction::Commit)
    );
    assert_eq!(
        settings_modal_action("enter", cmd()),
        Some(SettingsModalAction::Commit)
    );
    // Plain Enter and unrelated keys never silently commit.
    assert_eq!(settings_modal_action("enter", plain()), None);
    assert_eq!(settings_modal_action("tab", plain()), None);
}

#[::core::prelude::v1::test]
fn render_and_key_dispatch_share_single_active_modal() {
    let source = format!(
        "{}\n{}",
        include_str!("input.rs"),
        include_str!("render.rs")
    );
    let on_key_down = source
        .split("fn on_key_down(")
        .nth(1)
        .expect("on_key_down must exist")
        .split("/// Returns a display string")
        .next()
        .expect("on_key_down slice must terminate");
    assert!(
        on_key_down.contains("match self.active_modal()"),
        "on_key_down must dispatch modals through self.active_modal()"
    );
    let render = source
        .split("impl Render for TaskManagerApp {")
        .nth(1)
        .expect("Render impl must exist")
        .split("/// Whether a signal button must be interactive")
        .next()
        .expect("Render slice must terminate");
    assert!(
        render.contains("match self.active_modal()"),
        "render must select at most one modal through self.active_modal()"
    );
    assert!(
        !render.contains(".children(dialog)") && !render.contains(".children(help)"),
        "render must not stack parallel dialog and help overlays"
    );
}

#[::core::prelude::v1::test]
fn filter_text_input_is_blocked_while_any_modal_is_active() {
    assert!(!accepts_filter_text_input(false, None));
    assert!(accepts_filter_text_input(true, None));
    assert!(!accepts_filter_text_input(
        true,
        Some(ActiveModal::Settings)
    ));
    assert!(!accepts_filter_text_input(
        false,
        Some(ActiveModal::Settings)
    ));
    assert!(!accepts_filter_text_input(true, Some(ActiveModal::Help)));
    assert!(!accepts_filter_text_input(
        true,
        Some(ActiveModal::ConfirmKill)
    ));
    assert!(!accepts_filter_text_input(false, Some(ActiveModal::Help)));
    assert!(!accepts_filter_text_input(
        false,
        Some(ActiveModal::ConfirmKill)
    ));
}

#[::core::prelude::v1::test]
fn accesskit_roles_and_ime_modal_guard_are_wired() {
    let app_prod = [
        include_str!("../app.rs"),
        include_str!("runtime.rs"),
        include_str!("actions.rs"),
        include_str!("input.rs"),
        include_str!("overview.rs"),
        include_str!("processes.rs"),
        include_str!("render.rs"),
        include_str!("overlays.rs"),
        include_str!("views.rs"),
    ]
    .concat();
    let ui_prod = include_str!("../ui.rs")
        .split("#[cfg(test)]")
        .next()
        .expect("ui.rs must have production code");

    for role in [
        "Role::Main",
        "Role::Banner",
        "Role::Toolbar",
        "Role::SearchInput",
        "Role::Region",
        "Role::Status",
        "Role::AlertDialog",
        "Role::Dialog",
    ] {
        assert!(
            app_prod.contains(role),
            "app.rs production code must wire AccessKit {role}"
        );
    }
    assert!(
        ui_prod.contains("Role::Button"),
        "ui.rs action_button must wire AccessKit Role::Button"
    );

    let on_key_down = app_prod
        .split("fn on_key_down(")
        .nth(1)
        .expect("on_key_down must exist")
        .split("let Some(action) = key_action(")
        .next()
        .expect("modal dispatch slice must precede key_action");
    assert!(
        on_key_down.matches("cx.stop_propagation()").count() >= 2,
        "both modal branches in on_key_down must call cx.stop_propagation() to block platform key_char leak"
    );

    let toolbar = app_prod
        .split("fn toolbar(")
        .nth(1)
        .expect("toolbar must exist")
        .split("fn main_area(")
        .next()
        .expect("toolbar slice must terminate");
    assert!(
        toolbar.contains("accepts_filter_text_input(") && toolbar.contains("window.handle_input("),
        "toolbar must gate window.handle_input registration on accepts_filter_text_input"
    );

    let input_handler = app_prod
        .split("impl EntityInputHandler for TaskManagerApp {")
        .nth(1)
        .expect("EntityInputHandler impl must exist")
        .split("impl Render for TaskManagerApp {")
        .next()
        .expect("EntityInputHandler slice must terminate");
    assert!(
        input_handler
            .matches("accepts_filter_text_input(self.filter_editing, self.active_modal())")
            .count()
            >= 3,
        "EntityInputHandler must guard accepts_text_input, replace_text_in_range, and replace_and_mark_text_in_range"
    );
}

#[test]
fn review_hardening_wiring_covers_redaction_pause_and_a11y_paths() {
    let runtime = include_str!("runtime.rs");
    let sampled = runtime
        .split("this.sampling_in_flight = false;")
        .nth(1)
        .expect("sample completion callback")
        .split("let before = this.dashboard.selected_key();")
        .next()
        .expect("disk history block");
    let guard = sampled
        .find("if !this.dashboard.paused()")
        .expect("disk history pause guard");
    let read = sampled.find("disk_read_history").expect("read history");
    let write = sampled.find("disk_write_history").expect("write history");
    assert!(
        guard < read && guard < write,
        "disk I/O history must be guarded by !paused: {sampled}"
    );
    assert!(runtime.contains(".and_then(|s| s.kernel_version.as_deref())"));

    let details = include_str!("details.rs");
    assert!(details.contains("self.display(&group.label)"));
    assert!(details.contains("self.display(&component.label)"));
    assert!(details.contains("PID 0・PID 1 と自分自身は保護されています"));

    assert!(include_str!("overview.rs").contains("self.display(&component.label)"));
    assert!(include_str!("views.rs").contains("self.display(&name)"));

    let overlays = include_str!("overlays.rs");
    assert!(overlays.contains("self.display(&format!(\"エラー: {err}\"))"));
    assert!(overlays.contains("Ctrl+T / Cmd+T"));
    assert!(overlays.contains("Ctrl+W / Cmd+W"));

    let processes = include_str!("processes.rs");
    assert!(processes.contains("self.app_icon_cache.lookup(&name, &command)"));
    let tree_toggle = processes
        .split(".id((\"tree-toggle\", index))")
        .nth(1)
        .expect("tree toggle")
        .split(".child(if collapsed")
        .next()
        .expect("tree toggle block");
    for attribute in [
        ".role(Role::Button)",
        ".aria_label(",
        ".aria_expanded(!collapsed)",
    ] {
        assert!(
            tree_toggle.contains(attribute),
            "tree-toggle must carry {attribute}: {tree_toggle}"
        );
    }

    let render = include_str!("render.rs");
    assert!(render.contains("tab.filter_active"));
    assert!(!render.contains("!tab.filter.is_empty()"));

    let input = include_str!("input.rs");
    let doc = input
        .find("Maps a key press while the confirmation dialog is open")
        .expect("dialog doc comment");
    let dialog_fn = input
        .find("pub(super) fn dialog_command")
        .expect("dialog_command");
    assert!(
        doc < dialog_fn && !input[doc..dialog_fn].contains("enum SettingsModalAction"),
        "the dialog doc comment must sit directly above dialog_command"
    );
}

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
fn status_uses_pill_only_for_active_or_abnormal_states() {
    use crate::app::status_uses_pill;
    use tm_core::ProcessStatus;

    assert!(status_uses_pill(ProcessStatus::Running));
    assert!(status_uses_pill(ProcessStatus::Stopped));
    assert!(status_uses_pill(ProcessStatus::Zombie));
    assert!(status_uses_pill(ProcessStatus::Tracing));
    assert!(!status_uses_pill(ProcessStatus::Sleeping));
    assert!(!status_uses_pill(ProcessStatus::Idle));
    assert!(!status_uses_pill(ProcessStatus::Unknown));
}

#[test]
fn clamp_menu_position_keeps_menu_inside_viewport() {
    let viewport = size(px(800.0), px(600.0));
    let clamped = clamp_menu_position(point(px(760.0), px(580.0)), viewport, 216.0, 180.0);
    assert_eq!(f32::from(clamped.x), 800.0 - 216.0 - CONTEXT_MENU_MARGIN);
    assert_eq!(f32::from(clamped.y), 600.0 - 180.0 - CONTEXT_MENU_MARGIN);

    let top_left = clamp_menu_position(point(px(-20.0), px(0.0)), viewport, 216.0, 180.0);
    assert_eq!(f32::from(top_left.x), CONTEXT_MENU_MARGIN);
    assert_eq!(f32::from(top_left.y), CONTEXT_MENU_MARGIN);
}

#[test]
fn ctrl_and_cmd_t_and_w_map_to_tab_actions() {
    assert_eq!(
        key_action("t", ctrl(), false, false),
        Some(KeyAction::NewTab)
    );
    assert_eq!(
        key_action("t", cmd(), false, false),
        Some(KeyAction::NewTab)
    );
    assert_eq!(
        key_action("w", ctrl(), false, false),
        Some(KeyAction::CloseTab)
    );
    assert_eq!(
        key_action("w", cmd(), false, false),
        Some(KeyAction::CloseTab)
    );
    assert_eq!(key_action("t", ctrl(), true, false), None);
    assert_eq!(key_action("w", ctrl(), true, false), None);
}

#[test]
fn numeric_columns_are_right_aligned() {
    use crate::app::is_numeric_column;
    use tm_core::SortKey;

    assert!(is_numeric_column(SortKey::Cpu));
    assert!(is_numeric_column(SortKey::Memory));
    assert!(is_numeric_column(SortKey::Pid));
    assert!(is_numeric_column(SortKey::Threads));
    assert!(!is_numeric_column(SortKey::Name));
    assert!(!is_numeric_column(SortKey::User));
    assert!(!is_numeric_column(SortKey::Status));
    assert!(!is_numeric_column(SortKey::VirtualMemory));
}

#[test]
fn total_disk_io_rates_deduplicates_shared_block_devices() {
    use super::runtime::total_disk_io_rates;
    use tm_core::DiskUsageSnapshot;

    let mk = |mount: &str, r: u64, w: u64, dev: Option<&str>| DiskUsageSnapshot {
        mount_point: mount.to_string(),
        total_bytes: 1_000,
        available_bytes: 500,
        used_bytes: 500,
        read_bytes_per_sec: r,
        written_bytes_per_sec: w,
        device_name: dev.map(ToOwned::to_owned),
    };

    let disks = vec![
        mk("/", 100, 20, Some("nvme0n1p2")),
        mk("/home", 100, 20, Some("nvme0n1p2")),
        mk("/data", 40, 10, Some("nvme0n1p3")),
        mk("/tmp", 5, 1, None),
        mk("/var/tmp", 3, 2, None),
    ];
    assert_eq!(total_disk_io_rates(&disks), (148, 33));
}

#[::core::prelude::v1::test]
fn table_totals_label_distinguishes_filtered_and_full_totals() {
    assert_eq!(
        super::processes::format_table_totals_label(false, 844, 844),
        "全プロセス合計 (844)"
    );
    assert_eq!(
        super::processes::format_table_totals_label(true, 12, 844),
        "絞り込み合計 (12/844)"
    );
    assert_eq!(
        super::processes::format_table_totals_breakdown(19.0, 45.0),
        "アプリ 19.0% / バック 45.0%"
    );
    assert_eq!(
        super::processes::format_table_totals_breakdown(19.0, 0.0),
        "アプリ 19.0% / バック 0.0%"
    );
}

#[::core::prelude::v1::test]
fn collect_table_totals_respects_visibility_and_filter_state() {
    use tm_core::{PlatformInfo, ProcessKey, ProcessSnapshot, ProcessStatus, SystemSnapshot};

    let parent_key = ProcessKey::new(100, 1);
    let child_key = ProcessKey::new(200, 2);
    let snap = SystemSnapshot {
        processes: vec![
            ProcessSnapshot {
                key: parent_key,
                name: "parent-proc".into(),
                command: "/usr/bin/parent-proc".into(),
                status: ProcessStatus::Running,
                cpu_percent: 10.0,
                memory_bytes: 1_000,
                threads: Some(2),
                ..ProcessSnapshot::default()
            },
            ProcessSnapshot {
                key: child_key,
                name: "child-proc".into(),
                command: "/usr/bin/child-proc".into(),
                status: ProcessStatus::Sleeping,
                cpu_percent: 25.0,
                memory_bytes: 4_000,
                threads: Some(3),
                parent_pid: Some(100),
                ..ProcessSnapshot::default()
            },
        ],
        ..SystemSnapshot::default()
    };

    let mut dashboard = Dashboard::new(PlatformInfo::demo(), DEFAULT_REFRESH_INTERVAL);
    dashboard.ingest(snap);
    let mut icon_cache = crate::app_icons::AppIconCache::new(
        crate::app_icons::DesktopIconIndex::default(),
        crate::app_icons::MAX_ICON_CACHE_ENTRIES,
    );

    // Tree view collapsed without filter: visible_count < total, yet must stay unfiltered
    // and sum ALL snapshot processes.
    dashboard.apply(Command::SetTreeView(true));
    dashboard.apply(Command::ToggleTreeNode(parent_key));
    assert_eq!(dashboard.visible_count(), 1);
    let (is_filtered, visible, total, app, bg) =
        super::processes::collect_table_totals(&dashboard, &mut icon_cache).expect("totals");
    assert!(!is_filtered);
    assert_eq!(visible, 1);
    assert_eq!(total, 2);
    assert!(((app.cpu_percent + bg.cpu_percent) - 35.0).abs() < 1e-4);
    assert_eq!(app.memory_bytes + bg.memory_bytes, 5_000);
    assert_eq!(app.threads + bg.threads, 5);

    // Active filter matching 1 row: must mark filtered and sum only visible row.
    dashboard.apply(Command::SetTreeView(false));
    dashboard.apply(Command::SetFilterText("parent-proc".to_string()));
    let (is_filtered, visible, total, app, bg) =
        super::processes::collect_table_totals(&dashboard, &mut icon_cache).expect("totals");
    assert!(is_filtered);
    assert_eq!(visible, 1);
    assert_eq!(total, 2);
    assert!(((app.cpu_percent + bg.cpu_percent) - 10.0).abs() < 1e-4);
    assert_eq!(app.memory_bytes + bg.memory_bytes, 1_000);
    assert_eq!(app.threads + bg.threads, 2);

    // Active filter matching ALL rows: must still report is_filtered == true.
    dashboard.apply(Command::SetFilterText("proc".to_string()));
    let (is_filtered, visible, total, _, _) =
        super::processes::collect_table_totals(&dashboard, &mut icon_cache).expect("totals");
    assert!(is_filtered);
    assert_eq!(visible, 2);
    assert_eq!(total, 2);

    // Active filter + collapsed tree: sums only the displayed parent row and labels it (1/2).
    dashboard.apply(Command::SetTreeView(true));
    let (is_filtered, visible, total, app, bg) =
        super::processes::collect_table_totals(&dashboard, &mut icon_cache).expect("totals");
    assert!(is_filtered);
    assert_eq!(visible, 1);
    assert_eq!(total, 2);
    assert!(((app.cpu_percent + bg.cpu_percent) - 10.0).abs() < 1e-4);
    assert_eq!(app.memory_bytes + bg.memory_bytes, 1_000);
    assert_eq!(app.threads + bg.threads, 2);
    let label = super::processes::format_table_totals_label(is_filtered, visible, total);
    let breakdown =
        super::processes::format_table_totals_breakdown(app.cpu_percent, bg.cpu_percent);
    assert_eq!(label, "絞り込み合計 (1/2)");
    assert_eq!(breakdown, "アプリ 0.0% / バック 10.0%");
}

#[test]
fn display_options_are_persisted_and_restored() {
    // 1. SettingsSnapshot defaults must match Settings::default() for all display options.
    let default_settings = crate::settings::Settings::default();
    let default_snapshot = super::SettingsSnapshot::defaults();
    assert_eq!(
        default_snapshot.show_app_icons,
        default_settings.show_app_icons
    );
    assert_eq!(
        default_snapshot.group_by_type,
        default_settings.group_by_type
    );
    assert_eq!(default_snapshot.chart_style, default_settings.chart_style);

    // 2. Non-default display options captured by build_settings survive save_to -> load_from.
    let mut dashboard = Dashboard::new(PlatformInfo::native("Linux"), Duration::from_secs(2));
    let _ = dashboard.apply(Command::SetInterval(Duration::from_millis(2_000)));
    let _ = dashboard.apply(Command::SetDetailsVisible(false));
    let _ = dashboard.apply(Command::SetTreeView(true));

    let snapshot = super::SettingsSnapshot::capture(
        &dashboard,
        tm_viewmodel::Theme::Light,
        false,
        false,
        ChartStyle::Pie,
    );
    assert!(!snapshot.show_app_icons);
    assert!(!snapshot.group_by_type);
    assert_eq!(snapshot.chart_style, ChartStyle::Pie);

    let built = super::actions::build_settings(
        &dashboard,
        snapshot.theme,
        snapshot.show_app_icons,
        snapshot.group_by_type,
        snapshot.chart_style,
    );
    let temp_dir =
        std::env::temp_dir().join(format!("gpui-tm-display-options-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    let temp_path = temp_dir.join("settings.json");
    crate::settings::save_to(&temp_path, &built).expect("save_to");
    let reloaded = crate::settings::load_from(&temp_path).expect("load_from");
    let _ = std::fs::remove_dir_all(&temp_dir);

    assert_eq!(reloaded.interval_ms, 2_000);
    assert!(!reloaded.details_visible);
    assert!(reloaded.tree_view);
    assert_eq!(reloaded.theme, tm_viewmodel::Theme::Light);
    assert!(!reloaded.show_app_icons);
    assert!(!reloaded.group_by_type);
    assert_eq!(reloaded.chart_style, ChartStyle::Pie);

    // 3. UI wiring regression guards: top-bar chart toggle persists and modal labels drop session-only wording.
    let render_src = include_str!("render.rs");
    let toggle_block = render_src
        .split("\"toggle-chart-style\"")
        .nth(1)
        .expect("toggle-chart-style button must exist")
        .split("\"toggle-details\"")
        .next()
        .expect("toggle-chart-style block must end before toggle-details");
    assert!(
        toggle_block.contains("this.save_settings()"),
        "top bar chart style toggle must persist settings: {toggle_block}"
    );

    let overlays_src = include_str!("overlays.rs");
    assert!(
        !overlays_src.contains("セッション内"),
        "persisted display options must not be labelled session-only"
    );
}
