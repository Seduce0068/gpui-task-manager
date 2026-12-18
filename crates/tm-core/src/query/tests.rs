use std::borrow::Cow;
use std::cmp::Ordering;

use crate::model::{ProcessSnapshot, ProcessStatus};

use super::filter_sort::compare;
use super::unicode::{
    cmp_ignore_case, contains_ignore_case, eq_ignore_case, nfc_fold, nfc_fold_cow,
};
use super::*;
use crate::model::ProcessKey;

fn process(pid: u32, name: &str, cpu: f32, memory: u64) -> ProcessSnapshot {
    ProcessSnapshot {
        key: ProcessKey::new(pid, 1_000 + pid as u64),
        name: name.to_string(),
        command: format!("/usr/bin/{name} --flag"),
        user: Some("user".to_string()),
        status: ProcessStatus::Sleeping,
        cpu_percent: cpu,
        memory_bytes: memory,
        threads: Some(4),
        ..ProcessSnapshot::default()
    }
}

fn sample() -> Vec<ProcessSnapshot> {
    vec![
        process(300, "firefox", 12.5, 1_000),
        process(100, "systemd", 0.1, 4_000),
        process(200, "code", 30.0, 2_000),
    ]
}

fn process_with_vm(pid: u32, name: &str, virtual_memory: u64) -> ProcessSnapshot {
    let mut item = process(pid, name, 0.0, 1);
    item.virtual_memory_bytes = virtual_memory;
    item
}

#[test]
fn sort_key_labels_directions_and_arrows_are_stable() {
    // These values are shown in the header and asserted by the CDP proof
    // hook (`sort=名前`, `dir=asc`), so pin every variant here.
    let cases = [
        (SortKey::Cpu, "CPU", SortDirection::Descending),
        (SortKey::Memory, "メモリ", SortDirection::Descending),
        (
            SortKey::VirtualMemory,
            "仮想メモリ",
            SortDirection::Descending,
        ),
        (SortKey::Pid, "PID", SortDirection::Ascending),
        (SortKey::Name, "名前", SortDirection::Ascending),
        (SortKey::User, "ユーザー", SortDirection::Ascending),
        (SortKey::Status, "状態", SortDirection::Ascending),
        (SortKey::Threads, "スレッド", SortDirection::Ascending),
        (SortKey::StartTime, "起動時刻", SortDirection::Ascending),
    ];
    for (key, label, direction) in cases {
        assert_eq!(key.label(), label);
        assert_eq!(key.default_direction(), direction);
        assert_eq!(SortSpec::new(key).direction, direction);
    }
    assert_eq!(SortDirection::Ascending.arrow(), "▲");
    assert_eq!(SortDirection::Descending.arrow(), "▼");
    assert_eq!(
        SortDirection::Ascending.flipped(),
        SortDirection::Descending
    );
}

#[test]
fn default_sort_is_cpu_descending() {
    let sorted = filter_and_sort(&sample(), &Filter::default(), SortSpec::default());
    assert_eq!(sorted, vec![2, 0, 1]);
}

#[test]
fn nan_cpu_sorts_as_zero_like_the_history() {
    // The chart clamps non-finite percentages to 0; sorting must agree so
    // the table order matches the displayed bars (R1S-DATA-07).
    let mut processes = sample();
    processes[0].cpu_percent = f32::NAN;
    let sorted = filter_and_sort(&processes, &Filter::default(), SortSpec::default());
    assert_eq!(sorted, vec![2, 1, 0]);
}

#[test]
fn negative_cpu_sorts_as_zero_like_the_display() {
    // Negative values render as "0.0%"; sorting must agree. Ascending
    // order makes the pre-fix behaviour visible (the negative row first).
    let mut processes = sample();
    processes[0].cpu_percent = -5.0;
    processes[1].cpu_percent = 0.0;
    processes[2].cpu_percent = 0.0;
    let spec = SortSpec {
        key: SortKey::Cpu,
        direction: SortDirection::Ascending,
    };
    let sorted = filter_and_sort(&processes, &Filter::default(), spec);
    assert_eq!(sorted, vec![1, 2, 0]);

    // `total_cmp` also orders -0.0 before +0.0; the floor must remove it.
    processes[0].cpu_percent = -0.0;
    let sorted = filter_and_sort(&processes, &Filter::default(), spec);
    assert_eq!(sorted, vec![1, 2, 0]);
}

#[test]
fn toggle_same_column_flips_direction() {
    let mut spec = SortSpec::default();
    spec.toggle(SortKey::Cpu);
    assert_eq!(spec.direction, SortDirection::Ascending);
    spec.toggle(SortKey::Cpu);
    assert_eq!(spec.direction, SortDirection::Descending);
}

#[test]
fn toggle_other_column_uses_its_default() {
    let mut spec = SortSpec::default();
    spec.toggle(SortKey::Pid);
    assert_eq!(spec.key, SortKey::Pid);
    assert_eq!(spec.direction, SortDirection::Ascending);
}

#[test]
fn ties_are_broken_by_pid() {
    let processes = vec![process(9, "b", 5.0, 1), process(2, "a", 5.0, 1)];
    let sorted = filter_and_sort(&processes, &Filter::default(), SortSpec::default());
    assert_eq!(sorted, vec![1, 0]);
}

#[test]
fn virtual_memory_sort_uses_address_space_and_defaults_descending() {
    // R5-I01: the address space must be its own sort column, not a copy of
    // RSS. First click on the column shows the largest VM at the top.
    let processes = vec![
        process_with_vm(1, "small", 100),
        process_with_vm(2, "large", 900),
        process_with_vm(3, "medium", 500),
    ];
    let spec = SortSpec::new(SortKey::VirtualMemory);
    assert_eq!(spec.direction, SortDirection::Descending);
    let sorted = filter_and_sort(&processes, &Filter::default(), spec);
    assert_eq!(sorted, vec![1, 2, 0]);

    let ascending = SortSpec {
        key: SortKey::VirtualMemory,
        direction: SortDirection::Ascending,
    };
    let sorted = filter_and_sort(&processes, &Filter::default(), ascending);
    assert_eq!(sorted, vec![0, 2, 1]);
}

#[test]
fn virtual_memory_sort_is_independent_from_resident_memory() {
    // A process with a small RSS but a huge address space must lead the VM
    // order even though RSS sorting puts it last.
    let mut small_rss = process(1, "small-rss", 0.0, 100);
    small_rss.virtual_memory_bytes = 9_000;
    let mut large_rss = process(2, "large-rss", 0.0, 8_000);
    large_rss.virtual_memory_bytes = 1_000;
    let processes = vec![small_rss, large_rss];
    let sorted = filter_and_sort(
        &processes,
        &Filter::default(),
        SortSpec::new(SortKey::VirtualMemory),
    );
    assert_eq!(sorted, vec![0, 1]);
    let sorted = filter_and_sort(
        &processes,
        &Filter::default(),
        SortSpec::new(SortKey::Memory),
    );
    assert_eq!(sorted, vec![1, 0]);
}

#[test]
fn virtual_memory_ties_are_broken_by_pid() {
    let processes = vec![process_with_vm(9, "b", 500), process_with_vm(2, "a", 500)];
    let sorted = filter_and_sort(
        &processes,
        &Filter::default(),
        SortSpec::new(SortKey::VirtualMemory),
    );
    assert_eq!(sorted, vec![1, 0]);
}

#[test]
fn case_insensitive_helpers_handle_unicode_expansion() {
    // `İ` lowercases to two chars (`i` + combining dot); both helpers must
    // agree so sorting and filtering do not disagree about the same name.
    assert!(eq_ignore_case("İ", "i\u{307}"));
    assert_eq!(cmp_ignore_case("İ", "i\u{307}"), Ordering::Equal);
    assert!(contains_ignore_case("直美的İ", "İ"));
    // Empty needles always match, and ASCII folding still works.
    assert!(contains_ignore_case("anything", ""));
    assert!(eq_ignore_case("Firefox", "firefox"));
    // `ß` does not expand to `ss` under Unicode lowercase: document it.
    assert!(!eq_ignore_case("straße", "strasse"));
}

#[test]
fn name_sort_is_case_insensitive() {
    let processes = vec![process(1, "Zsh", 0.0, 1), process(2, "bash", 0.0, 1)];
    let spec = SortSpec::new(SortKey::Name);
    let sorted = filter_and_sort(&processes, &Filter::default(), spec);
    assert_eq!(sorted, vec![1, 0]);
}

#[test]
fn text_filter_matches_name_command_user_and_pid() {
    let processes = sample();
    for query in ["fire", "/usr/bin/code", "user", "100"] {
        let filter = Filter {
            text: query.to_string(),
            ..Filter::default()
        };
        let sorted = filter_and_sort(&processes, &filter, SortSpec::default());
        assert!(!sorted.is_empty(), "query {query} should match");
    }
}

#[test]
fn status_and_user_filters_match_exactly() {
    let processes = sample();
    let sleeping = Filter {
        status: Some(ProcessStatus::Sleeping),
        ..Filter::default()
    };
    assert!(processes.iter().all(|p| sleeping.matches(p)));
    let running = Filter {
        status: Some(ProcessStatus::Running),
        ..Filter::default()
    };
    assert!(processes.iter().all(|p| !running.matches(p)));

    let matching_user = Filter {
        user: Some("USER".to_string()),
        ..Filter::default()
    };
    assert!(processes.iter().all(|p| matching_user.matches(p)));
    let other_user = Filter {
        user: Some("root".to_string()),
        ..Filter::default()
    };
    assert!(processes.iter().all(|p| !other_user.matches(p)));
}

#[test]
fn text_filter_requires_every_token() {
    let filter = Filter {
        text: "firefox code".to_string(),
        ..Filter::default()
    };
    assert!(filter_and_sort(&sample(), &filter, SortSpec::default()).is_empty());
}

#[test]
fn text_filter_is_case_insensitive() {
    let filter = Filter {
        text: "FIREFOX".to_string(),
        ..Filter::default()
    };
    assert_eq!(
        filter_and_sort(&sample(), &filter, SortSpec::default()).len(),
        1
    );
}

#[test]
fn negative_and_non_finite_cpu_match_zero_threshold_like_the_display() {
    let filter = Filter {
        min_cpu_percent: Some(0.0),
        ..Filter::default()
    };
    for cpu in [-5.0, -0.0, f32::NAN, f32::NEG_INFINITY] {
        assert!(
            filter.matches(&process(1, "p", cpu, 1)),
            "{cpu:?} renders as 0.0% and must match a 0.0 threshold"
        );
    }
    let strict = Filter {
        min_cpu_percent: Some(0.1),
        ..Filter::default()
    };
    assert!(!strict.matches(&process(1, "p", -5.0, 1)));
}

#[test]
fn threshold_filters_are_inclusive() {
    let filter = Filter {
        min_cpu_percent: Some(12.5),
        min_memory_bytes: Some(1_000),
        ..Filter::default()
    };
    let sorted = filter_and_sort(&sample(), &filter, SortSpec::default());
    assert_eq!(sorted, vec![2, 0]);
}

#[test]
fn non_finite_cpu_threshold_is_ignored_instead_of_hiding_every_row() {
    let processes = sample();
    for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let filter = Filter {
            min_cpu_percent: Some(invalid),
            ..Filter::default()
        };
        // The field is still explicitly set, so `is_active()` is unchanged;
        // only its use as a numeric bound is suppressed.
        assert!(filter.is_active());
        assert_eq!(
            processes.iter().filter(|p| filter.matches(p)).count(),
            processes.len(),
            "non-finite threshold {invalid:?} must not become a real bound"
        );
        assert_eq!(
            filter_and_sort(&processes, &filter, SortSpec::default()).len(),
            processes.len()
        );
    }

    // Finite thresholds keep their inclusive boundary and strict comparison.
    let inclusive = Filter {
        min_cpu_percent: Some(12.5),
        ..Filter::default()
    };
    assert_eq!(
        processes.iter().filter(|p| inclusive.matches(p)).count(),
        2,
        "12.5% must be included"
    );
    let strict = Filter {
        min_cpu_percent: Some(12.6),
        ..Filter::default()
    };
    assert_eq!(
        processes.iter().filter(|p| strict.matches(p)).count(),
        1,
        "only the 30% process remains above 12.6%"
    );
}

#[test]
fn cpu_and_memory_thresholds_apply_independently() {
    let processes = sample();
    let cpu = Filter {
        min_cpu_percent: Some(20.0),
        ..Filter::default()
    };
    assert_eq!(
        processes.iter().filter(|p| cpu.matches(p)).count(),
        1,
        "only the 30% CPU process passes"
    );
    let memory = Filter {
        min_memory_bytes: Some(3_000),
        ..Filter::default()
    };
    assert_eq!(
        processes.iter().filter(|p| memory.matches(p)).count(),
        1,
        "only the 4 KB process passes"
    );
}

#[test]
fn virtual_memory_threshold_filter_is_inclusive() {
    let processes = vec![
        process_with_vm(1, "a", 100),
        process_with_vm(2, "b", 500),
        process_with_vm(3, "c", 1_000),
    ];
    let filter = Filter {
        min_virtual_memory_bytes: Some(500),
        ..Filter::default()
    };
    assert!(filter.is_active());
    let mut sorted = filter_and_sort(&processes, &filter, SortSpec::default());
    sorted.sort_unstable();
    assert_eq!(sorted, vec![1, 2], "the 500-byte boundary must be included");
}

#[test]
fn virtual_and_resident_memory_thresholds_apply_independently() {
    let mut small_rss = process(1, "a", 0.0, 100);
    small_rss.virtual_memory_bytes = 5_000;
    let mut large_rss = process(2, "b", 0.0, 5_000);
    large_rss.virtual_memory_bytes = 100;
    let processes = vec![small_rss, large_rss];

    let virtual_only = Filter {
        min_virtual_memory_bytes: Some(1_000),
        ..Filter::default()
    };
    assert_eq!(
        filter_and_sort(&processes, &virtual_only, SortSpec::default()),
        vec![0]
    );
    let resident_only = Filter {
        min_memory_bytes: Some(1_000),
        ..Filter::default()
    };
    assert_eq!(
        filter_and_sort(&processes, &resident_only, SortSpec::default()),
        vec![1]
    );
    let both = Filter {
        min_memory_bytes: Some(1_000),
        min_virtual_memory_bytes: Some(1_000),
        ..Filter::default()
    };
    assert!(filter_and_sort(&processes, &both, SortSpec::default()).is_empty());
}

#[test]
fn virtual_memory_threshold_combines_with_existing_filters() {
    // Adding the new field must not change how text/CPU/status filters AND
    // together (the same contract the shells and the redaction path rely on).
    let processes = vec![
        process_with_vm(1, "keep", 900),
        process_with_vm(2, "drop", 900),
        process_with_vm(3, "keep", 100),
    ];
    let filter = Filter {
        text: "keep".to_string(),
        status: Some(ProcessStatus::Sleeping),
        min_cpu_percent: Some(0.0),
        min_virtual_memory_bytes: Some(500),
        ..Filter::default()
    };
    assert_eq!(
        filter_and_sort(&processes, &filter, SortSpec::default()),
        vec![0]
    );
}

#[test]
fn active_detection_ignores_blank_text() {
    assert!(!Filter::default().is_active());
    assert!(!Filter {
        text: "   ".to_string(),
        ..Filter::default()
    }
    .is_active());
    assert!(Filter {
        text: "x".to_string(),
        ..Filter::default()
    }
    .is_active());
}

#[test]
fn every_filter_field_marks_the_filter_active() {
    // `is_active` drives the UI's "filtered" indicator; each field must be
    // recognised, otherwise a threshold-only filter would look inactive.
    let cases = [
        Filter {
            user: Some("user".to_string()),
            ..Filter::default()
        },
        Filter {
            status: Some(ProcessStatus::Running),
            ..Filter::default()
        },
        Filter {
            min_cpu_percent: Some(0.0),
            ..Filter::default()
        },
        Filter {
            min_memory_bytes: Some(0),
            ..Filter::default()
        },
        Filter {
            min_virtual_memory_bytes: Some(0),
            ..Filter::default()
        },
    ];
    for filter in cases {
        assert!(filter.is_active(), "{filter:?} must be active");
    }
}

#[test]
fn nfc_fold_equates_canonical_decompositions() {
    // R1S-DATA-05: the same name typed with a different input method must
    // compare equal in both sorting and filtering.
    assert_eq!(nfc_fold("cafe\u{301}"), nfc_fold("café"));
    assert!(eq_ignore_case("café", "cafe\u{301}"));
    assert!(contains_ignore_case("cafe\u{301} menu", "CAFÉ"));
    assert!(eq_ignore_case("\u{30ac}", "\u{30ab}\u{3099}"));
    assert!(eq_ignore_case("が", "か\u{3099}"));
    // Hangul is composed/decomposed algorithmically.
    assert!(eq_ignore_case("각", "\u{1100}\u{1161}\u{11a8}"));
    // The pre-existing lowercase expansion case still holds.
    assert!(eq_ignore_case("İ", "i\u{307}"));
    assert!(!eq_ignore_case("straße", "strasse"));
}

#[test]
fn nfc_fold_reorders_combining_marks() {
    // Canonical ordering (UAX #15) must happen before composition.
    assert_eq!(nfc_fold("q\u{0301}\u{0327}"), nfc_fold("q\u{0327}\u{0301}"));
    assert!(eq_ignore_case("q\u{0301}\u{0327}", "q\u{0327}\u{0301}"));
}

#[test]
fn final_sigma_is_case_folded() {
    // R1S-DATA-06: `Σ`.to_lowercase() is `σ` but `ς` stays `ς` in Rust.
    assert!(eq_ignore_case("Σ", "ς"));
    assert!(eq_ignore_case("ΟΔΟΣ", "οδος"));
}

#[test]
fn nfc_fold_ascii_fast_path_borrows_lowercase_and_folds_uppercase() {
    // Already-lowercase ASCII is the common process name/token shape: the
    // fold must not allocate for it.
    let lower = "firefox";
    match nfc_fold_cow(lower) {
        Cow::Borrowed(value) => {
            assert!(std::ptr::eq(value, lower), "lowercase ASCII must borrow")
        }
        Cow::Owned(value) => panic!("lowercase ASCII folded by allocation: {value}"),
    }
    assert_eq!(nfc_fold_cow("FireFox"), "firefox");
    assert_eq!(nfc_fold("FireFox"), "firefox");
    assert_eq!(nfc_fold("ABC-123_x"), "abc-123_x");
    assert!(eq_ignore_case("FireFox", "firefox"));
    assert!(!eq_ignore_case("FireFox", "chromium"));
    // Non-ASCII input still takes the owned NFC path.
    assert!(matches!(nfc_fold_cow("café"), Cow::Owned(_)));
    assert_eq!(nfc_fold_cow("cafe\u{301}"), nfc_fold("café"));
}

#[test]
fn name_and_user_sort_use_pre_folded_keys() {
    // Folding is precomputed per process for text columns; the visible
    // order (including PID tie-breaks) must match folding per comparison.
    let mut beta = process(30, "Beta", 0.0, 1);
    beta.user = Some("Bob".into());
    let mut alpha_lower = process(10, "alpha", 0.0, 1);
    alpha_lower.user = None;
    let mut alpha_upper = process(20, "ALPHA", 0.0, 1);
    alpha_upper.user = Some("alice".into());
    let mut cafe_nfc = process(40, "café", 0.0, 1);
    cafe_nfc.user = Some("carol".into());
    let mut cafe_nfd = process(50, "cafe\u{301}", 0.0, 1);
    cafe_nfd.user = Some("Carol".into());
    let processes = vec![beta, alpha_lower, alpha_upper, cafe_nfc, cafe_nfd];

    let name_asc = SortSpec {
        key: SortKey::Name,
        direction: SortDirection::Ascending,
    };
    assert_eq!(
        filter_and_sort(&processes, &Filter::default(), name_asc),
        vec![1, 2, 0, 3, 4]
    );
    let name_desc = SortSpec {
        key: SortKey::Name,
        direction: SortDirection::Descending,
    };
    // Direction reverses the folded order; the PID tie-break stays
    // ascending inside each equal-name group.
    assert_eq!(
        filter_and_sort(&processes, &Filter::default(), name_desc),
        vec![3, 4, 0, 1, 2]
    );
    let user_asc = SortSpec {
        key: SortKey::User,
        direction: SortDirection::Ascending,
    };
    assert_eq!(
        filter_and_sort(&processes, &Filter::default(), user_asc),
        vec![1, 2, 0, 3, 4]
    );
}

#[test]
fn matches_folds_tokens_once_across_name_command_user_and_pid() {
    let mut item = process(4242, "FireFox", 0.0, 1);
    item.command = "/usr/bin/firefox --profile Work".into();
    item.user = Some("Alice".into());
    // Each token matches a different field; all must pass (AND query),
    // with tokens folded independently of the raw PID-substring rule.
    for text in [
        "FIREFOX alice 4242 profile",
        "firefox ALICE",
        "4242",
        "PROFILE work",
    ] {
        let filter = Filter {
            text: text.to_string(),
            ..Filter::default()
        };
        assert!(filter.matches(&item), "{text:?} must match {item:?}");
    }
    for text in ["firefox missing", "alice 9999", "chromium"] {
        let filter = Filter {
            text: text.to_string(),
            ..Filter::default()
        };
        assert!(!filter.matches(&item), "{text:?} must not match {item:?}");
    }
    // A decomposed query token still matches an NFC name through the
    // pre-folded token path.
    let mut cafe = process(7, "café", 0.0, 1);
    cafe.user = Some("Alice".into());
    let filter = Filter {
        text: "cafe\u{301} alice".to_string(),
        ..Filter::default()
    };
    assert!(filter.matches(&cafe));
}

#[test]
fn nfd_filter_text_matches_nfc_process_and_user() {
    // The regression that motivated R1S-DATA-05: an NFD query must find an
    // NFC process name and an NFC user filter must match an NFD field.
    let mut process = process(1, "café", 0.0, 1);
    process.user = Some("cafe\u{301}ユーザー".to_string());
    let processes = vec![process];

    let text = Filter {
        text: "cafe\u{301}".to_string(),
        ..Filter::default()
    };
    assert_eq!(
        filter_and_sort(&processes, &text, SortSpec::default()),
        vec![0]
    );

    let user = Filter {
        user: Some("caféユーザー".to_string()),
        ..Filter::default()
    };
    assert!(user.matches(&processes[0]));
}

#[test]
fn flatten_process_tree_preserves_roots_and_children() {
    let mut parent = process(1, "init", 0.0, 1);
    parent.parent_pid = None;
    let mut child = process(2, "bash", 0.0, 1);
    child.parent_pid = Some(1);
    let mut grandchild = process(3, "vim", 0.0, 1);
    grandchild.parent_pid = Some(2);
    let mut other = process(4, "other", 0.0, 1);
    other.parent_pid = None;
    let processes = vec![parent, child, grandchild, other];
    let rows = flatten_process_tree(&processes, &[0, 1, 2, 3], &std::collections::HashSet::new());
    assert_eq!(
        rows,
        vec![
            ProcessTreeRow {
                index: 0,
                depth: 0,
                has_children: true
            },
            ProcessTreeRow {
                index: 1,
                depth: 1,
                has_children: true
            },
            ProcessTreeRow {
                index: 2,
                depth: 2,
                has_children: false
            },
            ProcessTreeRow {
                index: 3,
                depth: 0,
                has_children: false
            },
        ]
    );
}

#[test]
fn flatten_process_tree_treats_missing_parent_as_root() {
    let mut child = process(10, "child", 0.0, 1);
    child.parent_pid = Some(999);
    let processes = vec![child];
    let rows = flatten_process_tree(&processes, &[0], &std::collections::HashSet::new());
    assert_eq!(
        rows,
        vec![ProcessTreeRow {
            index: 0,
            depth: 0,
            has_children: false
        }]
    );
}

#[test]
fn flatten_process_tree_treats_self_parent_as_root() {
    // A corrupt snapshot can name a process as its own parent; it must
    // still appear as a root instead of vanishing from the tree.
    let mut process = process(7, "self", 0.0, 1);
    process.parent_pid = Some(7);
    let rows = flatten_process_tree(&[process], &[0], &std::collections::HashSet::new());
    assert_eq!(
        rows,
        vec![ProcessTreeRow {
            index: 0,
            depth: 0,
            has_children: false,
        }]
    );
}

#[test]
fn flatten_process_tree_survives_a_parent_cycle() {
    // Malformed data (a hand-crafted agent response or a kernel race) can
    // describe two processes as each other's parent. Neither becomes a
    // root, so without a fallback both would silently disappear from the
    // tree view.
    let mut a = process(1, "a", 0.0, 1);
    a.parent_pid = Some(2);
    let mut b = process(2, "b", 0.0, 1);
    b.parent_pid = Some(1);
    let processes = vec![a, b];
    let rows = flatten_process_tree(&processes, &[0, 1], &std::collections::HashSet::new());
    assert_eq!(
        rows.len(),
        2,
        "both processes must remain visible: {rows:?}"
    );
}

#[test]
fn flatten_process_tree_survives_a_three_node_cycle() {
    let mut a = process(1, "a", 0.0, 1);
    a.parent_pid = Some(2);
    let mut b = process(2, "b", 0.0, 1);
    b.parent_pid = Some(3);
    let mut c = process(3, "c", 0.0, 1);
    c.parent_pid = Some(1);
    let processes = vec![a, b, c];
    let rows = flatten_process_tree(&processes, &[0, 1, 2], &std::collections::HashSet::new());
    assert_eq!(rows.len(), 3, "all cycle members must be visible: {rows:?}");
    let mut depths = rows.iter().map(|row| row.depth).collect::<Vec<_>>();
    depths.sort_unstable();
    assert_eq!(
        depths,
        vec![0, 1, 2],
        "the walk must terminate without loops"
    );
}

#[test]
fn flatten_process_tree_cycle_keeps_normal_subtree() {
    let mut root = process(1, "root", 0.0, 1);
    root.parent_pid = None;
    let mut child = process(2, "child", 0.0, 1);
    child.parent_pid = Some(1);
    let mut x = process(3, "x", 0.0, 1);
    x.parent_pid = Some(4);
    let mut y = process(4, "y", 0.0, 1);
    y.parent_pid = Some(3);
    let processes = vec![root, child, x, y];
    let rows = flatten_process_tree(&processes, &[0, 1, 2, 3], &std::collections::HashSet::new());
    assert_eq!(rows.len(), 4, "no process may be dropped: {rows:?}");
}

#[test]
fn flatten_process_tree_cycle_honours_collapsed_nodes() {
    // A cycle with one collapsed member: both members must stay visible,
    // and the fallback pass must not create an unbounded depth chain.
    let mut a = process(1, "a", 0.0, 1);
    a.parent_pid = Some(2);
    let mut b = process(2, "b", 0.0, 1);
    b.parent_pid = Some(1);
    let processes = vec![a, b];
    let mut collapsed = std::collections::HashSet::new();
    collapsed.insert(processes[0].key);
    let rows = flatten_process_tree(&processes, &[0, 1], &collapsed);
    assert_eq!(rows.len(), 2, "cycle members remain visible: {rows:?}");
    assert!(
        rows.iter().all(|row| row.depth <= 1),
        "collapsed cycle must not create deep chains: {rows:?}"
    );
}

#[test]
fn flatten_process_tree_handles_a_large_chain_linearly() {
    // The cycle fallback walks every index; verify that the visited guard
    // keeps it O(n) and emits each process exactly once even for a long
    // chain (the common shape on a real machine).
    let mut processes = Vec::with_capacity(1_000);
    for pid in 1..=1_000u32 {
        let mut item = process(pid, "chain", 0.0, 1);
        item.parent_pid = if pid == 1 { None } else { Some(pid - 1) };
        processes.push(item);
    }
    let indices = (0..processes.len()).collect::<Vec<_>>();
    let rows = flatten_process_tree(&processes, &indices, &std::collections::HashSet::new());
    assert_eq!(rows.len(), processes.len());
    let mut unique = rows.iter().map(|row| row.index).collect::<Vec<_>>();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), processes.len(), "no duplicate rows");
    assert_eq!(rows.first().map(|row| row.depth), Some(0));
    assert_eq!(rows.last().map(|row| row.depth), Some(999));
}

#[test]
fn flatten_process_tree_respects_selected_order_for_roots() {
    let mut a = process(1, "a", 0.0, 1);
    a.parent_pid = None;
    let mut b = process(2, "b", 0.0, 1);
    b.parent_pid = None;
    let processes = vec![a, b];
    let rows = flatten_process_tree(&processes, &[1, 0], &std::collections::HashSet::new());
    assert_eq!(rows.iter().map(|r| r.index).collect::<Vec<_>>(), vec![1, 0]);
}

#[test]
fn flatten_process_tree_handles_child_before_parent_in_input() {
    let mut child = process(2, "child", 0.0, 1);
    child.parent_pid = Some(1);
    let mut parent = process(1, "parent", 0.0, 1);
    parent.parent_pid = None;
    let processes = vec![child, parent];
    let rows = flatten_process_tree(&processes, &[0, 1], &std::collections::HashSet::new());
    assert_eq!(rows.iter().map(|r| r.index).collect::<Vec<_>>(), vec![1, 0]);
    assert_eq!(
        rows[0],
        ProcessTreeRow {
            index: 1,
            depth: 0,
            has_children: true
        }
    );
    assert_eq!(
        rows[1],
        ProcessTreeRow {
            index: 0,
            depth: 1,
            has_children: false
        }
    );
}

#[test]
fn flatten_process_tree_preserves_sibling_order_from_indices() {
    let mut root = process(1, "root", 0.0, 1);
    root.parent_pid = None;
    let mut c1 = process(2, "c1", 0.0, 1);
    c1.parent_pid = Some(1);
    let mut c2 = process(3, "c2", 0.0, 1);
    c2.parent_pid = Some(1);
    let processes = vec![root, c1, c2];
    let rows = flatten_process_tree(&processes, &[0, 2, 1], &std::collections::HashSet::new());
    assert_eq!(
        rows.iter().map(|r| r.index).collect::<Vec<_>>(),
        vec![0, 2, 1]
    );
}

#[test]
fn flatten_process_tree_hides_children_when_collapsed() {
    let parent = ProcessKey::new(10, 1);
    let child = ProcessKey::new(11, 2);
    let processes = vec![
        ProcessSnapshot {
            key: parent,
            parent_pid: None,
            name: "root".to_string(),
            command: "root".to_string(),
            ..ProcessSnapshot::default()
        },
        ProcessSnapshot {
            key: child,
            parent_pid: Some(parent.pid),
            name: "child".to_string(),
            command: "child".to_string(),
            ..ProcessSnapshot::default()
        },
    ];
    let mut collapsed = std::collections::HashSet::new();
    collapsed.insert(parent);
    let rows = flatten_process_tree(&processes, &[0, 1], &collapsed);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].index, 0);
    assert_eq!(rows[0].depth, 0);
    assert!(rows[0].has_children);
}

#[test]
fn filtered_text_sort_matches_reference_order_stability_and_tiebreaks() {
    let mut p0 = process(50, "Excluded-Z", 1.0, 100);
    p0.user = Some("zoe".into());
    let mut p1 = process(30, "Beta", 20.0, 100);
    p1.user = Some("Bob".into());
    let mut p2 = process(10, "alpha", 20.0, 100);
    p2.user = None;
    let mut p3 = process(20, "ALPHA", 20.0, 100);
    p3.user = Some("alice".into());
    let mut p4 = process(20, "alpha", 25.0, 100);
    p4.user = Some("ALICE".into());
    let mut p5 = process(40, "café", 30.0, 100);
    p5.user = Some("carol".into());
    let mut p6 = process(45, "cafe\u{301}", 30.0, 100);
    p6.user = Some("Carol".into());
    let mut p7 = process(5, "Excluded-A", 0.5, 100);
    p7.user = Some("aaron".into());
    let processes = vec![p0, p1, p2, p3, p4, p5, p6, p7];

    let filter = Filter {
        min_cpu_percent: Some(15.0),
        ..Filter::default()
    };

    for key in [SortKey::Name, SortKey::User] {
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            let spec = SortSpec { key, direction };
            let actual = filter_and_sort(&processes, &filter, spec);

            let mut expected: Vec<usize> = processes
                .iter()
                .enumerate()
                .filter(|(_, proc)| filter.matches(proc))
                .map(|(index, _)| index)
                .collect();
            expected.sort_by(|&left, &right| {
                let ordering = compare(&processes[left], &processes[right], key);
                let ordering = match direction {
                    SortDirection::Ascending => ordering,
                    SortDirection::Descending => ordering.reverse(),
                };
                ordering.then_with(|| processes[left].key.pid.cmp(&processes[right].key.pid))
            });

            assert_eq!(actual, expected, "mismatch for {key:?} {direction:?}");
        }
    }

    // Zero-match and single-match filters bypass folding while preserving indices.
    let none_filter = Filter {
        min_cpu_percent: Some(99.0),
        ..Filter::default()
    };
    assert!(filter_and_sort(&processes, &none_filter, SortSpec::new(SortKey::Name)).is_empty());
    let single_filter = Filter {
        text: "beta".to_string(),
        ..Filter::default()
    };
    assert_eq!(
        filter_and_sort(&processes, &single_filter, SortSpec::new(SortKey::User)),
        vec![1]
    );
}

#[test]
fn filtered_text_sort_handles_large_list_with_small_matching_subset() {
    let mut processes = Vec::with_capacity(2_005);
    for pid in 1..=2_000u32 {
        let mut item = process(pid, &format!("Background-{pid:04}"), 0.1, 100);
        item.user = Some(format!("svc-{pid}"));
        processes.push(item);
    }
    let mut s1 = process(3002, "Zeta", 50.0, 100);
    s1.user = Some("Bob".into());
    let mut s2 = process(3001, "alpha", 50.0, 100);
    s2.user = Some("alice".into());
    let mut s3 = process(3000, "ALPHA", 50.0, 100);
    s3.user = Some("ALICE".into());
    processes.extend([s1, s2, s3]);

    let filter = Filter {
        min_cpu_percent: Some(40.0),
        ..Filter::default()
    };
    assert_eq!(
        filter_and_sort(
            &processes,
            &filter,
            SortSpec {
                key: SortKey::Name,
                direction: SortDirection::Ascending,
            }
        ),
        vec![2002, 2001, 2000]
    );
    assert_eq!(
        filter_and_sort(
            &processes,
            &filter,
            SortSpec {
                key: SortKey::User,
                direction: SortDirection::Descending,
            }
        ),
        vec![2000, 2002, 2001]
    );
}

#[test]
fn flatten_process_tree_handles_deep_chain_without_stack_overflow() {
    // 25,000 nested processes would overflow the default thread stack with a
    // recursive tree walk; the iterative DFS must flatten them cleanly.
    const DEPTH: u32 = 25_000;
    let processes: Vec<ProcessSnapshot> = (1..=DEPTH)
        .map(|pid| {
            let mut proc = process(pid, "worker", 0.0, 0);
            proc.parent_pid = if pid == 1 { None } else { Some(pid - 1) };
            proc
        })
        .collect();
    let indices: Vec<usize> = (0..processes.len()).collect();
    let rows = flatten_process_tree(&processes, &indices, &std::collections::HashSet::new());
    assert_eq!(rows.len(), DEPTH as usize);
    assert_eq!(
        rows[0],
        ProcessTreeRow {
            index: 0,
            depth: 0,
            has_children: true,
        }
    );
    assert_eq!(
        rows[DEPTH as usize - 1],
        ProcessTreeRow {
            index: DEPTH as usize - 1,
            depth: DEPTH as usize - 1,
            has_children: false,
        }
    );
}

#[test]
fn compiled_filter_matches_unicode_tokens_and_user_consistently() {
    let mut p1 = process(101, "Cafe\u{0301}-Runner", 20.0, 100);
    p1.user = Some("ΟΔΥΣΣΕΥΣ".to_string());
    let mut p2 = process(102, "caf\u{00e9}-helper", 20.0, 100);
    p2.user = Some("οδυσσευς".to_string());
    let mut p3 = process(103, "caf\u{00e9}-other", 20.0, 100);
    p3.user = Some("root".to_string());
    let processes = [p1, p2, p3];

    let filter = Filter {
        text: "CAF\u{00c9} 10".to_string(),
        user: Some("οδυσσευσ".to_string()),
        ..Filter::default()
    };
    let expected: Vec<usize> = processes
        .iter()
        .enumerate()
        .filter(|(_, p)| filter.matches(p))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(expected, vec![0, 1]);
    assert_eq!(
        filter_and_sort(&processes, &filter, SortSpec::new(SortKey::Pid)),
        expected
    );
}
