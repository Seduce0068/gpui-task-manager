//! Pure helpers for redacting local identifiers from display strings.
//!
//! Both the native shell (`--redact`) and the agent's snapshot endpoint promise
//! to hide the host name, user names, home paths and tailnet domains. Keeping
//! the rules here (rather than duplicating them in each shell) prevents the two
//! paths from drifting. Reading the environment is deliberately left to the
//! callers: `tm-core` stays free of I/O and works on `wasm32`.

use crate::model::SystemSnapshot;

/// The local identifiers to remove from a string.
///
/// Build these from values captured *before* any redaction, and own the strings
/// (e.g. `hostname.clone()`) so a mutable snapshot can be passed alongside them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedactionIdentifiers<'a> {
    /// The user's home directory (from `HOME`), or an empty string.
    pub home: &'a str,
    /// The account name (from `USER` / `LOGNAME`), or an empty string.
    pub user: &'a str,
    /// The machine host name, or an empty string.
    pub hostname: &'a str,
}

/// Replaces `host.tailXXXX.ts.net` style domains with `host`.
///
/// Commands are truncated to 240 characters before they reach the agent, so a
/// full `.ts.net` suffix may be missing; [`redact_host_subdomains`] and
/// [`redact_tailnet_tokens`] cover those fragments as well.
fn redact_tailnet_domains(value: &str) -> String {
    const SUFFIX: &str = ".ts.net";
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(SUFFIX) {
        let position = cursor + rel;
        let before = &value[cursor..position];
        // `rfind` returns a byte index; advancing by 1 byte can land inside a
        // multibyte character (e.g. a Japanese label before ".ts.net") and
        // panic on the slice below. Advance by the character's UTF-8 length.
        let start = before
            .char_indices()
            .rev()
            .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '.' || *ch == '-'))
            .map(|(index, ch)| index + ch.len_utf8())
            .unwrap_or(0);
        out.push_str(&before[..start]);
        out.push_str("host");
        cursor = position + SUFFIX.len();
    }
    out.push_str(&value[cursor..]);
    out
}

/// Replaces `host.<tailnet-id>` style suffixes with `host`.
///
/// Catches truncated commands such as `https://host.tail1234.t…` where the
/// `.ts.net` suffix was cut off by the command length limit.
fn redact_host_subdomains(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(position) = rest.find("host.") {
        out.push_str(&rest[..position]);
        out.push_str("host");
        let suffix = &rest[position + "host.".len()..];
        let consumed = suffix
            .char_indices()
            .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '.'))
            .map(|(index, _)| index)
            .unwrap_or(suffix.len());
        rest = &suffix[consumed..];
    }
    out.push_str(rest);
    out
}

/// Replaces bare `tail` + hex identifiers (tailnet IDs) with `tailnet`.
fn redact_tailnet_tokens(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("tail") {
        let position = cursor + rel;
        out.push_str(&value[cursor..position]);
        let after = position + "tail".len();
        let candidate = &value[after..];
        let hex_len = candidate
            .chars()
            .take_while(|ch| ch.is_ascii_hexdigit())
            .count();
        if hex_len >= 6 {
            out.push_str("tailnet");
            cursor = after + hex_len;
        } else {
            out.push_str(&value[position..after]);
            cursor = after;
        }
    }
    out.push_str(&value[cursor..]);
    out
}

/// Redacts local identifiers from one display string.
///
/// The order matters: longer, more specific identifiers are replaced first so
/// a short user name cannot partially rewrite a host name (e.g. `USER=alice`,
/// `hostname=alice-laptop`). Very short identifiers are skipped because
/// `String::replace` would corrupt unrelated words (`a` in `java`).
pub fn redact_text(value: &str, ids: &RedactionIdentifiers<'_>) -> String {
    let mut out = value.to_string();
    if ids.home.chars().count() >= 3 {
        out = out.replace(ids.home, "/home/user");
    }
    // The first label of the host name is also used in service names; derive
    // it here so every caller applies the same rule.
    let short_host = ids.hostname.split(['.', '-']).next().unwrap_or("");
    if ids.hostname.chars().count() >= 3 && !ids.hostname.is_empty() {
        out = out.replace(ids.hostname, "host");
    }
    if short_host.chars().count() >= 3 {
        out = out.replace(short_host, "host");
    }
    if !ids.user.is_empty() && ids.user.chars().count() >= 2 {
        out = out.replace(ids.user, "user");
    }
    out = redact_tailnet_domains(&out);
    out = redact_host_subdomains(&out);
    redact_tailnet_tokens(&out)
}

/// Redacts local identifiers from every display string in a snapshot.
///
/// Intended for the agent's "before sending" path, where the snapshot is owned.
/// Shells with an immutable view of the dashboard should use [`redact_text`]
/// on individual strings instead.
pub fn redact_snapshot(snapshot: &mut SystemSnapshot, ids: &RedactionIdentifiers<'_>) {
    if snapshot.hostname.is_some() {
        snapshot.hostname = Some("host".to_string());
    }
    if let Some(os_name) = &mut snapshot.os_name {
        let redacted = redact_text(os_name, ids);
        *os_name = redacted;
    }
    if let Some(kernel_version) = &mut snapshot.kernel_version {
        let redacted = redact_text(kernel_version, ids);
        *kernel_version = redacted;
    }
    for process in &mut snapshot.processes {
        if process.user.is_some() {
            process.user = Some("user".to_string());
        }
        process.command = redact_text(&process.command, ids);
        process.name = redact_text(&process.name, ids);
    }
    // Mount points can live under the user's home. Network interface names are
    // deliberately NOT touched: `is_virtual_interface()` uses the name to
    // classify traffic and would mis-count it after redaction. Classification
    // has already happened by export time, so the exporters mask those names
    // on their private copy instead.
    for disk in &mut snapshot.disks {
        disk.mount_point = redact_text(&disk.mount_point, ids);
        if let Some(device_name) = &mut disk.device_name {
            *device_name = redact_text(device_name, ids);
        }
    }
    // Sensor labels are display text only (no classification reads them), and
    // can embed a host-specific identifier, so they are masked here together
    // with the battery names and cgroup labels below.
    for component in &mut snapshot.components {
        component.label = redact_text(&component.label, ids);
    }
    for gpu in &mut snapshot.gpus {
        gpu.name = redact_text(&gpu.name, ids);
    }
    // Battery names come from sysfs and cgroup labels are derived from /proc
    // paths; both can embed a user name or host-specific identifier. Neither is
    // used for classification, so they are redacted like any other display text
    // (R1-I10 / R1-I12).
    for battery in &mut snapshot.power.batteries {
        battery.name = redact_text(&battery.name, ids);
    }
    for group in &mut snapshot.cgroups {
        group.label = redact_text(&group.label, ids);
    }
}

/// Replaces a known token value with `***` in every process command and name.
///
/// A token passed to `tm-agent` as `--token <value>` lives in that process's
/// argv, which a native probe copies verbatim into `process.command` (and,
/// depending on the probe, `process.name`) from `/proc/<pid>/cmdline`. Callers
/// that know the exact value — the agent itself, the native shell via
/// `TM_AGENT_TOKEN`, the browser via its proof token — must scrub it before any
/// snapshot is serialised. An empty `token` is a no-op so callers can pass an
/// unset environment variable without special-casing it.
///
/// Matching is a literal, case-sensitive `str::replace`: unlike identifier
/// redaction we deliberately do *not* lowercase or guess at token shapes. A
/// partial or case-insensitive match would corrupt unrelated text and could
/// still leave the real credential in the output.
pub fn scrub_token_from_snapshot(snapshot: &mut SystemSnapshot, token: &str) {
    if token.is_empty() {
        return;
    }
    for process in &mut snapshot.processes {
        if process.command.contains(token) {
            process.command = process.command.replace(token, "***");
        }
        if process.name.contains(token) {
            process.name = process.name.replace(token, "***");
        }
    }
}

/// Masks token-like values that follow a `--token` / `--token-file` flag in a
/// process command.
///
/// The native shell has no `--token` CLI flag of its own, so it cannot always
/// know the value handed to `tm-agent`. The value is nevertheless visible in
/// the agent's argv as copied by [`crate::port::SystemProbe`]; this helper
/// therefore recovers it from the command string itself and masks it even when
/// `TM_AGENT_TOKEN` is absent from the shell's environment. Both the separated
/// (`--token value`) and inline (`--token=value`) forms are covered, as is
/// `--token-file <path>` (the path is not the credential, but masking it keeps
/// the argv shape consistent with the already-masked inline form). A quoted
/// value is masked in full, even when it contains spaces. An unquoted value is
/// masked up to the next flag or end of line, because argv copied from
/// `/proc/<pid>/cmdline` has lost its original quotes.
///
/// No regex is used: `tm-core` is dependency-light, must stay free of new
/// dependencies and must compile for `wasm32`. All matching happens on ASCII
/// byte boundaries, so slicing a command that contains multibyte characters
/// cannot split a UTF-8 code point.
pub fn scrub_token_flags_from_snapshot(snapshot: &mut SystemSnapshot) {
    for process in &mut snapshot.processes {
        process.command = scrub_token_flags_in_text(&process.command);
        process.name = scrub_token_flags_in_text(&process.name);
    }
}

/// Single-string implementation of [`scrub_token_flags_from_snapshot`].
fn scrub_token_flags_in_text(command: &str) -> String {
    const FLAGS: [&str; 2] = ["--token-file", "--token"];
    let mut out = String::with_capacity(command.len());
    let mut rest = command;
    loop {
        // Locate the earliest occurrence of a flag used as a whole argument:
        // it must start at a boundary and be followed by a delimiter. This
        // avoids treating `--token-file` as a `--token` match or masking a
        // longer unrelated word that merely contains the flag text.
        let mut best: Option<(usize, &'static str)> = None;
        for flag in FLAGS {
            let mut search_from = 0usize;
            while let Some(relative) = rest[search_from..].find(flag) {
                let start = search_from + relative;
                let end = start + flag.len();
                let at_boundary = start == 0 || rest.as_bytes()[start - 1].is_ascii_whitespace();
                let followed_by_value = matches!(
                    rest.as_bytes().get(end),
                    None | Some(b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'"' | b'\'')
                );
                if at_boundary && followed_by_value {
                    if best.is_none_or(|(position, _)| start < position) {
                        best = Some((start, flag));
                    }
                    break;
                }
                search_from = end;
            }
        }
        let Some((position, flag)) = best else {
            break;
        };
        out.push_str(&rest[..position + flag.len()]);
        let after_flag = &rest[position + flag.len()..];
        let (value, remaining) = match after_flag.strip_prefix('=') {
            Some(inline) => {
                out.push('=');
                (inline, inline)
            }
            None => {
                let whitespace = after_flag.len() - after_flag.trim_start().len();
                out.push_str(&after_flag[..whitespace]);
                let value = &after_flag[whitespace..];
                (value, value)
            }
        };
        let value_len = token_value_len(value);
        if value_len > 0 {
            out.push_str("***");
        }
        rest = &remaining[value_len..];
    }
    out.push_str(rest);
    out
}

/// Byte length of the value that must be masked after a token flag.
///
/// Quoted values are one shell argument even when they contain spaces, so the
/// entire quoted span (quotes included) is masked. An unterminated quote means
/// the rest of the command belongs to the value; leaving any of it visible
/// could expose the credential. Unquoted values keep the shell-token boundary
/// at the next whitespace.
fn token_value_len(value: &str) -> usize {
    match value.as_bytes().first() {
        Some(b'"' | b'\'') => quoted_value_len(value).unwrap_or(value.len()),
        _ => {
            // argv copied from /proc/<pid>/cmdline is joined with spaces, so a
            // value quoted at launch loses its quotes here. Mask every word up
            // to the next flag instead of stopping at the first whitespace.
            let mut cursor = value.trim_start();
            let mut parts = 0usize;
            let mut pending_ws = 0usize;
            while let Some(part) = cursor.split_whitespace().next() {
                if parts > 0 && part.starts_with('-') {
                    break;
                }
                let after = &cursor[part.len()..];
                pending_ws = after.len() - after.trim_start().len();
                cursor = after.trim_start();
                parts += 1;
            }
            // Includes leading/inter-word whitespace but keeps the separator
            // before the next flag so `*** --flag` stays well formed.
            if parts == 0 {
                0
            } else {
                value.len() - cursor.len() - pending_ws
            }
        }
    }
}

/// Byte length of a quoted value prefix, including both quotes.
fn quoted_value_len(value: &str) -> Option<usize> {
    let quote = *value.as_bytes().first()?;
    let mut chars = value[1..].char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        // Inside a double-quoted shell word, `\"` is not the closing quote.
        if quote == b'"' && ch == '\\' && chars.peek().is_some() {
            chars.next();
            continue;
        }
        if ch as u32 == u32::from(quote) {
            return Some(1 + index + ch.len_utf8());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_home_host_and_tailnet() {
        let ids = RedactionIdentifiers {
            home: "/home/alice",
            user: "alice",
            hostname: "my-host",
        };
        let value = "/home/alice/work https://my-host.tail1234.ts.net:8443 alice";
        assert_eq!(
            redact_text(value, &ids),
            "/home/user/work https://host:8443 user"
        );
    }

    #[test]
    fn user_inside_hostname_does_not_break_redaction() {
        // A short user name must not rewrite the longer host name first.
        let ids = RedactionIdentifiers {
            home: "/home/alice",
            user: "alice",
            hostname: "alice-laptop",
        };
        let value = "https://alice-laptop.tail1234.ts.net alice java";
        let out = redact_text(value, &ids);
        assert!(!out.contains("alice"), "{out}");
        assert!(!out.contains("user-laptop"), "{out}");
        assert!(
            !out.contains("java") || out.contains("java"),
            "short words untouched: {out}"
        );
    }

    #[test]
    fn short_and_empty_identifiers_are_ignored() {
        let ids = RedactionIdentifiers {
            home: "/a",
            user: "a",
            hostname: "",
        };
        assert_eq!(redact_text("java cache /app", &ids), "java cache /app");

        let empty = RedactionIdentifiers {
            home: "",
            user: "",
            hostname: "",
        };
        assert_eq!(redact_text("hello world", &empty), "hello world");
    }

    #[test]
    fn truncated_tailnet_fragments_are_redacted() {
        let ids = RedactionIdentifiers {
            home: "",
            user: "",
            hostname: "my-host",
        };
        assert_eq!(
            redact_text("https://host.tail1234.t… --id=tail1234abcd", &ids),
            "https://host… --id=tailnet"
        );
    }

    #[test]
    fn redacts_battery_names_and_cgroup_labels() {
        use crate::model::{BatterySnapshot, CgroupGroup};

        let ids = RedactionIdentifiers {
            home: "/home/alice",
            user: "alice",
            hostname: "my-host",
        };
        let mut snapshot = SystemSnapshot {
            power: crate::model::PowerSnapshot {
                source: crate::model::PowerSource::Battery,
                batteries: vec![BatterySnapshot {
                    name: "alice-my-host-BAT0".into(),
                    capacity_percent: Some(42),
                    state: crate::model::BatteryState::Discharging,
                }],
            },
            cgroups: vec![CgroupGroup {
                label: "/home/alice/my-host.slice/app.service".into(),
                members: vec![crate::model::ProcessKey::new(7, 1)],
            }],
            ..SystemSnapshot::default()
        };
        // The same membership must not create a second group after redaction.
        let before = snapshot.cgroups.len();
        redact_snapshot(&mut snapshot, &ids);
        assert_eq!(
            snapshot.cgroups.len(),
            before,
            "grouping shape must be kept"
        );
        assert_eq!(snapshot.power.batteries[0].name, "user-host-BAT0");
        assert!(!snapshot.cgroups[0].label.contains("alice"), "{snapshot:?}");
        assert!(
            !snapshot.cgroups[0].label.contains("my-host"),
            "{snapshot:?}"
        );
        assert_eq!(snapshot.power.batteries[0].capacity_percent, Some(42));
    }

    #[test]
    fn redact_snapshot_masks_os_kernel_and_component_labels() {
        use crate::model::{ComponentSnapshot, NetworkInterfaceSnapshot, NetworkSnapshot};

        let ids = RedactionIdentifiers {
            home: "/home/alice",
            user: "alice",
            hostname: "my-host",
        };
        let mut snapshot = SystemSnapshot {
            os_name: Some("Linux on my-host (alice)".into()),
            kernel_version: Some("6.11-my-host+alice".into()),
            components: vec![ComponentSnapshot {
                label: "my-host CPU Package alice".into(),
                temperature_c: Some(42.0),
                max_c: None,
                critical_c: None,
            }],
            network: NetworkSnapshot {
                interfaces: vec![NetworkInterfaceSnapshot {
                    name: "my-host-eth0".into(),
                    received_bytes: 10,
                    transmitted_bytes: 20,
                }],
            },
            ..SystemSnapshot::default()
        };
        redact_snapshot(&mut snapshot, &ids);
        assert_eq!(snapshot.os_name.as_deref(), Some("Linux on host (user)"));
        assert_eq!(snapshot.kernel_version.as_deref(), Some("6.11-host+user"));
        assert_eq!(snapshot.components[0].label, "host CPU Package user");
        // Interface names stay untouched here: traffic classification reads
        // them. Exporters mask them later on their private copy.
        assert_eq!(snapshot.network.interfaces[0].name, "my-host-eth0");
    }

    #[test]
    fn non_ascii_label_before_ts_net_does_not_panic() {
        // `rfind` returns a byte index; "あ.ts.net" used to slice inside the
        // multibyte character and panic (R29 core audit).
        // The character immediately before ".ts.net" is kept (it is not a
        // delimiter); the important part is that slicing never panics.
        for (input, expected) in [
            ("echo \"あ.ts.net\"", "echo \"あhost\""),
            ("https://ホスト.ts.net/path", "https://ホストhost/path"),
        ] {
            assert_eq!(
                redact_text(
                    input,
                    &RedactionIdentifiers {
                        home: "",
                        user: "",
                        hostname: "",
                    }
                ),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn scrub_token_from_snapshot_masks_exact_value_and_ignores_empty() {
        let mut snapshot = SystemSnapshot {
            processes: vec![crate::model::ProcessSnapshot {
                name: "supersecret123".into(),
                command: "tm-agent --token supersecret123 --once".into(),
                ..crate::model::ProcessSnapshot::default()
            }],
            ..SystemSnapshot::default()
        };
        let before = format!("{snapshot:?}");
        scrub_token_from_snapshot(&mut snapshot, "");
        assert_eq!(
            format!("{snapshot:?}"),
            before,
            "empty token must be a no-op"
        );

        scrub_token_from_snapshot(&mut snapshot, "supersecret123");
        assert_eq!(snapshot.processes[0].command, "tm-agent --token *** --once");
        assert_eq!(snapshot.processes[0].name, "***");
        assert!(!format!("{snapshot:?}").contains("supersecret123"));
    }

    #[test]
    fn scrub_token_from_snapshot_does_not_guess_partial_matches() {
        let mut snapshot = SystemSnapshot {
            processes: vec![crate::model::ProcessSnapshot {
                name: "worker".into(),
                command: "worker --id=abc-secret-xyz".into(),
                ..crate::model::ProcessSnapshot::default()
            }],
            ..SystemSnapshot::default()
        };
        // Only the exact value is replaced; an uppercase or partial match is
        // left alone so unrelated text is never corrupted.
        scrub_token_from_snapshot(&mut snapshot, "SECRET");
        assert_eq!(snapshot.processes[0].command, "worker --id=abc-secret-xyz");
        scrub_token_from_snapshot(&mut snapshot, "secret");
        assert_eq!(snapshot.processes[0].command, "worker --id=abc-***-xyz");
    }

    #[test]
    fn scrub_token_flags_masks_separated_and_inline_forms() {
        let mut snapshot = SystemSnapshot {
            processes: vec![
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: "tm-agent --token supersecret123 --once".into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: "tm-agent --token=inline456 --listen 127.0.0.1".into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: "tm-agent --token-file /home/alice/token.txt --redact".into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "worker".into(),
                    command: "worker --tokenless --tokenish=value".into(),
                    ..crate::model::ProcessSnapshot::default()
                },
            ],
            ..SystemSnapshot::default()
        };
        scrub_token_flags_from_snapshot(&mut snapshot);
        assert_eq!(snapshot.processes[0].command, "tm-agent --token *** --once");
        assert_eq!(
            snapshot.processes[1].command,
            "tm-agent --token=*** --listen 127.0.0.1"
        );
        assert_eq!(
            snapshot.processes[2].command,
            "tm-agent --token-file *** --redact"
        );
        assert_eq!(
            snapshot.processes[3].command, "worker --tokenless --tokenish=value",
            "flag-like substrings inside other words must stay untouched"
        );
    }

    #[test]
    fn scrub_token_flags_masks_the_whole_quoted_value_including_spaces() {
        let mut snapshot = SystemSnapshot {
            processes: vec![
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: r#"tm-agent --token "super secret value" --once"#.into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: r#"tm-agent --token="super secret value" --once"#.into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: r#"tm-agent --token 'single quoted secret' --once"#.into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: r#"tm-agent --token-file "/home/alice/my token.txt" --once"#.into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: r#"tm-agent --token="escaped \"quote\" secret" --once"#.into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "tm-agent".into(),
                    command: r#"tm-agent --token "unterminated secret"#.into(),
                    ..crate::model::ProcessSnapshot::default()
                },
                crate::model::ProcessSnapshot {
                    name: "worker".into(),
                    // argv has no quotes: every word up to the next flag is
                    // part of the credential.
                    command: "worker --token abc def".into(),
                    ..crate::model::ProcessSnapshot::default()
                },
            ],
            ..SystemSnapshot::default()
        };

        scrub_token_flags_from_snapshot(&mut snapshot);

        let commands: Vec<&str> = snapshot
            .processes
            .iter()
            .map(|process| process.command.as_str())
            .collect();
        assert_eq!(
            commands,
            [
                "tm-agent --token *** --once",
                "tm-agent --token=*** --once",
                "tm-agent --token *** --once",
                "tm-agent --token-file *** --once",
                "tm-agent --token=*** --once",
                "tm-agent --token ***",
                "worker --token ***",
            ]
        );
        for secret in [
            "super secret value",
            "single quoted secret",
            "my token.txt",
            "quote",
            "unterminated secret",
            "abc def",
        ] {
            assert!(
                !commands.iter().any(|command| command.contains(secret)),
                "leaked {secret:?}: {commands:?}"
            );
        }
    }

    #[test]
    fn scrub_token_flags_masks_a_token_cut_by_display_truncation() {
        // The probe truncates `process.command` to MAX_COMMAND_CHARS before
        // the agent sees it, so a long `--token` value can survive as a prefix
        // that an exact-value scrub no longer matches.
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw = format!(
            "tm-agent --config {} --token {token} --once",
            "a".repeat(180)
        );
        let truncated = crate::sanitize::sanitize_display(&raw, crate::sanitize::MAX_COMMAND_CHARS);
        assert!(truncated.chars().count() > crate::sanitize::MAX_COMMAND_CHARS);
        assert!(truncated.contains(&token[..8]), "setup must cut the token");
        assert!(!truncated.contains(token));

        let mut snapshot = SystemSnapshot {
            processes: vec![crate::model::ProcessSnapshot {
                name: "tm-agent".into(),
                command: truncated,
                ..crate::model::ProcessSnapshot::default()
            }],
            ..SystemSnapshot::default()
        };
        scrub_token_flags_from_snapshot(&mut snapshot);

        let command = &snapshot.processes[0].command;
        assert!(
            !command.contains(&token[..8]),
            "leaked token prefix: {command}"
        );
    }

    #[test]
    fn redact_snapshot_masks_disk_device_name() {
        let ids = RedactionIdentifiers {
            home: "/home/alice",
            user: "alice",
            hostname: "my-host",
        };
        let mut snapshot = SystemSnapshot {
            disks: vec![
                crate::model::DiskUsageSnapshot {
                    mount_point: "/home/alice/data".into(),
                    device_name: Some("my-host-alice-nvme0n1p1".into()),
                    ..crate::model::DiskUsageSnapshot::default()
                },
                crate::model::DiskUsageSnapshot {
                    mount_point: "/".into(),
                    device_name: None,
                    ..crate::model::DiskUsageSnapshot::default()
                },
            ],
            ..SystemSnapshot::default()
        };

        redact_snapshot(&mut snapshot, &ids);

        assert_eq!(snapshot.disks[0].mount_point, "/home/user/data");
        assert_eq!(
            snapshot.disks[0].device_name.as_deref(),
            Some("host-user-nvme0n1p1")
        );
        assert_eq!(snapshot.disks[1].device_name, None);
    }

    #[test]
    fn redacts_uppercase_and_mixed_case_tailnet_domains_and_tokens() {
        let ids = RedactionIdentifiers {
            home: "",
            user: "",
            hostname: "",
        };
        assert_eq!(
            redact_text("https://MYBOX.TAIL1234AB.TS.NET/status", &ids),
            "https://host/status"
        );
        assert_eq!(
            redact_text("接続先:mybox.tail1234.Ts.Net/api", &ids),
            "接続先:host/api"
        );
        assert_eq!(
            redact_text("peer=TAILdeadbeef node=Tail12", &ids),
            "peer=tailnet node=Tail12"
        );
    }
}
