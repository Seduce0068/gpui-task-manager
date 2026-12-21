//! Read-only loopback snapshot agent.
//!
//! The browser shell cannot read `/proc`, so the native side runs this small
//! HTTP server on loopback and the wasm UI fetches snapshots from it.
//!
//! # Security posture
//!
//! - binds to a loopback address only (validated before `bind`),
//! - every snapshot request must present a bearer token (header only; a token
//!   in the query string is deliberately rejected),
//! - the API is **read-only**: there is no endpoint that signals a process,
//! - one request per connection, 1 s read / 5 s write timeouts, 8 KiB request head,
//! - connections are handled concurrently (up to 8) so an idle peer cannot stall
//!   the whole agent,
//! - `/api/v1/stream` streams snapshots as server-sent events on a long-lived
//!   connection, with its own two-slot cap so streaming clients cannot starve
//!   ordinary snapshot polls (R1-I14),
//! - CORS is limited to `http://127.0.0.1:<port>` / `http://localhost:<port>`.
//!
//! `--demo` serves deterministic data for UI development; `--once` prints one
//! snapshot as JSON and exits, which is handy for smoke tests.

#![forbid(unsafe_code)]

mod args;
mod auth;
mod http;
mod logging;
mod server;
mod snapshot;
mod stream;
mod telemetry;
mod token_file;

use std::net::TcpListener;
use std::sync::atomic::Ordering;

use serde_json::json;
use tm_core::demo::DemoProbe;
use tm_core::port::SystemProbe;
use tm_platform::NativeProbe;

use logging::{emit, threshold_rank, LOG_THRESHOLD};
use server::serve;
use snapshot::{
    apply_process_limit, redact_snapshot, SnapshotEnvelope, DEFAULT_PROCESS_LIMIT, WARMUP_INTERVAL,
};
use telemetry::{AgentError, ExitCategory, Level};
use token_file::read_token_file;

fn main() {
    match run() {
        Ok(()) => emit(
            Level::Info,
            "agent.exit",
            json!({ "exit_code": 0, "category": ExitCategory::Success.as_str() }),
        ),
        Err(error) => {
            // Structured first (machine-readable), then the unchanged human line.
            emit(
                Level::Error,
                "agent.exit",
                json!({
                    "exit_code": error.code(),
                    "category": error.category().as_str(),
                    "error": error.message(),
                }),
            );
            eprintln!("tm-agent: {}", error.message());
            std::process::exit(error.code());
        }
    }
}

/// Runs the agent and returns a categorised error on failure.
///
/// Error categories map to stable exit codes (see [`ExitCategory`]); the legacy
/// human-readable message is preserved verbatim on stderr.
fn run() -> Result<(), AgentError> {
    let config = args::parse(std::env::args().skip(1))
        .map_err(|message| AgentError::new(ExitCategory::Usage, message))?;
    LOG_THRESHOLD.store(threshold_rank(config.log_level), Ordering::Relaxed);
    if config.version {
        // Same one-line shape as `gpui-task-manager --version`; stdout only.
        println!("tm-agent {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if config.help {
        print!("{}", args::USAGE);
        return Ok(());
    }

    // Validate mutually exclusive token sources before any mode-specific early
    // return (`--once`) or backend work, so the usage contract is identical for
    // serving and one-shot invocations.
    if config.token.is_some() && config.token_file.is_some() {
        return Err(AgentError::new(
            ExitCategory::Usage,
            "--token と --token-file は同時に指定できません",
        ));
    }

    let mut probe =
        build_probe(&config).map_err(|message| AgentError::new(ExitCategory::Probe, message))?;

    // Warn about argv exposure before the `--once` early return so operators
    // running a one-shot snapshot with `--token` see the same warning.
    if config.token.is_some() {
        eprintln!(
            "tm-agent: 警告: --token の値は /proc/<pid>/cmdline から同一ユーザーに読まれ得ます。常用時は --token-file か TM_AGENT_TOKEN を使ってください。"
        );
    }

    if config.once {
        return print_once(
            probe.as_mut(),
            config.redact,
            config.token.as_deref().map(str::trim).unwrap_or(""),
        )
        .map_err(|message| AgentError::new(ExitCategory::Probe, message));
    }

    let token = match (config.token, config.token_file.as_deref()) {
        (Some(_), Some(_)) => {
            return Err(AgentError::new(
                ExitCategory::Usage,
                "--token と --token-file は同時に指定できません",
            ));
        }
        (Some(token), None) => {
            // The argv warning was already emitted above (also for --once).
            // `request_token` trims the presented value, so store the trimmed
            // token for every source (the file path already does this).
            token.trim().to_string()
        }
        (None, Some(path)) => {
            read_token_file(path).map_err(|message| AgentError::new(ExitCategory::Auth, message))?
        }
        (None, None) => match std::env::var("TM_AGENT_TOKEN") {
            Ok(token) if !token.trim().is_empty() => token.trim().to_string(),
            _ => {
                let token = auth::generate_token()
                    .map_err(|message| AgentError::new(ExitCategory::Auth, message))?;
                // The operator needs the token to talk to the agent; this is the
                // only place it is written to the log.
                eprintln!("tm-agent: 認証トークン (生成): {token}");
                token
            }
        },
    };

    let listener = TcpListener::bind(config.listen).map_err(|err| {
        AgentError::new(
            ExitCategory::Network,
            format!("{} を bind できません: {err}", config.listen),
        )
    })?;
    let local = listener.local_addr().map_err(|err| {
        AgentError::new(
            ExitCategory::Network,
            format!("待ち受けアドレスを取得できません: {err}"),
        )
    })?;
    eprintln!(
        "tm-agent: http://{local} で待ち受けます (読み取り専用, demo={}, schema_version={})",
        config.demo,
        tm_core::WIRE_SCHEMA_VERSION
    );
    emit(
        Level::Info,
        "agent.listening",
        json!({
            "address": local.to_string(),
            "demo": config.demo,
            "redact": config.redact,
            "schema_version": tm_core::WIRE_SCHEMA_VERSION,
        }),
    );
    // `serve` still returns `Result<(), String>`; `From<String>` maps it to
    // the historical Internal category / exit code 1.
    serve(&listener, probe, &token, config.redact, !config.demo).map_err(AgentError::from)
}

/// Builds the probe selected by the command line.
fn build_probe(config: &args::Config) -> Result<Box<dyn SystemProbe>, String> {
    if config.demo {
        Ok(Box::new(DemoProbe::new()))
    } else {
        NativeProbe::new()
            .map(|probe| Box::new(probe) as Box<dyn SystemProbe>)
            .map_err(|err| err.to_string())
    }
}

/// Implements `--once`: one snapshot as JSON on stdout, then exit.
fn print_once(probe: &mut dyn SystemProbe, redact: bool, token: &str) -> Result<(), String> {
    // CPU percentages are deltas to the previous sample, so the first sample
    // is a warm-up and is not printed.
    probe.sample().map_err(|err| err.to_string())?;
    std::thread::sleep(WARMUP_INTERVAL);
    let mut snapshot = probe.sample().map_err(|err| err.to_string())?;
    if redact {
        redact_snapshot(&mut snapshot, token);
    } else {
        // `--once --token <secret>` without `--redact` still publishes stdout
        // JSON. The token lives in this process's argv, which the probe copies
        // into `process.command`/`process.name`; scrub it unconditionally.
        tm_core::redact::scrub_token_from_snapshot(&mut snapshot, token);
    }
    let total = apply_process_limit(&mut snapshot, DEFAULT_PROCESS_LIMIT);
    let envelope = SnapshotEnvelope {
        schema_version: tm_core::WIRE_SCHEMA_VERSION,
        total_process_count: total,
        snapshot: &snapshot,
    };
    let json = serde_json::to_string(&envelope)
        .map_err(|err| format!("JSON への変換に失敗しました: {err}"))?;
    println!("{json}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn once_mode_serialises_a_demo_snapshot() {
        let mut probe = DemoProbe::new();
        let snapshot = probe.sample().expect("demo sample");
        let envelope = SnapshotEnvelope {
            schema_version: tm_core::WIRE_SCHEMA_VERSION,
            total_process_count: snapshot.processes.len(),
            snapshot: &snapshot,
        };
        let json = serde_json::to_vec(&envelope).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_slice(&json).expect("parse");
        assert_eq!(parsed["schema_version"], 1);
        assert!(parsed["snapshot"]["processes"].is_array());
    }

    #[test]
    fn exclusive_token_sources_are_validated_before_once_early_return() {
        let production = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production section");
        let validation = production
            .find("config.token.is_some() && config.token_file.is_some()")
            .expect("token source validation");
        let once = production.find("if config.once").expect("once branch");
        assert!(
            validation < once,
            "--token/--token-file exclusivity must be checked before --once"
        );
    }
}
