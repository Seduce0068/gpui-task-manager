use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use tm_core::model::SystemSnapshot;
use tm_core::port::SystemProbe;

use crate::auth;
use crate::http;
use crate::logging::emit;
use crate::telemetry::{Level, Metrics};

/// Number of processes returned when the client does not ask for a limit.
///
/// A desktop can easily run 3,000+ processes; sending all of them once per
/// second would produce multi-megabyte responses in the browser. The UI only
/// renders a table page, so the agent truncates by default and reports the
/// full count alongside the list.
pub(crate) const DEFAULT_PROCESS_LIMIT: usize = 500;

/// Delay between the discarded warm-up sample and the first published sample.
/// Must exceed sysinfo's `MINIMUM_CPU_UPDATE_INTERVAL` (~200 ms).
pub(crate) const WARMUP_INTERVAL: Duration = Duration::from_millis(250);

/// Hard upper bound for `?limit=` (a larger value is clamped, not rejected).
pub(crate) const MAX_PROCESS_LIMIT: usize = 2000;

/// Wire envelope returned by `/api/v1/snapshot` and by `--once`.
#[derive(Serialize)]
pub(crate) struct SnapshotEnvelope<'a> {
    pub(crate) schema_version: u32,
    /// Number of processes in the machine, before `?limit=` truncation.
    pub(crate) total_process_count: usize,
    pub(crate) snapshot: &'a SystemSnapshot,
}

/// Wire body returned by `/healthz`.
#[derive(Serialize)]
pub(crate) struct HealthBody {
    ok: bool,
    pub(crate) schema_version: u32,
}

/// Wire body returned for error responses.
#[derive(Serialize)]
pub(crate) struct ErrorBody<'a> {
    error: &'a str,
}

/// Answers a CORS preflight request.
///
/// Preflights carry no credentials, so they are answered without a token; the
/// actual `GET` still needs one.
pub(crate) fn preflight_response(request: &http::Request) -> http::Response {
    let Some(origin) = request.header("origin") else {
        return http::Response::json(403, "Forbidden", error_body("Origin ヘッダが必要です"));
    };
    if !http::is_allowed_origin(origin) {
        return http::Response::json(403, "Forbidden", error_body("許可されていない Origin です"));
    }
    let mut response = http::Response::empty(204, "No Content");
    response.extra_headers.push((
        "Access-Control-Allow-Methods".to_string(),
        "GET, OPTIONS".to_string(),
    ));
    response.extra_headers.push((
        "Access-Control-Allow-Headers".to_string(),
        "Authorization, Content-Type".to_string(),
    ));
    response
        .extra_headers
        .push(("Access-Control-Max-Age".to_string(), "600".to_string()));
    response
}

/// `405` for every non-GET, non-OPTIONS method, on ordinary and stream
/// endpoints alike.
pub(crate) fn method_not_allowed_response() -> http::Response {
    let mut response = http::Response::json(
        405,
        "Method Not Allowed",
        error_body("このエージェントは GET のみ対応しています"),
    );
    response
        .extra_headers
        .push(("Allow".to_string(), "GET, OPTIONS".to_string()));
    response
}

/// `/healthz`: liveness only, no machine data, no token.
pub(crate) fn health_response() -> http::Response {
    json_response(
        200,
        "OK",
        &HealthBody {
            ok: true,
            schema_version: tm_core::WIRE_SCHEMA_VERSION,
        },
    )
}

/// `/metrics`: process-local counters/gauges in Prometheus text format.
///
/// Deliberately public like `/healthz` (loopback-only listener, no machine
/// data). It does not replace or alter any existing endpoint.
pub(crate) fn metrics_response(metrics: &Metrics, active: &AtomicUsize) -> http::Response {
    let body = metrics.render_prometheus(active.load(Ordering::Acquire));
    let mut response = http::Response::json(200, "OK", body);
    response.content_type = "text/plain; version=0.0.4; charset=utf-8";
    response
}

/// `/api/v1/snapshot`: authenticated, read-only snapshot.
pub(crate) fn snapshot_response(
    request: &http::Request,
    probe: &mut dyn SystemProbe,
    token: &str,
    redact: bool,
    warmed_up: &AtomicBool,
) -> http::Response {
    let Some(supplied) = auth::request_token(request) else {
        // Never log the supplied value; only the fact that it was absent.
        emit(
            Level::Warn,
            "auth.denied",
            json!({ "reason": "missing_token", "path": request.path }),
        );
        return unauthorized_response();
    };
    if !auth::constant_time_eq(token, &supplied) {
        emit(
            Level::Warn,
            "auth.denied",
            json!({ "reason": "invalid_token", "path": request.path }),
        );
        return unauthorized_response();
    }

    let limit = match parse_process_limit(request.query.as_deref()) {
        Ok(limit) => limit,
        Err(message) => return http::Response::json(400, "Bad Request", error_body(&message)),
    };

    // CPU percentages are deltas; the first native sample is always 0.0, which
    // makes every process tie and turns `limit` into an arbitrary PID subset
    // instead of the busiest processes. Consume one discarded sample on the
    // first authenticated snapshot only. The probe mutex is held by the caller
    // (`route`), so concurrent connections cannot race this check.
    if !warmed_up.load(Ordering::Acquire) {
        if let Err(err) = probe.sample() {
            eprintln!("tm-agent: ウォームアップサンプルに失敗: {err}");
            emit(
                Level::Error,
                "probe.sample_failed",
                json!({ "phase": "warmup" }),
            );
            return json_response(
                500,
                "Internal Server Error",
                &ErrorBody {
                    error: "スナップショットを取得できませんでした",
                },
            );
        }
        std::thread::sleep(WARMUP_INTERVAL);
        warmed_up.store(true, Ordering::Release);
    }

    match probe.sample() {
        Ok(mut snapshot) => {
            if redact {
                redact_snapshot(&mut snapshot, token);
            } else {
                // Same argv echo as `--once`: a non-redacted HTTP snapshot
                // must not carry our own `--token` command line either.
                tm_core::redact::scrub_token_from_snapshot(&mut snapshot, token);
            }
            tm_core::redact::scrub_token_flags_from_snapshot(&mut snapshot);
            let total = apply_process_limit(&mut snapshot, limit);
            let envelope = SnapshotEnvelope {
                schema_version: tm_core::WIRE_SCHEMA_VERSION,
                total_process_count: total,
                snapshot: &snapshot,
            };
            json_response(200, "OK", &envelope)
        }
        Err(err) => {
            // Details go to the operator's log; the client gets a fixed string
            // so a future probe implementation cannot leak paths in the body.
            eprintln!("tm-agent: スナップショット取得に失敗: {err}");
            emit(
                Level::Error,
                "probe.sample_failed",
                json!({ "phase": "snapshot" }),
            );
            json_response(
                500,
                "Internal Server Error",
                &ErrorBody {
                    error: "スナップショットを取得できませんでした",
                },
            )
        }
    }
}

/// Process-lifetime cache of `HOME` and `USER`/`LOGNAME` for snapshot redaction.
///
/// Reading the environment once avoids repeated `std::env::var` lookups on
/// every redacted snapshot or SSE frame.
static REDACTION_ENV: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

fn resolve_redaction_env(lookup: impl Fn(&str) -> Option<String>) -> (String, String) {
    let home = lookup("HOME").unwrap_or_default();
    let user = lookup("USER")
        .filter(|value| !value.is_empty())
        .or_else(|| lookup("LOGNAME").filter(|value| !value.is_empty()))
        .unwrap_or_default();
    (home, user)
}

fn cached_redaction_env() -> &'static (String, String) {
    REDACTION_ENV.get_or_init(|| resolve_redaction_env(|key| std::env::var(key).ok()))
}

/// Removes local identifiers from a snapshot before it is serialised.
///
/// Used by `--redact` so screenshots and JSON evidence can be published without
/// exposing the host name, user names or home directory layout. The rules live
/// in `tm_core::redact` so the native shell (`--redact`) and this endpoint
/// cannot drift. Values are captured before redaction and owned as `String`s to
/// avoid borrowing a snapshot we are about to mutate.
pub(crate) fn redact_snapshot(snapshot: &mut tm_core::SystemSnapshot, token: &str) {
    let original_hostname = snapshot.hostname.clone().unwrap_or_default();
    let (home, user) = cached_redaction_env();
    let ids = tm_core::redact::RedactionIdentifiers {
        home,
        user,
        hostname: &original_hostname,
    };
    tm_core::redact::redact_snapshot(snapshot, &ids);
    // "Redacted" evidence must not leak the Bearer token either.
    tm_core::redact::scrub_token_from_snapshot(snapshot, token);
}

/// Parses `?limit=`: default [`DEFAULT_PROCESS_LIMIT`], clamped to
/// [`MAX_PROCESS_LIMIT`].
///
/// `limit=0` and non-numeric values are rejected instead of being silently
/// coerced, so a client bug shows up as `400` rather than as an empty table.
fn parse_process_limit(query: Option<&str>) -> Result<usize, String> {
    let Some(raw) = http::query_param(query, "limit") else {
        return Ok(DEFAULT_PROCESS_LIMIT);
    };
    let parsed = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("limit には 1 以上の整数を指定してください: {raw}"))?;
    if parsed == 0 {
        return Err("limit には 1 以上の整数を指定してください: 0".to_string());
    }
    Ok(usize::try_from(parsed)
        .unwrap_or(MAX_PROCESS_LIMIT)
        .min(MAX_PROCESS_LIMIT))
}

/// Sorts processes by CPU (descending) then PID, truncates to `limit`, and
/// returns the number of processes that existed before truncation.
pub(crate) fn apply_process_limit(snapshot: &mut SystemSnapshot, limit: usize) -> usize {
    let total = snapshot.processes.len();
    snapshot.processes.sort_by(|left, right| {
        // Sort by the displayed value: a negative/NaN CPU percentage renders as
        // 0.0% and must not jump ahead of real work when `limit` truncates.
        tm_core::normalise_percent(right.cpu_percent)
            .total_cmp(&tm_core::normalise_percent(left.cpu_percent))
            .then_with(|| left.key.pid.cmp(&right.key.pid))
    });
    snapshot.processes.truncate(limit);
    total
}

/// `401` with the standard bearer challenge.
pub(crate) fn unauthorized_response() -> http::Response {
    let mut response =
        http::Response::json(401, "Unauthorized", error_body("認証トークンが必要です"));
    response
        .extra_headers
        .push(("WWW-Authenticate".to_string(), "Bearer".to_string()));
    response
}

/// Serialises `value` as JSON, mapping serialisation failures to a `500`.
fn json_response<T: Serialize>(status: u16, reason: &'static str, value: &T) -> http::Response {
    match serde_json::to_vec(value) {
        Ok(body) => http::Response::json(status, reason, body),
        Err(err) => {
            eprintln!("tm-agent: JSON への変換に失敗: {err}");
            emit(
                Level::Error,
                "response.serialize_failed",
                json!({ "status": status }),
            );
            http::Response::json(
                500,
                "Internal Server Error",
                error_body("JSON への変換に失敗しました"),
            )
        }
    }
}

/// Builds an `{"error": "..."}` body.
pub(crate) fn error_body(message: &str) -> Vec<u8> {
    serde_json::to_vec(&ErrorBody { error: message })
        .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::{
        accept_and_spawn, join_demo_server, parse_body, send_request, TEST_JOIN_TIMEOUT, TEST_TOKEN,
    };
    use crate::server::{handle_connection, route, JoinTracker, SharedState};
    use std::net::TcpListener;
    use std::sync::Arc;
    use tm_core::demo::DemoProbe;

    struct FailingProbe;

    impl SystemProbe for FailingProbe {
        fn platform_info(&self) -> tm_core::PlatformInfo {
            tm_core::PlatformInfo::demo()
        }
        fn sample(&mut self) -> Result<tm_core::SystemSnapshot, tm_core::ProbeError> {
            Err(tm_core::ProbeError::Io(
                "SECRET-PATH /home/victim".to_string(),
            ))
        }
    }

    #[test]
    fn snapshot_error_body_does_not_echo_probe_details() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let mut probe = FailingProbe;
            let warm = AtomicBool::new(true); // the error path never warms up
            let metrics = Metrics::new();
            let active = AtomicUsize::new(0);
            let (mut stream, _) = listener.accept().expect("accept");
            handle_connection(&mut stream, &metrics, |request| {
                route(
                    request, &mut probe, TEST_TOKEN, false, &warm, &metrics, &active,
                )
            })
            .expect("handle connection");
        });
        let response = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        join_demo_server(handle);

        assert!(response.starts_with("HTTP/1.1 500 Internal Server Error"));
        assert!(!response.contains("SECRET-PATH"));
        assert!(!response.contains("/home/victim"));
        assert_eq!(
            parse_body(&response)["error"],
            "スナップショットを取得できませんでした"
        );
    }

    #[test]
    fn process_limit_defaults_and_clamps() {
        assert_eq!(
            parse_process_limit(None).expect("default limit"),
            DEFAULT_PROCESS_LIMIT
        );
        assert_eq!(
            parse_process_limit(Some("limit=10")).expect("explicit limit"),
            10
        );
        assert_eq!(
            parse_process_limit(Some("foo=1&limit=2000")).expect("max limit"),
            MAX_PROCESS_LIMIT
        );
        assert_eq!(
            parse_process_limit(Some("limit=99999")).expect("clamped limit"),
            MAX_PROCESS_LIMIT
        );
        assert!(parse_process_limit(Some("limit=0")).is_err());
        assert!(parse_process_limit(Some("limit=abc")).is_err());
        assert!(parse_process_limit(Some("limit=")).is_err());
        // A malformed percent escape decodes to None, which is treated the same
        // as an absent `limit` (default) rather than a rejection. Pin this so a
        // future parser change cannot silently alter the response size.
        assert_eq!(
            parse_process_limit(Some("limit=%zz")).expect("malformed escape -> default"),
            DEFAULT_PROCESS_LIMIT
        );
    }

    #[test]
    fn redaction_removes_host_user_and_home_paths() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/alice".to_string());
        let user = std::env::var("USER").unwrap_or_else(|_| "alice".to_string());
        let mut snapshot = tm_core::demo::demo_snapshot(0);
        snapshot.hostname = Some("my-host".to_string());
        snapshot.processes[0].user = Some(user.clone());
        snapshot.processes[0].command = format!(
            "{home}/private/app --issuer=https://my-host.tail1234.ts.net:8443 --host=my-host"
        );
        snapshot.disks[0].mount_point = format!("{home}/work/project");
        redact_snapshot(&mut snapshot, "");
        assert_eq!(snapshot.hostname.as_deref(), Some("host"));
        assert_eq!(snapshot.processes[0].user.as_deref(), Some("user"));
        assert!(!snapshot.processes[0].command.contains(&home));
        assert!(!snapshot.processes[0].command.contains(&user));
        assert!(!snapshot.processes[0].command.contains("my-host"));
        assert!(!snapshot.processes[0].command.contains("tail1234"));
        assert!(!snapshot.processes[0].command.contains(".ts.net"));
        assert_eq!(snapshot.disks[0].mount_point, "/home/user/work/project");
        // Truncated commands (240 chars) can lose the `.ts.net` suffix.
        snapshot.processes[0].command =
            "app --url=https://host.tail1234.t… --id=tail1234abcd".to_string();
        redact_snapshot(&mut snapshot, "");
        assert!(!snapshot.processes[0].command.contains("tail1234"));
        assert!(snapshot.processes[0].command.contains("host"));
    }

    #[test]
    fn process_limit_sorts_by_cpu_then_pid_and_reports_the_total() {
        let mut snapshot = tm_core::demo::demo_snapshot(0);
        let total = snapshot.processes.len();
        let returned = apply_process_limit(&mut snapshot, 5);

        assert_eq!(returned, total);
        assert_eq!(snapshot.processes.len(), 5);
        for window in snapshot.processes.windows(2) {
            let (left, right) = (&window[0], &window[1]);
            assert!(
                left.cpu_percent > right.cpu_percent
                    || (left.cpu_percent == right.cpu_percent && left.key.pid <= right.key.pid),
                "processes must be sorted by CPU desc then PID asc"
            );
        }
    }

    #[test]
    fn process_limit_treats_negative_cpu_as_zero_when_truncating() {
        let mut snapshot = tm_core::demo::demo_snapshot(0);
        snapshot.processes.truncate(3);
        snapshot.processes[0].cpu_percent = -5.0;
        snapshot.processes[1].cpu_percent = 0.0;
        snapshot.processes[2].cpu_percent = 30.0;

        // Truncate to one row: before normalising, the -5.0 row sorts first
        // (total_cmp) and would be kept instead of the real 30% process.
        apply_process_limit(&mut snapshot, 1);
        assert_eq!(snapshot.processes[0].cpu_percent, 30.0);
    }

    struct CountingProbe {
        inner: DemoProbe,
        calls: Arc<AtomicUsize>,
    }

    impl SystemProbe for CountingProbe {
        fn platform_info(&self) -> tm_core::PlatformInfo {
            self.inner.platform_info()
        }
        fn sample(&mut self) -> Result<tm_core::SystemSnapshot, tm_core::ProbeError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.inner.sample()
        }
    }

    #[test]
    fn first_authenticated_snapshot_consumes_one_warmup_sample() {
        let calls = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(SharedState::new(
            Box::new(CountingProbe {
                inner: DemoProbe::new(),
                calls: Arc::clone(&calls),
            }),
            TEST_TOKEN,
            false,
            true, // simulate a real probe needing warm-up
        ));
        // One accept per request, synchronously driven by the test so there is
        // no race between `send_request` and the listener accepting.
        let request = |raw: &str, state: &Arc<SharedState>| -> String {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
            let address = listener.local_addr().expect("local addr");
            let workers = JoinTracker::new();
            let server = std::thread::spawn({
                let state = Arc::clone(state);
                let workers = workers.clone();
                move || accept_and_spawn(&listener, &state, &workers)
            });
            let _ = address;
            let response = send_request(address, raw);
            join_demo_server(server);
            let outcome = workers.join_all(TEST_JOIN_TIMEOUT);
            assert!(
                !outcome.timed_out && outcome.panicked == 0,
                "connection worker did not exit cleanly: {outcome:?}"
            );
            assert_eq!(outcome.joined, 1);
            response
        };

        // Unauthorized, public health check and bad limit must NOT consume
        // warm-up. `/healthz` legitimately returns 200 without a token.
        let health = request("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", &state);
        assert!(health.starts_with("HTTP/1.1 200"));
        for raw in [
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET /api/v1/snapshot?limit=abc HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        ] {
            let response = request(raw, &state);
            assert!(
                !response.starts_with("HTTP/1.1 200"),
                "unexpected: {response}"
            );
        }
        assert_eq!(calls.load(Ordering::Acquire), 0);

        let auth = "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n";
        assert!(request(auth, &state).starts_with("HTTP/1.1 200"));
        assert_eq!(calls.load(Ordering::Acquire), 2); // discarded + published
        assert!(request(auth, &state).starts_with("HTTP/1.1 200"));
        assert_eq!(calls.load(Ordering::Acquire), 3); // one per later request
    }

    #[test]
    fn cached_redaction_env_returns_stable_reference() {
        let first = cached_redaction_env();
        let second = cached_redaction_env();
        assert!(std::ptr::eq(first, second));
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

        let fallback = resolve_redaction_env(|key| match key {
            "HOME" => Some("/home/bob".to_string()),
            "LOGNAME" => Some("bob".to_string()),
            _ => None,
        });
        assert_eq!(fallback, ("/home/bob".to_string(), "bob".to_string()));

        let empty_user_fallback = resolve_redaction_env(|key| match key {
            "HOME" => Some("/home/bob".to_string()),
            "USER" => Some(String::new()),
            "LOGNAME" => Some("bob".to_string()),
            _ => None,
        });
        assert_eq!(
            empty_user_fallback,
            ("/home/bob".to_string(), "bob".to_string())
        );

        let missing = resolve_redaction_env(|_| None);
        assert_eq!(missing, (String::new(), String::new()));
    }
}
