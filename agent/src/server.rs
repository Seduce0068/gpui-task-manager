use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::json;
use tm_core::port::SystemProbe;

use crate::http;
use crate::logging::emit;
use crate::snapshot::{
    error_body, health_response, method_not_allowed_response, metrics_response, preflight_response,
    snapshot_response,
};
use crate::stream::{handle_stream_connection, StreamBroadcaster, STREAM_INTERVAL, STREAM_PATH};
use crate::telemetry::{Level, Metrics, RequestTrace};

/// Health endpoint (no authentication, reveals nothing sensitive).
const HEALTH_PATH: &str = "/healthz";
/// Snapshot endpoint (bearer token required).
const SNAPSHOT_PATH: &str = "/api/v1/snapshot";
/// Metrics endpoint (no authentication; counters/gauges only, no machine data).
const METRICS_PATH: &str = "/metrics";

/// Maximum concurrent connections. The extra ones get an immediate 503 instead
/// of waiting behind idle peers; the agent is loopback-only, but an unbounded
/// thread-per-connection server would still be a local resource exhaustion vector.
pub(crate) const MAX_CONNECTIONS: usize = 8;

/// How long the accept loop waits for in-flight connection workers once it
/// stops accepting. A worker can hold a 1 s read timeout plus a ~250 ms probe
/// warm-up, so 2 s is enough for a well-behaved peer without blocking shutdown
/// forever (R2-X03).
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// `JoinHandle::join` has no deadline, so the tracker checks `is_finished`
/// between short sleeps to bound the wait without spawning a helper thread.
const JOIN_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// State shared by connection threads.
///
/// `SystemProbe` is `Send`, so one probe can be shared behind a mutex. Sampling
/// stays serial (a snapshot costs ~250 ms), but reading a request head no longer
/// blocks other connections: the lock is taken only while routing a full request.
pub(crate) struct SharedState {
    pub(crate) probe: Mutex<Box<dyn SystemProbe>>,
    pub(crate) token: String,
    pub(crate) redact: bool,
    pub(crate) active: AtomicUsize,
    /// `false` until the first real-probe snapshot has consumed a warm-up
    /// sample. Demo data starts ready (its ticks are deterministic).
    pub(crate) warmed_up: AtomicBool,
    /// Live SSE streams, capped separately from [`MAX_CONNECTIONS`].
    pub(crate) streams: AtomicUsize,
    /// Shared broadcast hub for `/api/v1/stream` subscribers.
    pub(crate) broadcaster: StreamBroadcaster,
    /// Interval between SSE producer ticks (overridable in tests).
    pub(crate) stream_interval: Duration,
    /// Request counters/gauges exposed read-only at [`METRICS_PATH`].
    pub(crate) metrics: Arc<Metrics>,
}

impl SharedState {
    pub(crate) fn new(
        probe: Box<dyn SystemProbe>,
        token: &str,
        redact: bool,
        needs_warmup: bool,
    ) -> Self {
        Self::with_stream_interval(probe, token, redact, needs_warmup, STREAM_INTERVAL)
    }

    pub(crate) fn with_stream_interval(
        probe: Box<dyn SystemProbe>,
        token: &str,
        redact: bool,
        needs_warmup: bool,
        stream_interval: Duration,
    ) -> Self {
        Self {
            probe: Mutex::new(probe),
            token: token.to_string(),
            redact,
            active: AtomicUsize::new(0),
            warmed_up: AtomicBool::new(!needs_warmup),
            streams: AtomicUsize::new(0),
            broadcaster: StreamBroadcaster::new(),
            stream_interval,
            metrics: Arc::new(Metrics::new()),
        }
    }
}

/// Outcome of [`JoinTracker::join_all`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct JoinOutcome {
    /// Workers that exited and were joined.
    pub(crate) joined: usize,
    /// Joined workers that unwound instead of returning normally.
    pub(crate) panicked: usize,
    /// Whether the deadline expired before every tracked worker was joined.
    pub(crate) timed_out: bool,
}

/// Tracks the `JoinHandle` of every spawned worker thread (R2-X03).
///
/// `spawn_connection` used to drop each handle, so shutdown could neither
/// observe nor wait for in-flight connections. Handles live behind a mutex
/// because the accept loop and the workers run on different threads. Handles
/// whose thread already exited are pruned on registration, keeping the vector
/// bounded during a long-running service.
#[derive(Clone)]
pub(crate) struct JoinTracker {
    handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl JoinTracker {
    pub(crate) fn new() -> Self {
        Self {
            handles: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Registers a worker handle, dropping handles whose thread already exited.
    fn track(&self, handle: JoinHandle<()>) {
        let mut handles = self.lock_handles();
        handles.retain(|candidate| !candidate.is_finished());
        handles.push(handle);
    }

    /// Number of handles still awaiting a join.
    fn tracked_count(&self) -> usize {
        self.lock_handles().len()
    }

    /// Joins every tracked worker, returning when they are all done or when
    /// `timeout` elapses. Workers still running on timeout stay tracked so a
    /// later call can retry; this method never waits longer than `timeout`.
    pub(crate) fn join_all(&self, timeout: Duration) -> JoinOutcome {
        let deadline = std::time::Instant::now() + timeout;
        let mut outcome = JoinOutcome::default();

        loop {
            let handles = std::mem::take(&mut *self.lock_handles());
            let mut pending = Vec::with_capacity(handles.len());
            for handle in handles {
                if handle.is_finished() {
                    if handle.join().is_err() {
                        outcome.panicked += 1;
                    }
                    outcome.joined += 1;
                } else {
                    pending.push(handle);
                }
            }
            {
                let mut live = self.lock_handles();
                // Preserve handles registered while we were joining.
                pending.append(&mut live);
                *live = pending;
            }

            if self.tracked_count() == 0 {
                return outcome;
            }
            if std::time::Instant::now() >= deadline {
                outcome.timed_out = true;
                return outcome;
            }
            std::thread::sleep(JOIN_POLL_INTERVAL);
        }
    }

    /// Locks the handle list, recovering it if a previous holder panicked.
    fn lock_handles(&self) -> std::sync::MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.handles.lock().unwrap_or_else(|err| err.into_inner())
    }
}

/// Accepts connections until the process is terminated.
///
/// One thread per connection. An idle peer waiting for the read timeout can no
/// longer stall `/healthz` or another snapshot (review item s1); the probe mutex
/// is held only during routing, not while reading the request head.
pub(crate) fn serve(
    listener: &TcpListener,
    probe: Box<dyn SystemProbe>,
    token: &str,
    redact: bool,
    needs_warmup: bool,
) -> Result<(), String> {
    let state = Arc::new(SharedState::new(probe, token, redact, needs_warmup));
    let workers = JoinTracker::new();
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                if let Err(err) = spawn_connection(Arc::clone(&state), stream, &workers) {
                    eprintln!("tm-agent: {err}");
                }
            }
            // A persistent accept error (e.g. EMFILE) would otherwise spin the
            // loop at full speed; pause briefly before retrying (R2X-FR1).
            Err(err) => {
                eprintln!("tm-agent: accept に失敗: {err}");
                emit(Level::Warn, "accept.failed", json!({}));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    // R2-X03: the accept loop has ended, so no new workers can appear. Reap the
    // in-flight ones with a deadline instead of dropping their handles. This
    // adds no telemetry events and leaves the CLI/error contract untouched.
    let outcome = workers.join_all(SHUTDOWN_JOIN_TIMEOUT);
    if outcome.timed_out || outcome.panicked > 0 {
        eprintln!(
            "tm-agent: 接続スレッドの終了を確認できませんでした (join={}, panic={}, 未完了={})",
            outcome.joined,
            outcome.panicked,
            workers.tracked_count()
        );
    }
    Ok(())
}

/// Decrements the live-connection counter on every exit path, including panic.
struct ActiveConnection(Arc<SharedState>);

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Handles one accepted connection, enforcing [`MAX_CONNECTIONS`].
///
/// The worker's `JoinHandle` is registered with `workers` (R2-X03); the 503
/// rejection path spawns no thread and therefore registers nothing.
fn spawn_connection(
    state: Arc<SharedState>,
    mut stream: TcpStream,
    workers: &JoinTracker,
) -> Result<(), String> {
    let previous = state.active.fetch_add(1, Ordering::AcqRel);
    if previous >= MAX_CONNECTIONS {
        // Drop guard returns the slot even if writing the rejection panics.
        let metrics = Arc::clone(&state.metrics);
        let _slot = ActiveConnection(state);
        let mut trace = RequestTrace::begin_unknown(&metrics);
        trace.finish(503);
        let response = http::Response::json(
            503,
            "Service Unavailable",
            error_body("同時接続数が上限に達しました"),
        );
        // The 503 path is written synchronously on the accept thread, bounded
        // by WRITE_TIMEOUT (5 s). In practice the ~240-byte response fits in
        // the loopback send buffer and returns immediately; a peer stopping
        // reads alone cannot stall the loop. Do NOT move this to a worker:
        // spawning a thread per rejected connection would defeat MAX_CONNECTIONS
        // and open a local resource-exhaustion vector.
        if let Err(err) = stream.set_write_timeout(Some(http::WRITE_TIMEOUT)) {
            eprintln!("tm-agent: 503 のタイムアウト設定に失敗: {err}");
        }
        if let Err(err) = http::write_response(&mut stream, &response) {
            eprintln!("tm-agent: 503 応答に失敗: {err}");
        }
        return Ok(());
    }

    let _slot = ActiveConnection(Arc::clone(&state));
    let worker_state = Arc::clone(&state);
    let worker = std::thread::Builder::new()
        .name("tm-agent-connection".to_string())
        .spawn(move || {
            // `_slot` is moved into the worker so the counter is released when the
            // worker exits — or unwinds after a panic — never on the accept thread.
            let _slot = _slot;
            let result = handle_connection_with_stream(&mut stream, &worker_state, |request| {
                // Rust の Mutex はパニックで poison する可能性があるが、プローブ側の
                // 致命的失敗でエージェント全体を止めないよう guard を回収して続行する。
                // 回収した場合はログに残し、無ログの fail-open にならないようにする。
                let mut guard = match worker_state.probe.lock() {
                    Ok(guard) => guard,
                    Err(err) => {
                        eprintln!(
                            "tm-agent: プローブの mutex が poison しました; 回収して続行します"
                        );
                        emit(
                            Level::Warn,
                            "probe.mutex_poisoned",
                            json!({ "recovered": true }),
                        );
                        err.into_inner()
                    }
                };
                route(
                    request,
                    guard.as_mut(),
                    &worker_state.token,
                    worker_state.redact,
                    &worker_state.warmed_up,
                    &worker_state.metrics,
                    &worker_state.active,
                )
            });
            if let Err(err) = result {
                eprintln!("tm-agent: 接続処理に失敗: {err}");
            }
        })
        .map_err(|err| {
            // Do NOT decrement `active` here: `std::thread` drops the spawn
            // closure (and thus `_slot`) when `Thread::new` fails, so the drop
            // guard already released the slot. A manual decrement would make it
            // wrap to usize::MAX and reject every later connection with 503.
            format!("接続スレッドを起動できません: {err}")
        })?;
    // Only a successfully spawned worker is tracked; on spawn failure the
    // builder already dropped the closure (and its connection-slot guard).
    workers.track(worker);
    Ok(())
}

/// Reads one request head and answers parse failures.
///
/// Returns `None` both for an empty connection and for a parse error whose
/// response has already been written. This is shared by the ordinary request
/// path and the SSE path so both keep the exact 400/408/431 contract. An
/// allowed `Origin` found in the raw head is reflected on those errors; an
/// unparseable or disallowed one is documented as opaque (no ACAO).
fn read_request_head(
    stream: &mut TcpStream,
    metrics: &Metrics,
) -> io::Result<Option<http::Request>> {
    match http::read_request_with_raw_head(stream) {
        Ok(Some(request)) => Ok(Some(request)),
        Ok(None) => Ok(None),
        Err((parse_error, raw_head)) => {
            let (status, reason, message) = match parse_error {
                http::ParseError::TooLarge => (
                    431,
                    "Request Header Fields Too Large",
                    "リクエストヘッダが大きすぎます",
                ),
                http::ParseError::Malformed => (400, "Bad Request", "リクエストを解釈できません"),
                http::ParseError::Timeout => (
                    408,
                    "Request Timeout",
                    "リクエストの送信がタイムアウトしました",
                ),
            };
            let mut trace = RequestTrace::begin_unknown(metrics);
            trace.finish(status);
            let mut response = http::Response::json(status, reason, error_body(message));
            // The head failed to parse, but an Origin may already have arrived.
            // Reflect it only when it passes the same validation as a successful
            // request; otherwise leave the response opaque by design (R2-I4).
            if let Some(origin) = http::allowed_origin_from_raw_head(&raw_head) {
                http::add_cors_headers(&mut response, &origin);
            }
            http::write_response(stream, &response)?;
            Ok(None)
        }
    }
}

/// Handles exactly one ordinary HTTP request on `stream`.
///
/// Retained for the socket regression tests; production connections enter
/// through [`handle_connection_with_stream`] so they can select the SSE path.
/// The caller supplies `route` so the shared probe is locked only after a
/// complete request head has been read. Every request gets a [`RequestTrace`]:
/// its `Drop` implementation guarantees even an early error return is recorded
/// in the structured log and metrics.
#[cfg(test)]
pub(crate) fn handle_connection(
    stream: &mut TcpStream,
    metrics: &Metrics,
    route: impl FnMut(&http::Request) -> http::Response,
) -> io::Result<()> {
    stream.set_read_timeout(Some(http::READ_TIMEOUT))?;
    stream.set_write_timeout(Some(http::WRITE_TIMEOUT))?;
    let Some(request) = read_request_head(stream, metrics)? else {
        return Ok(());
    };
    handle_request(stream, &request, metrics, route)
}

/// Dispatches a parsed request. SSE requests take the long-lived path; all
/// other paths keep the original single-response behaviour byte for byte.
pub(crate) fn handle_connection_with_stream(
    stream: &mut TcpStream,
    state: &Arc<SharedState>,
    route: impl FnMut(&http::Request) -> http::Response,
) -> io::Result<()> {
    stream.set_read_timeout(Some(http::READ_TIMEOUT))?;
    stream.set_write_timeout(Some(http::WRITE_TIMEOUT))?;
    let Some(request) = read_request_head(stream, &state.metrics)? else {
        return Ok(());
    };
    if request.path == STREAM_PATH {
        handle_stream_connection(stream, &request, state)
    } else {
        handle_request(stream, &request, &state.metrics, route)
    }
}

/// Writes one ordinary response after the shared Host/CORS checks.
fn handle_request(
    stream: &mut TcpStream,
    request: &http::Request,
    metrics: &Metrics,
    mut route: impl FnMut(&http::Request) -> http::Response,
) -> io::Result<()> {
    // Only `path` is traced. The raw target (with `?token=...`) and the
    // Authorization header must never reach a log line.
    let mut trace = RequestTrace::begin(metrics, &request.method, &request.path);

    // Compute the allowed Origin before any early return so error responses
    // (e.g. the Host check below) carry CORS headers too. Without this, the
    // browser UI gets an opaque CORS failure instead of the 403 body.
    let origin = request.header("origin").map(str::to_string);
    let allowed_origin = origin
        .as_deref()
        .filter(|origin| http::is_allowed_origin(origin));

    if let Some(host) = request.header("host") {
        if !http::is_allowed_host(host) {
            let mut response = http::Response::json(
                403,
                "Forbidden",
                error_body("Host ヘッダがループバックではありません"),
            );
            if let Some(origin) = allowed_origin {
                http::add_cors_headers(&mut response, origin);
            }
            trace.finish(response.status);
            return http::write_response(stream, &response);
        }
    }

    let mut response = route(request);
    trace.finish(response.status);
    if let Some(origin) = allowed_origin {
        http::add_cors_headers(&mut response, origin);
    }
    http::write_response(stream, &response)
}

/// Routes a parsed request to its handler.
pub(crate) fn route(
    request: &http::Request,
    probe: &mut dyn SystemProbe,
    token: &str,
    redact: bool,
    warmed_up: &AtomicBool,
    metrics: &Metrics,
    active: &AtomicUsize,
) -> http::Response {
    if request.method.eq_ignore_ascii_case("OPTIONS") {
        return preflight_response(request);
    }
    if !request.method.eq_ignore_ascii_case("GET") {
        return method_not_allowed_response();
    }

    match request.path.as_str() {
        HEALTH_PATH => health_response(),
        SNAPSHOT_PATH => snapshot_response(request, probe, token, redact, warmed_up),
        METRICS_PATH => metrics_response(metrics, active),
        _ => http::Response::json(
            404,
            "Not Found",
            error_body("エンドポイントが見つかりません"),
        ),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, SocketAddr};
    use std::time::Instant;
    use tm_core::demo::DemoProbe;

    pub(crate) const TEST_TOKEN: &str = "test-token";

    /// Bounded join for demo-server threads: a stuck server must fail its test
    /// instead of hanging the whole suite (R2-X03).
    pub(crate) const TEST_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

    /// Joins a test server thread through the same tracker as production
    /// workers, asserting that it stopped cleanly within [`TEST_JOIN_TIMEOUT`].
    pub(crate) fn join_demo_server(handle: JoinHandle<()>) {
        let tracker = JoinTracker::new();
        tracker.track(handle);
        let outcome = tracker.join_all(TEST_JOIN_TIMEOUT);
        assert!(
            !outcome.timed_out,
            "demo server did not exit within {TEST_JOIN_TIMEOUT:?}"
        );
        assert_eq!(outcome.panicked, 0, "demo server thread panicked");
        assert_eq!(outcome.joined, 1);
        assert_eq!(tracker.tracked_count(), 0);
    }

    /// Starts a demo-mode server that accepts exactly `connections` requests.
    fn spawn_demo_server(connections: usize) -> (SocketAddr, JoinHandle<()>) {
        spawn_demo_server_with_redaction(connections, false)
    }

    /// Same as [`spawn_demo_server`] with an explicit `--redact` setting.
    fn spawn_demo_server_with_redaction(
        connections: usize,
        redact: bool,
    ) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let mut probe = DemoProbe::new();
            let warm = AtomicBool::new(true); // demo data needs no warm-up
            let metrics = Metrics::new();
            let active = AtomicUsize::new(0);
            for _ in 0..connections {
                let (mut stream, _) = listener.accept().expect("accept");
                handle_connection(&mut stream, &metrics, |request| {
                    route(
                        request, &mut probe, TEST_TOKEN, redact, &warm, &metrics, &active,
                    )
                })
                .expect("handle connection");
            }
        });
        (address, handle)
    }

    /// Sends one raw request and returns the full raw response.
    pub(crate) fn send_request(address: SocketAddr, raw: &str) -> String {
        let mut stream = TcpStream::connect(address).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream.write_all(raw.as_bytes()).expect("write request");
        // The server may close the connection immediately after rejecting a
        // request (e.g. oversized headers), making half-close fail with
        // NotConnected/BrokenPipe on some platforms and schedules.
        let _ = stream.shutdown(Shutdown::Write);
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read response");
        response
    }

    pub(crate) fn parse_body(response: &str) -> serde_json::Value {
        let (_, body) = response
            .split_once("\r\n\r\n")
            .expect("response must contain a body separator");
        serde_json::from_str(body).expect("body must be JSON")
    }

    #[test]
    fn health_endpoint_is_public() {
        let (address, handle) = spawn_demo_server(1);
        let response = send_request(address, "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        join_demo_server(handle);

        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        let body = parse_body(&response);
        assert_eq!(body["ok"], true);
        assert_eq!(body["schema_version"], 1);
    }

    #[test]
    fn snapshot_requires_the_bearer_token() {
        let (address, handle) = spawn_demo_server(4);

        let unauthorized = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");
        assert!(unauthorized.contains("WWW-Authenticate: Bearer"));

        let wrong = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer nope\r\n\r\n",
        );
        assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");

        let authorized = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        assert!(authorized.starts_with("HTTP/1.1 200 OK"), "{authorized}");

        // Tokens in the query string are rejected: URLs leak through history,
        // Referer headers and screenshots.
        let via_query = send_request(
            address,
            "GET /api/v1/snapshot?token=test-token HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(via_query.starts_with("HTTP/1.1 401"), "{via_query}");

        join_demo_server(handle);
    }

    #[test]
    fn foreign_host_headers_are_rejected() {
        let (address, handle) = spawn_demo_server(1);
        let response = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        join_demo_server(handle);
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    }

    #[test]
    fn forbidden_host_response_carries_cors_only_for_allowed_origins() {
        // The browser UI must be able to read the 403 body; a foreign Origin
        // must still never be reflected.
        let (address, handle) = spawn_demo_server(2);
        let allowed = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: evil.example\r\nOrigin: http://127.0.0.1:5173\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        let foreign = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: evil.example\r\nOrigin: https://evil.example\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        join_demo_server(handle);

        assert!(allowed.starts_with("HTTP/1.1 403"), "{allowed}");
        assert!(
            allowed.contains("Access-Control-Allow-Origin: http://127.0.0.1:5173"),
            "{allowed}"
        );
        assert!(allowed.contains("Vary: Origin"), "{allowed}");

        assert!(foreign.starts_with("HTTP/1.1 403"), "{foreign}");
        assert!(
            !foreign.contains("Access-Control-Allow-Origin"),
            "{foreign}"
        );
    }

    #[test]
    fn snapshot_body_uses_the_wire_schema() {
        let (address, handle) = spawn_demo_server(1);
        let response = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        join_demo_server(handle);

        let body = parse_body(&response);
        assert_eq!(body["schema_version"], 1);
        let snapshot = &body["snapshot"];
        assert!(snapshot.is_object(), "snapshot must be an object");
        let processes = snapshot["processes"]
            .as_array()
            .expect("processes must be an array");
        assert!(
            !processes.is_empty(),
            "demo snapshot must contain processes"
        );
        assert_eq!(
            body["total_process_count"],
            tm_core::demo::demo_snapshot(0).processes.len()
        );
        assert_eq!(
            processes.len(),
            body["total_process_count"].as_u64().unwrap() as usize
        );
        assert_eq!(snapshot["self_pid"], 4242);
        assert!(snapshot["cpu"]["total_percent"].is_number());
        assert!(snapshot["sampled_at"]["unix_millis"].is_number());
    }

    #[test]
    fn cors_is_limited_to_loopback_origins() {
        let (address, handle) = spawn_demo_server(2);

        let allowed = send_request(
            address,
            "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1:5173\r\n\r\n",
        );
        assert!(allowed.starts_with("HTTP/1.1 200 OK"));
        assert!(
            allowed.contains("Access-Control-Allow-Origin: http://127.0.0.1:5173"),
            "{allowed}"
        );
        assert!(allowed.contains("Vary: Origin"));

        let foreign = send_request(
            address,
            "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n",
        );
        assert!(foreign.starts_with("HTTP/1.1 200 OK"));
        assert!(
            !foreign.contains("Access-Control-Allow-Origin"),
            "foreign origins must not receive CORS headers: {foreign}"
        );

        join_demo_server(handle);
    }

    #[test]
    fn preflight_answers_loopback_origins() {
        let (address, handle) = spawn_demo_server(2);

        let allowed = send_request(
            address,
            "OPTIONS /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://localhost:5173\r\n\r\n",
        );
        assert!(allowed.starts_with("HTTP/1.1 204 No Content"), "{allowed}");
        assert!(allowed.contains("Access-Control-Allow-Origin: http://localhost:5173"));
        assert!(allowed.contains("Access-Control-Allow-Methods: GET, OPTIONS"));

        let foreign = send_request(
            address,
            "OPTIONS /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://evil.example\r\n\r\n",
        );
        assert!(foreign.starts_with("HTTP/1.1 403 Forbidden"), "{foreign}");

        join_demo_server(handle);
    }

    #[test]
    fn rejects_unknown_paths_and_methods() {
        let (address, handle) = spawn_demo_server(2);

        let not_found = send_request(address, "GET /nope HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(
            not_found.starts_with("HTTP/1.1 404 Not Found"),
            "{not_found}"
        );

        let method_not_allowed = send_request(
            address,
            "POST /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(
            method_not_allowed.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "{method_not_allowed}"
        );
        assert!(method_not_allowed.contains("Allow: GET, OPTIONS"));

        join_demo_server(handle);
    }

    #[test]
    fn rejects_oversized_request_heads() {
        let (address, handle) = spawn_demo_server(1);
        let mut raw = String::from("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        for index in 0..600 {
            raw.push_str(&format!("X-Padding-{index}: 0123456789abcdef\r\n"));
        }
        raw.push_str("\r\n");
        let response = send_request(address, &raw);
        join_demo_server(handle);
        assert!(
            response.starts_with("HTTP/1.1 431"),
            "oversized head must be rejected: {}",
            &response[..response.len().min(120)]
        );
    }

    #[test]
    fn empty_connection_is_ignored() {
        let (address, handle) = spawn_demo_server(1);
        let stream = TcpStream::connect(address).expect("connect");
        // Half-close can race with server-side handling on some platforms.
        let _ = stream.shutdown(Shutdown::Write);
        join_demo_server(handle);
    }

    #[test]
    fn snapshot_limit_truncates_and_reports_the_total() {
        let (address, handle) = spawn_demo_server(3);

        let limited = send_request(
            address,
            "GET /api/v1/snapshot?limit=3 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        assert!(limited.starts_with("HTTP/1.1 200 OK"), "{limited}");
        let body = parse_body(&limited);
        let total = tm_core::demo::demo_snapshot(0).processes.len() as u64;
        assert_eq!(body["schema_version"], 1);
        assert_eq!(body["total_process_count"], total);
        assert_eq!(
            body["snapshot"]["processes"]
                .as_array()
                .expect("processes")
                .len(),
            3
        );

        let default_limit = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        let body = parse_body(&default_limit);
        assert_eq!(
            body["snapshot"]["processes"]
                .as_array()
                .expect("processes")
                .len() as u64,
            total,
            "the demo process count is below the default limit"
        );

        let invalid = send_request(
            address,
            "GET /api/v1/snapshot?limit=abc HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        assert!(invalid.starts_with("HTTP/1.1 400 Bad Request"), "{invalid}");

        join_demo_server(handle);
    }

    /// Accepts one connection from `listener` and hands it to the production
    /// dispatcher, so tests exercise the same shared-state path as `serve()`.
    pub(crate) fn accept_and_spawn(
        listener: &TcpListener,
        state: &Arc<SharedState>,
        workers: &JoinTracker,
    ) {
        let (stream, _) = listener.accept().expect("accept");
        spawn_connection(Arc::clone(state), stream, workers).expect("spawn connection");
    }

    #[test]
    fn active_counter_is_released_when_worker_panics() {
        // Exercises the Drop guard: a panic inside the worker must not leak a
        // connection slot (otherwise 8 panics would make the agent return 503
        // forever).
        let state = Arc::new(SharedState::new(
            Box::new(DemoProbe::new()),
            TEST_TOKEN,
            false,
            false, // demo data needs no warm-up
        ));
        assert_eq!(state.active.load(Ordering::Acquire), 0);
        let worker = {
            // Mirrors `spawn_connection`: increment on admission, then move the
            // guard into the worker so it decrements even on unwind.
            state.active.fetch_add(1, Ordering::AcqRel);
            let _slot = ActiveConnection(Arc::clone(&state));
            std::thread::spawn(move || {
                let _slot = _slot;
                panic!("simulated probe failure");
            })
        };
        assert!(worker.join().is_err());
        assert_eq!(state.active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn idle_connections_do_not_block_health_check() {
        let state = Arc::new(SharedState::new(
            Box::new(DemoProbe::new()),
            TEST_TOKEN,
            false,
            false, // demo data needs no warm-up
        ));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local addr");
        let workers = JoinTracker::new();

        // Idle peers that connect but never send a request head. Under the old
        // serial server each one stalled the loop for READ_TIMEOUT (1 s), so
        // /healthz took about 2 s behind two of them.
        let idle = [
            TcpStream::connect(address).expect("connect idle 1"),
            TcpStream::connect(address).expect("connect idle 2"),
        ];
        for _ in 0..idle.len() {
            accept_and_spawn(&listener, &state, &workers);
        }

        let start = Instant::now();
        let mut client = TcpStream::connect(address).expect("connect health client");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .expect("write request");
        accept_and_spawn(&listener, &state, &workers);
        let mut response = String::new();
        client.read_to_string(&mut response).expect("read response");
        let elapsed = start.elapsed();

        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(
            elapsed < Duration::from_millis(800),
            "health check waited {elapsed:?} behind idle peers"
        );
        let expected_workers = idle.len() + 1;
        assert_eq!(workers.tracked_count(), expected_workers);
        drop(idle);
        let outcome = workers.join_all(TEST_JOIN_TIMEOUT);
        assert!(!outcome.timed_out && outcome.panicked == 0, "{outcome:?}");
        assert_eq!(outcome.joined, expected_workers);
    }

    #[test]
    fn excess_connections_are_rejected_immediately() {
        let state = Arc::new(SharedState::new(
            Box::new(DemoProbe::new()),
            TEST_TOKEN,
            false,
            false, // demo data needs no warm-up
        ));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local addr");
        let workers = JoinTracker::new();

        // Hold every slot with a partial request head. A peer that keeps
        // sending bytes (without the final CRLF) never hits READ_TIMEOUT, so
        // the counter cannot drop below MAX_CONNECTIONS mid-test — no reliance
        // on finishing the whole loop within one second.
        let mut idle = Vec::with_capacity(MAX_CONNECTIONS);
        let mut keepers = Vec::with_capacity(MAX_CONNECTIONS);
        for _ in 0..MAX_CONNECTIONS {
            let peer = TcpStream::connect(address).expect("connect idle");
            let mut keeper = peer.try_clone().expect("clone idle peer");
            keepers.push(std::thread::spawn(move || {
                // An incomplete head keeps `read_request` waiting for "\r\n\r\n".
                // Send it once, then refresh only to stay under READ_TIMEOUT:
                // the bytes must not accumulate past MAX_HEADER_BYTES (8 KiB).
                if keeper
                    .write_all(b"GET /healthz HTTP/1.1\r\nHost: x")
                    .is_err()
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(300));
                let _ = keeper.write_all(b"\r\nX: keepalive");
                std::thread::sleep(Duration::from_millis(300));
                let _ = keeper.shutdown(Shutdown::Write);
            }));
            idle.push(peer);
            accept_and_spawn(&listener, &state, &workers);
        }
        assert_eq!(state.active.load(Ordering::Acquire), MAX_CONNECTIONS);
        assert_eq!(workers.tracked_count(), MAX_CONNECTIONS);

        let mut client = TcpStream::connect(address).expect("connect extra client");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .expect("write request");
        accept_and_spawn(&listener, &state, &workers);
        let mut response = String::new();
        client.read_to_string(&mut response).expect("read response");

        assert!(
            response.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{response}"
        );
        assert_eq!(state.active.load(Ordering::Acquire), MAX_CONNECTIONS);
        // The 503 path is synchronous on the accept thread: it must not add a
        // worker handle, or repeated rejections would grow the tracker forever.
        assert_eq!(workers.tracked_count(), MAX_CONNECTIONS);
        drop(idle);
        for keeper in keepers {
            keeper.join().expect("keeper thread");
        }
        let outcome = workers.join_all(TEST_JOIN_TIMEOUT);
        assert!(!outcome.timed_out && outcome.panicked == 0, "{outcome:?}");
        assert_eq!(outcome.joined, MAX_CONNECTIONS);
    }

    #[test]
    fn metrics_endpoint_is_public_and_never_leaks_the_token() {
        let (address, handle) = spawn_demo_server(2);
        // A first request must be counted before /metrics is rendered.
        let health = send_request(address, "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(health.starts_with("HTTP/1.1 200 OK"), "{health}");

        let metrics = send_request(address, "GET /metrics HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        join_demo_server(handle);

        assert!(metrics.starts_with("HTTP/1.1 200 OK"), "{metrics}");
        let (head, body) = metrics.split_once("\r\n\r\n").expect("body separator");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: text/plain"),
            "{head}"
        );
        assert!(body.contains("tm_agent_requests_total 1"), "{body}");
        assert!(
            body.contains("tm_agent_responses_total{class=\"2xx\"} 1"),
            "{body}"
        );
        assert!(
            body.contains("# TYPE tm_agent_active_connections gauge"),
            "{body}"
        );
        assert!(
            !body.contains(TEST_TOKEN),
            "metrics must never expose the bearer token"
        );
        assert!(
            !body.contains("kubuntu-demo"),
            "metrics must never expose machine data"
        );
    }

    #[test]
    fn redacted_snapshot_http_response_keeps_the_wire_envelope() {
        let (address, handle) = spawn_demo_server_with_redaction(1, true);
        let response = send_request(
            address,
            "GET /api/v1/snapshot HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        join_demo_server(handle);

        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        let body = parse_body(&response);
        // These envelope keys are an existing contract: adding telemetry must
        // not change them.
        assert_eq!(body["schema_version"], json!(tm_core::WIRE_SCHEMA_VERSION));
        assert!(body["total_process_count"].is_number());
        assert!(body["snapshot"]["processes"].is_array());
        assert_eq!(body["snapshot"]["hostname"], "host");
        assert!(!response.contains("kubuntu-demo"));
    }

    #[test]
    fn join_tracker_empty_returns_immediately() {
        let tracker = JoinTracker::new();
        let start = Instant::now();
        let outcome = tracker.join_all(TEST_JOIN_TIMEOUT);
        assert_eq!(outcome, JoinOutcome::default());
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "an empty tracker must not wait for the deadline"
        );
    }

    #[test]
    fn join_tracker_joins_finished_workers_and_counts_panics() {
        let tracker = JoinTracker::new();
        // Keep every worker alive until all four are registered; otherwise the
        // quick ones are pruned by `track` before the final assertion.
        let release = Arc::new(AtomicBool::new(false));
        for _ in 0..3 {
            let flag = Arc::clone(&release);
            tracker.track(std::thread::spawn(move || {
                while !flag.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }));
        }
        let flag = Arc::clone(&release);
        tracker.track(std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            panic!("simulated worker failure");
        }));
        assert_eq!(tracker.tracked_count(), 4);

        release.store(true, Ordering::Release);
        let outcome = tracker.join_all(TEST_JOIN_TIMEOUT);
        assert_eq!(
            outcome,
            JoinOutcome {
                joined: 4,
                panicked: 1,
                timed_out: false,
            }
        );
        assert_eq!(tracker.tracked_count(), 0);
    }

    #[test]
    fn join_tracker_timeout_is_bounded_and_retryable() {
        let tracker = JoinTracker::new();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        tracker.track(std::thread::spawn(move || {
            let _ = release_rx.recv();
        }));

        let start = Instant::now();
        let outcome = tracker.join_all(Duration::from_millis(120));
        let elapsed = start.elapsed();
        assert!(outcome.timed_out, "a blocked worker must hit the deadline");
        assert_eq!(outcome.joined, 0);
        assert!(
            elapsed < Duration::from_secs(1),
            "join_all waited {elapsed:?} despite a 120 ms deadline"
        );
        assert_eq!(
            tracker.tracked_count(),
            1,
            "a worker still running on timeout must stay tracked"
        );

        release_tx.send(()).expect("release worker");
        let outcome = tracker.join_all(TEST_JOIN_TIMEOUT);
        assert_eq!(
            outcome,
            JoinOutcome {
                joined: 1,
                panicked: 0,
                timed_out: false,
            }
        );
        assert_eq!(tracker.tracked_count(), 0);
    }

    #[test]
    fn join_tracker_prunes_finished_handles_on_track() {
        let tracker = JoinTracker::new();
        let finished = std::thread::spawn(|| {});
        while !finished.is_finished() {
            std::thread::yield_now();
        }
        tracker.track(finished);
        assert_eq!(tracker.tracked_count(), 1);

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let live = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        tracker.track(live);
        assert_eq!(
            tracker.tracked_count(),
            1,
            "registering a new worker must prune the already-finished one"
        );

        release_tx.send(()).expect("release worker");
        let outcome = tracker.join_all(TEST_JOIN_TIMEOUT);
        assert_eq!(
            outcome,
            JoinOutcome {
                joined: 1,
                panicked: 0,
                timed_out: false,
            }
        );
    }

    // ------------------------------------------------------------- R1-I14 SSE
}
