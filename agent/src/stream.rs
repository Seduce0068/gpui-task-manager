use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::json;

use crate::auth;
use crate::http;
use crate::logging::emit;
use crate::server::SharedState;
use crate::snapshot::{
    apply_process_limit, error_body, method_not_allowed_response, preflight_response,
    redact_snapshot, unauthorized_response, SnapshotEnvelope, DEFAULT_PROCESS_LIMIT,
    WARMUP_INTERVAL,
};
use crate::telemetry::{Level, RequestTrace};

/// Long-lived SSE endpoint (bearer token required, read-only like `/api/v1/snapshot`).
pub(crate) const STREAM_PATH: &str = "/api/v1/stream";

/// Concurrent long-lived SSE streams. Deliberately much smaller than
/// [`crate::server::MAX_CONNECTIONS`]: a stream holds its slot until the browser disconnects,
/// so letting streams use all eight slots would make ordinary snapshot polls
/// fail with 503 (R1-I14).
pub(crate) const MAX_STREAMS: usize = 2;

/// Delay between two `snapshot` events on [`STREAM_PATH`].
pub(crate) const STREAM_INTERVAL: Duration = Duration::from_millis(1000);

pub(crate) struct BroadcastState {
    seq: u64,
    latest_frame: Option<Arc<String>>,
    producer_running: bool,
}

/// Shared SSE frame hub so concurrent `/api/v1/stream` clients share one probe
/// sample and JSON serialisation per [`STREAM_INTERVAL`] instead of polling
/// the probe independently per connection.
pub(crate) struct StreamBroadcaster {
    inner: Mutex<BroadcastState>,
    ready: Condvar,
}

impl StreamBroadcaster {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(BroadcastState {
                seq: 0,
                latest_frame: None,
                producer_running: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Publishes a pre-formatted SSE frame and wakes every waiting subscriber.
    fn publish(&self, frame: String) -> u64 {
        let mut state = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        state.seq = state.seq.wrapping_add(1);
        if state.seq == 0 {
            state.seq = 1;
        }
        state.latest_frame = Some(Arc::new(frame));
        let seq = state.seq;
        self.ready.notify_all();
        seq
    }

    /// Latest published sequence number, used by a new subscriber to skip a
    /// frame cached from an earlier stream session.
    fn current_seq(&self) -> u64 {
        let state = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        state.seq
    }

    /// Waits until a frame newer than `last_seq` is available (or `timeout`
    /// elapses), returning `(new_seq, frame)`.
    fn recv_next(&self, last_seq: u64, timeout: Duration) -> Option<(u64, Arc<String>)> {
        let mut state = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        if state.seq != last_seq {
            if let Some(frame) = &state.latest_frame {
                return Some((state.seq, Arc::clone(frame)));
            }
        }
        let (guard, _) = self
            .ready
            .wait_timeout_while(state, timeout, |s| s.seq == last_seq)
            .unwrap_or_else(|err| err.into_inner());
        state = guard;
        if state.seq != last_seq {
            state
                .latest_frame
                .as_ref()
                .map(|frame| (state.seq, Arc::clone(frame)))
        } else {
            None
        }
    }
}

/// RAII release for a [`STREAM_PATH`] slot.
///
/// A stream holds its slot until the browser disconnects (or the write fails),
/// so the decrement must also happen on every early error path.
struct StreamSlot<'a>(&'a SharedState);

impl Drop for StreamSlot<'_> {
    fn drop(&mut self) {
        self.0.streams.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Reserves one of the [`MAX_STREAMS`] long-lived slots, if any is free.
fn try_acquire_stream_slot(streams: &AtomicUsize) -> bool {
    // `fetch_update` is deprecated and `try_update` needs Rust 1.95 while this
    // workspace declares MSRV 1.92, so use the long-stable CAS form instead.
    let mut current = streams.load(Ordering::Acquire);
    loop {
        if current >= MAX_STREAMS {
            return false;
        }
        match streams.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

/// Writes the SSE response head. There is deliberately no `Content-Length`:
/// the body is a sequence of events ended only by a client disconnect.
///
/// `origin` has already passed [`http::is_allowed_origin`], so it cannot carry
/// CR/LF into the header block.
fn write_sse_head<W: io::Write>(stream: &mut W, origin: Option<&str>) -> io::Result<()> {
    let mut head = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-store\r\n",
        "Connection: keep-alive\r\n",
        "X-Content-Type-Options: nosniff\r\n",
    )
    .to_string();
    if let Some(origin) = origin {
        head.push_str(&format!("Access-Control-Allow-Origin: {origin}\r\n"));
        head.push_str("Vary: Origin\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

/// Formats one SSE frame. `data` comes from compact `serde_json` output, which
/// escapes embedded newlines, so it cannot break out of the `data:` line.
fn sse_event(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// Serves [`STREAM_PATH`]: authenticated, read-only snapshots as SSE.
///
/// This path never reads a request body and keeps no probe lock between events,
/// so an open browser tab cannot stall ordinary `/api/v1/snapshot` polls.
/// A write failure is treated as a normal client disconnect.
/// Samples one snapshot and formats it as a single SSE frame.
fn sample_sse_frame(state: &SharedState) -> String {
    let warmed = if state.warmed_up.load(Ordering::Acquire) {
        true
    } else {
        let mut guard = match state.probe.lock() {
            Ok(guard) => guard,
            Err(err) => {
                eprintln!("tm-agent: プローブの mutex が poison しました; 回収して続行します");
                emit(
                    Level::Warn,
                    "probe.mutex_poisoned",
                    json!({ "recovered": true }),
                );
                err.into_inner()
            }
        };
        match guard.sample() {
            Ok(_) => {
                std::thread::sleep(WARMUP_INTERVAL);
                state.warmed_up.store(true, Ordering::Release);
                true
            }
            Err(err) => {
                eprintln!("tm-agent: ウォームアップサンプルに失敗: {err}");
                emit(
                    Level::Error,
                    "probe.sample_failed",
                    json!({ "phase": "warmup" }),
                );
                false
            }
        }
    };
    if !warmed {
        return sse_event(
            "error",
            "{\"error\":\"スナップショットを取得できませんでした\"}",
        );
    }

    let sample = {
        let mut guard = match state.probe.lock() {
            Ok(guard) => guard,
            Err(err) => err.into_inner(),
        };
        guard.sample()
    };
    match sample {
        Ok(mut snapshot) => {
            if state.redact {
                redact_snapshot(&mut snapshot, &state.token);
            } else {
                // The native probe copies this process's argv into the
                // snapshot; a non-redacted stream must not carry --token
                // either (same contract as the HTTP/--once paths).
                tm_core::redact::scrub_token_from_snapshot(&mut snapshot, &state.token);
            }
            tm_core::redact::scrub_token_flags_from_snapshot(&mut snapshot);
            let total = apply_process_limit(&mut snapshot, DEFAULT_PROCESS_LIMIT);
            let envelope = SnapshotEnvelope {
                schema_version: tm_core::WIRE_SCHEMA_VERSION,
                total_process_count: total,
                snapshot: &snapshot,
            };
            match serde_json::to_string(&envelope) {
                Ok(json) => sse_event("snapshot", &json),
                Err(err) => {
                    eprintln!("tm-agent: SSE JSON への変換に失敗: {err}");
                    emit(
                        Level::Error,
                        "response.serialize_failed",
                        json!({ "path": STREAM_PATH }),
                    );
                    sse_event("error", "{\"error\":\"JSON への変換に失敗しました\"}")
                }
            }
        }
        Err(err) => {
            eprintln!("tm-agent: スナップショット取得に失敗: {err}");
            emit(
                Level::Error,
                "probe.sample_failed",
                json!({ "phase": "stream" }),
            );
            sse_event(
                "error",
                "{\"error\":\"スナップショットを取得できませんでした\"}",
            )
        }
    }
}

/// Ensures one shared SSE producer thread is running while at least one stream
/// client is connected.
fn ensure_stream_producer(state: &Arc<SharedState>) {
    let mut guard = state
        .broadcaster
        .inner
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if guard.producer_running {
        return;
    }
    guard.producer_running = true;
    drop(guard);

    let producer_state = Arc::clone(state);
    if let Err(err) = std::thread::Builder::new()
        .name("tm-agent-sse-producer".to_string())
        .spawn(move || run_stream_producer(producer_state))
    {
        eprintln!("tm-agent: SSE 配信スレッドを起動できません: {err}");
        let mut guard = state
            .broadcaster
            .inner
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        guard.producer_running = false;
        state.broadcaster.ready.notify_all();
    }
}

/// Shared SSE sampler loop: publishes one frame per `state.stream_interval`
/// and exits cleanly once no SSE clients remain connected.
fn run_stream_producer(state: Arc<SharedState>) {
    loop {
        if state.streams.load(Ordering::Acquire) == 0 {
            let mut guard = state
                .broadcaster
                .inner
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if state.streams.load(Ordering::Acquire) == 0 {
                guard.producer_running = false;
                return;
            }
        }

        let frame = sample_sse_frame(&state);
        state.broadcaster.publish(frame);

        if state.streams.load(Ordering::Acquire) == 0 {
            let mut guard = state
                .broadcaster
                .inner
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if state.streams.load(Ordering::Acquire) == 0 {
                guard.producer_running = false;
                return;
            }
        }

        std::thread::sleep(state.stream_interval);
    }
}

pub(crate) fn handle_stream_connection(
    stream: &mut TcpStream,
    request: &http::Request,
    state: &Arc<SharedState>,
) -> io::Result<()> {
    let mut trace = RequestTrace::begin(&state.metrics, &request.method, &request.path);
    let origin = request.header("origin").map(str::to_string);
    let allowed_origin = origin
        .as_deref()
        .filter(|origin| http::is_allowed_origin(origin));

    // Same defence in depth as the ordinary request path.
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

    // Same method contract as the ordinary endpoints (see `route`): a
    // CORS preflight is answered without credentials, and anything other
    // than GET is rejected before the bearer check, so `OPTIONS` never
    // surfaces as a spurious 401 and `POST` never opens a stream.
    if request.method.eq_ignore_ascii_case("OPTIONS") {
        let mut response = preflight_response(request);
        if let Some(origin) = allowed_origin {
            http::add_cors_headers(&mut response, origin);
        }
        trace.finish(response.status);
        return http::write_response(stream, &response);
    }
    if !request.method.eq_ignore_ascii_case("GET") {
        let mut response = method_not_allowed_response();
        if let Some(origin) = allowed_origin {
            http::add_cors_headers(&mut response, origin);
        }
        trace.finish(response.status);
        return http::write_response(stream, &response);
    }

    let Some(supplied) = auth::request_token(request) else {
        emit(
            Level::Warn,
            "auth.denied",
            json!({ "reason": "missing_token", "path": request.path }),
        );
        let mut response = unauthorized_response();
        if let Some(origin) = allowed_origin {
            http::add_cors_headers(&mut response, origin);
        }
        trace.finish(response.status);
        return http::write_response(stream, &response);
    };
    if !auth::constant_time_eq(&state.token, &supplied) {
        emit(
            Level::Warn,
            "auth.denied",
            json!({ "reason": "invalid_token", "path": request.path }),
        );
        let mut response = unauthorized_response();
        if let Some(origin) = allowed_origin {
            http::add_cors_headers(&mut response, origin);
        }
        trace.finish(response.status);
        return http::write_response(stream, &response);
    }

    if !try_acquire_stream_slot(&state.streams) {
        let mut response = http::Response::json(
            503,
            "Service Unavailable",
            error_body("ストリーミング接続数が上限に達しました"),
        );
        if let Some(origin) = allowed_origin {
            http::add_cors_headers(&mut response, origin);
        }
        trace.finish(response.status);
        return http::write_response(stream, &response);
    }
    let _stream_slot = StreamSlot(state);
    write_sse_head(stream, allowed_origin)?;
    trace.finish(200);

    // No request body is expected; disable the read deadline so the socket
    // stays idle while events are pushed. The write deadline still bounds each
    // individual `write_all` below.
    stream.set_read_timeout(None)?;
    let mut last_seq = state.broadcaster.current_seq();
    ensure_stream_producer(state);
    let wait_timeout = state
        .stream_interval
        .saturating_mul(2)
        .max(Duration::from_millis(50));
    loop {
        if let Some((seq, frame)) = state.broadcaster.recv_next(last_seq, wait_timeout) {
            last_seq = seq;
            if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                return Ok(());
            }
        } else {
            ensure_stream_producer(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::{parse_body, send_request, TEST_TOKEN};
    use crate::server::{handle_connection_with_stream, route};
    use std::net::{SocketAddr, TcpListener};
    use std::thread::JoinHandle;
    use tm_core::demo::DemoProbe;
    use tm_core::model::SystemSnapshot;
    use tm_core::port::SystemProbe;

    /// Routes requests through the real dispatcher, including [`STREAM_PATH`].
    fn spawn_demo_server_with_stream(connections: usize) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let state = Arc::new(SharedState::new(
                Box::new(DemoProbe::new()),
                TEST_TOKEN,
                false,
                false,
            ));
            for _ in 0..connections {
                let (mut stream, _) = listener.accept().expect("accept");
                handle_connection_with_stream(&mut stream, &state, |request| {
                    let mut guard = state.probe.lock().unwrap_or_else(|err| err.into_inner());
                    route(
                        request,
                        guard.as_mut(),
                        &state.token,
                        state.redact,
                        &state.warmed_up,
                        &state.metrics,
                        &state.active,
                    )
                })
                .expect("handle connection");
            }
        });
        (address, handle)
    }

    #[test]
    fn sse_event_frame_has_exactly_one_data_line() {
        let frame = sse_event("snapshot", r#"{"command":"a\nb"}"#);
        assert_eq!(frame, "event: snapshot\ndata: {\"command\":\"a\\nb\"}\n\n");
        assert_eq!(frame.matches("\ndata: ").count(), 1);
        assert!(frame.ends_with("\n\n"));
    }

    #[test]
    fn sse_head_is_streaming_and_carries_allowed_cors_origin() {
        let mut head = Vec::new();
        write_sse_head(&mut head, Some("http://127.0.0.1:5173")).expect("write head");
        let text = String::from_utf8(head).expect("head is utf-8");
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Type: text/event-stream"));
        // A streaming response must not advertise a finite body length.
        assert!(!text.to_ascii_lowercase().contains("content-length"));
        assert!(text.contains("Access-Control-Allow-Origin: http://127.0.0.1:5173\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
    }

    #[test]
    fn stream_slots_are_bounded_and_released_on_drop() {
        let state = SharedState::new(Box::new(DemoProbe::new()), TEST_TOKEN, false, false);
        let slots: Vec<StreamSlot<'_>> = (0..MAX_STREAMS)
            .map(|_| {
                assert!(try_acquire_stream_slot(&state.streams));
                StreamSlot(&state)
            })
            .collect();
        assert_eq!(state.streams.load(Ordering::Acquire), MAX_STREAMS);
        assert!(
            !try_acquire_stream_slot(&state.streams),
            "streams must not consume the ordinary snapshot connection slots"
        );
        drop(slots);
        assert_eq!(state.streams.load(Ordering::Acquire), 0);
        assert!(try_acquire_stream_slot(&state.streams));
    }

    #[test]
    fn stream_requires_a_bearer_header_and_does_not_shadow_snapshot() {
        let (address, handle) = spawn_demo_server_with_stream(3);
        let snapshot = send_request(
            address,
            "GET /api/v1/snapshot?limit=3 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        assert!(snapshot.starts_with("HTTP/1.1 200 OK"), "{snapshot}");
        assert_eq!(parse_body(&snapshot)["schema_version"], 1);

        let missing = send_request(
            address,
            "GET /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1:5173\r\n\r\n",
        );
        assert!(missing.starts_with("HTTP/1.1 401"), "{missing}");
        assert!(missing.contains("WWW-Authenticate: Bearer"));
        assert!(missing.contains("Access-Control-Allow-Origin: http://127.0.0.1:5173"));

        // The query-token form stays rejected on the new endpoint too.
        let query_token = send_request(
            address,
            "GET /api/v1/stream?token=test-token HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(query_token.starts_with("HTTP/1.1 401"), "{query_token}");
        handle.join().expect("demo stream server thread");
    }

    #[test]
    fn stream_endpoint_answers_preflight_and_rejects_non_get_methods() {
        let (address, handle) = spawn_demo_server_with_stream(3);

        // A CORS preflight carries no credentials and must still be
        // answered like the ordinary endpoints, not rejected as 401.
        let preflight = send_request(
            address,
            "OPTIONS /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1:5173\r\n\r\n",
        );
        assert!(
            preflight.starts_with("HTTP/1.1 204 No Content"),
            "{preflight}"
        );
        assert!(preflight.contains("Access-Control-Allow-Origin: http://127.0.0.1:5173"));
        assert!(preflight.contains("Access-Control-Allow-Methods: GET, OPTIONS"));

        let foreign_preflight = send_request(
            address,
            "OPTIONS /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://evil.example\r\n\r\n",
        );
        assert!(
            foreign_preflight.starts_with("HTTP/1.1 403 Forbidden"),
            "{foreign_preflight}"
        );

        let posted = send_request(
            address,
            "POST /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
        );
        assert!(
            posted.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "{posted}"
        );
        assert!(posted.contains("Allow: GET, OPTIONS"));

        handle.join().expect("demo stream server thread");
    }

    #[test]
    fn stream_broadcaster_shares_frame_across_subscribers() {
        let broadcaster = Arc::new(StreamBroadcaster::new());
        let sub_a = Arc::clone(&broadcaster);
        let sub_b = Arc::clone(&broadcaster);

        let handle_a = std::thread::spawn(move || sub_a.recv_next(0, Duration::from_secs(2)));
        let handle_b = std::thread::spawn(move || sub_b.recv_next(0, Duration::from_secs(2)));

        std::thread::sleep(Duration::from_millis(10));
        let seq = broadcaster.publish(sse_event("snapshot", "{\"ok\":true}"));
        assert_eq!(seq, 1);

        let (seq_a, frame_a) = handle_a.join().expect("sub_a").expect("frame_a");
        let (seq_b, frame_b) = handle_b.join().expect("sub_b").expect("frame_b");
        assert_eq!(seq_a, 1);
        assert_eq!(seq_b, 1);
        assert!(
            Arc::ptr_eq(&frame_a, &frame_b),
            "concurrent SSE subscribers must share the exact same formatted frame allocation"
        );
    }

    #[test]
    fn new_subscriber_does_not_receive_a_cached_frame_from_a_previous_session() {
        let broadcaster = StreamBroadcaster::new();
        broadcaster.publish(sse_event("snapshot", "{\"session\":\"old\"}"));
        let last_seq = broadcaster.current_seq();
        assert!(
            broadcaster
                .recv_next(last_seq, Duration::from_millis(20))
                .is_none(),
            "a new subscriber must wait for a frame produced after it connected"
        );
        let seq = broadcaster.publish(sse_event("snapshot", "{\"session\":\"new\"}"));
        let (received_seq, frame) = broadcaster
            .recv_next(last_seq, Duration::from_millis(20))
            .expect("new frame");
        assert_eq!(received_seq, seq);
        assert!(frame.contains("new"));
    }

    #[test]
    fn stream_finishes_trace_only_after_the_sse_head_is_written() {
        let production = include_str!("stream.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production section");
        let head = production
            .find("write_sse_head(stream, allowed_origin)?;")
            .expect("Write SSE head");
        let finish = production
            .find("trace.finish(200);")
            .expect("finish trace 200");
        assert!(
            head < finish,
            "a failed SSE head write must not be recorded as 200"
        );
        assert!(
            !production.contains("let mut last_seq = 0u64;")
                && production.contains("current_seq()"),
            "new streams must start from the broadcaster's current sequence"
        );
    }

    struct CountingDemoProbe {
        inner: DemoProbe,
        samples: Arc<AtomicUsize>,
    }

    impl SystemProbe for CountingDemoProbe {
        fn platform_info(&self) -> tm_core::PlatformInfo {
            self.inner.platform_info()
        }

        fn sample(&mut self) -> Result<SystemSnapshot, tm_core::ProbeError> {
            self.samples.fetch_add(1, Ordering::AcqRel);
            self.inner.sample()
        }

        fn control(
            &mut self,
            key: tm_core::ProcessKey,
            signal: tm_core::Signal,
        ) -> Result<(), tm_core::ControlError> {
            self.inner.control(key, signal)
        }
    }

    #[test]
    fn two_sse_clients_share_one_probe_sample_per_tick() {
        use std::io::{BufRead, BufReader};

        let samples = Arc::new(AtomicUsize::new(0));
        let probe = CountingDemoProbe {
            inner: DemoProbe::new(),
            samples: Arc::clone(&samples),
        };
        let state = Arc::new(SharedState::with_stream_interval(
            Box::new(probe),
            TEST_TOKEN,
            false,
            false,
            Duration::from_millis(40),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let address = listener.local_addr().expect("local addr");

        let server_state = Arc::clone(&state);
        let server = std::thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let st = Arc::clone(&server_state);
                workers.push(std::thread::spawn(move || {
                    let _ = handle_connection_with_stream(&mut stream, &st, |request| {
                        let mut guard = st.probe.lock().unwrap_or_else(|err| err.into_inner());
                        route(
                            request,
                            guard.as_mut(),
                            &st.token,
                            st.redact,
                            &st.warmed_up,
                            &st.metrics,
                            &st.active,
                        )
                    });
                }));
            }
            for worker in workers {
                worker.join().expect("worker");
            }
        });

        let read_three_events = |addr: SocketAddr| -> (Vec<String>, BufReader<TcpStream>) {
            let mut stream = TcpStream::connect(addr).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("read timeout");
            stream
                .write_all(
                    b"GET /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-token\r\n\r\n",
                )
                .expect("write request");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            // Skip HTTP response head.
            loop {
                line.clear();
                let n = reader.read_line(&mut line).expect("read header");
                assert!(n > 0, "unexpected EOF in SSE head");
                if line == "\r\n" {
                    break;
                }
            }
            let mut data_lines = Vec::new();
            while data_lines.len() < 3 {
                line.clear();
                let n = reader.read_line(&mut line).expect("read sse line");
                assert!(n > 0, "unexpected EOF in SSE body");
                if let Some(payload) = line.strip_prefix("data: ") {
                    data_lines.push(payload.trim().to_string());
                }
            }
            (data_lines, reader)
        };

        let c1 = std::thread::spawn(move || read_three_events(address));
        let c2 = std::thread::spawn(move || read_three_events(address));

        let (events_1, reader_1) = c1.join().expect("client 1");
        let (events_2, reader_2) = c2.join().expect("client 2");
        // Capture sample count while both clients are still connected, before
        // disconnect-detection writes can advance the producer.
        let samples_for_six_events = samples.load(Ordering::Acquire);
        drop(reader_1);
        drop(reader_2);

        assert_eq!(events_1.len(), 3);
        assert_eq!(events_2.len(), 3);
        for payload in events_1.iter().chain(events_2.iter()) {
            let parsed: serde_json::Value = serde_json::from_str(payload).expect("valid json");
            assert_eq!(parsed["schema_version"], tm_core::WIRE_SCHEMA_VERSION);
        }
        assert!(
            events_1.iter().any(|frame| events_2.contains(frame)),
            "both SSE clients must receive shared frames from the single producer"
        );
        assert!(
            (3..=4).contains(&samples_for_six_events),
            "expected shared producer to sample 3-4 times for 2 clients x 3 frames, got {samples_for_six_events}"
        );

        server.join().expect("server");
        // Wait briefly for the producer to notice streams == 0 and stop.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            let running = state
                .broadcaster
                .inner
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .producer_running;
            if !running {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !state
                .broadcaster
                .inner
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .producer_running,
            "SSE producer thread must exit once all stream clients disconnect"
        );
    }
}
