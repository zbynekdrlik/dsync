//! HTTP status endpoint — serves the SAME status JSON the named pipe emits, over a
//! plain HTTP GET, so LAN automation (e.g. camera-box's CI runner) can read PTP/NTP
//! lock status without a human or an SMB/named-pipe bridge (dsync#47).
//!
//! Deliberately hand-rolled over `std::net::TcpListener` — NOT tokio/hyper/warp.
//! `tokio` is currently a Windows-only Cargo dependency here (used only for the
//! named-pipe IPC server); pulling it into the Linux build just to serve one GET
//! route on a low-traffic monitoring port would balloon the dependency tree for no
//! functional gain. One blocking-accept thread + one short-lived thread per
//! connection is plenty for a handful of requests/minute from CI — the same
//! philosophy `ntp_server.rs` already uses for its UDP server.
//!
//! dsync#126 — one ACTION route beside the status: `POST /date/step` from LOOPBACK only asks
//! the NTP master for one coordinated date step (`crate::date_step_trigger`). Every other request
//! still gets the status JSON, byte for byte as before.

use crate::date_step_trigger::{
    self, DateStepOutcome, DateStepRequest, Route, StepAnswer, DATE_STEP_REPLY_TIMEOUT,
    DATE_STEP_TAKEN_TIMEOUT,
};
use crate::rig_contract::{self, ApiRoute, ContractContext, LoopState};
use crate::status::SyncStatus;
use crate::sync_loop::LoopHeartbeat;
use crate::ui_usage::{self, UsageRoute, UsageStore};
use log::{error, info, warn};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

/// dsync#126 — where a `POST /date/step` goes: the sync loop's end of
/// `crate::date_step_trigger::channel` (`None`: the route answers that no loop takes it).
pub type DateStepSender = Option<mpsc::Sender<DateStepRequest>>;

/// dsync#228 — where a `POST /ui-usage` is kept (`None`: the usage routes answer 503).
pub type UsageBook = Option<Arc<UsageStore>>;

/// dsync#233 — what `GET /api/status` (the rig-service contract) needs beyond the status
/// snapshot. `None`: the contract routes still answer, judging the loop as running and naming
/// no machine.
pub type Contract = Option<Arc<ContractSource>>;

/// dsync#233 — the process's run id, the sync loop's heartbeat (a stopped loop is `bad`), and
/// where the machine identity comes from (the mediabox file, else `machine` in `config.json`).
#[derive(Debug)]
pub struct ContractSource {
    pub run_id: String,
    pub heartbeat: Option<Arc<LoopHeartbeat>>,
    /// `machine` from `config.json`, raw (parsed per request: a bad block is a `warn` problem).
    pub machine: Option<serde_json::Value>,
    pub identity_file: std::path::PathBuf,
    /// When the daemon started serving: a loop that never iterates turns `bad` after
    /// [`rig_contract::NOT_STARTED_BAD_AFTER`].
    pub started: std::time::Instant,
    /// dsync#237: the box has an RTC to keep (Linux): `/api/status.rtc` reports who keeps it
    /// and its offset, read at each request.
    pub rtc: bool,
}

impl ContractSource {
    /// The context for one request: the loop state now, the machine read now (the identity
    /// file is < 1 KB, the interface list one OS call: bounded work on this connection's thread).
    fn context(&self) -> ContractContext {
        let loop_state = match &self.heartbeat {
            Some(h) => LoopState::from_age(h.age_once_beaten(), self.started.elapsed()),
            None => LoopState::Running,
        };
        let mut machine_problems = Vec::new();
        let identity = match rig_contract::read_identity_file(&self.identity_file) {
            Ok(text) => text,
            Err(e) => {
                machine_problems.push(e);
                None
            }
        };
        let (config, config_problem) = rig_contract::config_machine(self.machine.as_ref());
        let (machine, identity_problem) = rig_contract::resolve_machine(
            identity.as_deref(),
            config.as_ref(),
            &rig_contract::local_ipv4(),
        );
        machine_problems.extend(identity_problem);
        machine_problems.extend(config_problem);
        ContractContext {
            run_id: self.run_id.clone(),
            loop_state,
            machine,
            machine_problems,
            rtc: if self.rtc {
                crate::rtc_sync::status_view()
            } else {
                None
            },
        }
    }
}

/// Hard cap on concurrent in-flight connections. This is a read-only monitoring
/// endpoint on a trusted LAN, not a public service — the cap exists purely to bound
/// worst-case thread/memory usage if something opens many connections at once (a
/// port scanner, a misbehaving client), not to defend against a serious adversary.
const MAX_CONCURRENT_CONNECTIONS: usize = 32;

/// Start the HTTP status server in a background thread, bound to `0.0.0.0:port` so
/// it's reachable from OTHER machines on the LAN (not just localhost) — that's the
/// whole point: automation on a different host (e.g. the CI runner) reads status
/// without a human or an SMB/pipe bridge in between.
///
/// A bind failure (port in use, no permission) is logged and the endpoint is simply
/// disabled for this run — it must never take down the sync daemon itself.
pub fn start_http_status_server(
    status: Arc<RwLock<SyncStatus>>,
    port: u16,
    date_step: DateStepSender,
    usage: UsageBook,
    contract: Contract,
) {
    let bind_addr = format!("0.0.0.0:{}", port);
    match TcpListener::bind(&bind_addr) {
        Ok(listener) => {
            info!("[HTTP-Status] Listening on {}", bind_addr);
            spawn_accept_loop(listener, status, date_step, usage, contract);
        }
        Err(e) => {
            error!(
                "[HTTP-Status] Failed to bind {}: {} — endpoint disabled for this run",
                bind_addr, e
            );
        }
    }
}

/// RAII guard releasing one in-flight-connection slot when dropped — INCLUDING
/// during a panic unwind (this crate does not set `panic = "abort"`, so `Drop`
/// still runs while unwinding). Without this, a plain `counter.fetch_sub(...)`
/// placed as the last statement after `handle_connection(...)` would be skipped if
/// `handle_connection` ever panicked (no panic path exists there today, but nothing
/// stops one being introduced later, e.g. a `.unwrap()` added during maintenance) —
/// permanently leaking that slot and, after enough panics, wedging the connection
/// cap shut forever. Constructing the guard BEFORE calling `handle_connection`
/// closes that gap.
struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Testable seam: given an already-bound listener, spawn the accept loop. Production
/// code goes through `start_http_status_server` (binds `0.0.0.0:port`); tests bind an
/// ephemeral `127.0.0.1:0` listener directly so they need no fixed port and no LAN
/// exposure.
///
/// Hardenings on top of the naive "one thread per connection" (#47 review):
/// - **Connection cap** (`MAX_CONCURRENT_CONNECTIONS`): a connection accepted while
///   already at the cap is closed immediately, never spawned — bounds worst-case
///   thread/memory usage under a connection flood (port scanner, misbehaving
///   client) instead of growing unboundedly.
/// - **Non-panicking spawn**: bare `thread::spawn` PANICS if the OS can't create a
///   thread. That panic would unwind the SINGLE accept-loop thread it runs in,
///   permanently disabling the endpoint for the rest of the process's life. Using
///   `thread::Builder::spawn` (which returns `Result`) lets a spawn failure just log
///   and drop that one connection — the accept loop itself keeps running.
/// - **Panic-safe slot release** (`InFlightGuard`): the in-flight slot releases via
///   `Drop`, so a future panic inside `handle_connection` can't leak it.
fn spawn_accept_loop(
    listener: TcpListener,
    status: Arc<RwLock<SyncStatus>>,
    date_step: DateStepSender,
    usage: UsageBook,
    contract: Contract,
) {
    let in_flight = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(conn) => {
                    // fetch_add returns the count BEFORE this connection — if it was
                    // already at the cap, this connection would push it over.
                    if in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_CONCURRENT_CONNECTIONS {
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        warn!(
                            "[HTTP-Status] At the {}-connection cap — dropping a new connection",
                            MAX_CONCURRENT_CONNECTIONS
                        );
                        continue; // `conn` drops here, closing the socket
                    }

                    let status = status.clone();
                    let date_step = date_step.clone();
                    let usage = usage.clone();
                    let contract = contract.clone();
                    let counter = in_flight.clone();
                    let spawned = thread::Builder::new()
                        .name("http-status-conn".into())
                        .spawn(move || {
                            // Constructed BEFORE handle_connection so its Drop
                            // releases the slot even if handle_connection panics.
                            let _guard = InFlightGuard { counter };
                            handle_connection(
                                conn,
                                &status,
                                date_step.as_ref(),
                                usage.as_deref(),
                                contract.as_deref(),
                            );
                        });
                    if let Err(e) = spawned {
                        // The thread never started, so no InFlightGuard was ever
                        // constructed to release the slot — do it here, or the cap
                        // would ratchet down permanently on every failed spawn.
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        warn!(
                            "[HTTP-Status] Failed to spawn connection handler thread: {} — dropping connection",
                            e
                        );
                    }
                }
                Err(e) => {
                    warn!("[HTTP-Status] Accept error: {}", e);
                }
            }
        }
    });
}

/// Handle a single connection. Read whatever the client sent, with a short read timeout so
/// a client that never sends anything can't wedge this thread forever. `POST /date/step`
/// (dsync#126) goes to [`handle_date_step`]; EVERY other request is answered with the
/// current status JSON, as before — the SAME bytes the named pipe sends
/// (`SyncStatus::to_json_bytes`), so the two transports can never drift apart.
fn handle_connection(
    mut stream: TcpStream,
    status: &Arc<RwLock<SyncStatus>>,
    date_step: Option<&mpsc::Sender<DateStepRequest>>,
    usage: Option<&UsageStore>,
    contract: Option<&ContractSource>,
) {
    let mut buf = [0u8; 1024];
    let n = read_request_head(&mut stream, &mut buf);

    // dsync#233: the rig-service contract's `/api/` paths. Every other path answers as before.
    match rig_contract::api_route(&buf[..n]) {
        ApiRoute::NotApi => {}
        ApiRoute::Status => {
            let (code, body) = contract_status(status, contract);
            write_response(&mut stream, code, &body);
            return;
        }
        ApiRoute::StateRefused => {
            let peer = stream.peer_addr().ok().map(|a| a.ip());
            info!(
                "[HTTP-Status] PUT /api/state from {:?} refused: {}",
                peer,
                rig_contract::NEVER_SWITCHED_OFF
            );
            let body = serde_json::json!({ "error": rig_contract::NEVER_SWITCHED_OFF });
            write_response(&mut stream, 400, body.to_string().as_bytes());
            return;
        }
        ApiRoute::WrongMethod => {
            let body = serde_json::json!({ "error": "use GET /api/status or PUT /api/state" });
            write_response(&mut stream, 405, body.to_string().as_bytes());
            return;
        }
        ApiRoute::NotFound => {
            let body = serde_json::json!({ "error": "dsync has no settings: not found" });
            write_response(&mut stream, 404, body.to_string().as_bytes());
            return;
        }
    }

    match ui_usage::route(&buf[..n]) {
        UsageRoute::None => {}
        UsageRoute::WrongMethod => {
            let body =
                date_step_trigger::refusal_body("use POST /ui-usage or GET /ui-usage/summary");
            write_response(&mut stream, 405, body.as_bytes());
            return;
        }
        UsageRoute::Record => {
            let (code, body) = handle_usage_post(&stream, &buf[..n], usage);
            write_response(&mut stream, code, body.as_bytes());
            return;
        }
        UsageRoute::Summary => {
            let (code, body) = match usage {
                Some(store) => (200, store.summary().to_string()),
                None => (
                    503,
                    date_step_trigger::refusal_body("no usage book in this process"),
                ),
            };
            write_response(&mut stream, code, body.as_bytes());
            return;
        }
    }

    match date_step_trigger::route(&buf[..n]) {
        Route::Status => {}
        Route::DateStepWrongMethod => {
            let body = date_step_trigger::refusal_body("use POST /date/step");
            write_response(&mut stream, 405, body.as_bytes());
            return;
        }
        Route::DateStep => {
            let (code, body) = handle_date_step(&stream, &buf[..n], date_step);
            write_response(&mut stream, code, body.as_bytes());
            return;
        }
    }

    let body = match status.read() {
        Ok(guard) => match guard.to_json_bytes() {
            Ok(bytes) => bytes,
            Err(e) => {
                error!("[HTTP-Status] Failed to serialize status: {}", e);
                write_response(&mut stream, 500, b"{}");
                return;
            }
        },
        Err(e) => {
            error!("[HTTP-Status] Status lock poisoned: {}", e);
            write_response(&mut stream, 500, b"{}");
            return;
        }
    };

    write_response(&mut stream, 200, &body);
}

/// dsync#126 — `POST /date/step`: refused unless the peer is loopback, the `Host` a loopback
/// name and the request carries the `X-Dsync-Step` header (403); otherwise the request goes to
/// the sync loop, whose answer is `202` (one coordinated step announced) or `409` (refused, with
/// the reason), or `503` when the loop does not take it in time — then the request is abandoned
/// and nothing is ever announced for it (`StepClaim::abandon`) — or `500` when the loop took it
/// and gave no answer (the outcome unknown).
fn handle_date_step(
    stream: &TcpStream,
    request: &[u8],
    date_step: Option<&mpsc::Sender<DateStepRequest>>,
) -> (u16, String) {
    let peer = stream.peer_addr().ok().map(|a| a.ip());
    if !peer.is_some_and(date_step_trigger::peer_allowed) {
        warn!(
            "[HTTP-Status] POST /date/step from {:?} refused: loopback only",
            peer
        );
        return (
            403,
            date_step_trigger::refusal_body("a date step is taken from loopback only"),
        );
    }
    if !date_step_trigger::has_loopback_host(request) {
        return (
            403,
            date_step_trigger::refusal_body("a date step needs a loopback Host"),
        );
    }
    if !date_step_trigger::has_step_header(request) {
        return (
            403,
            date_step_trigger::refusal_body(
                "a date step needs the X-Dsync-Step header (no web page can send it)",
            ),
        );
    }
    let Some(sender) = date_step else {
        return (
            503,
            date_step_trigger::refusal_body("no sync loop takes date-step requests here"),
        );
    };
    let (reply, answer) = mpsc::channel();
    let (req, claim) = DateStepRequest::new(reply);
    if sender.send(req).is_err() {
        return (
            503,
            date_step_trigger::refusal_body("the sync loop is not running"),
        );
    }
    // Not taken in time: abandoned (the loop will never act on it). Taken already: the loop is
    // acting on it, so its answer is awaited — a 503 must never hide an announced step.
    match date_step_trigger::await_answer(
        &answer,
        &claim,
        DATE_STEP_REPLY_TIMEOUT,
        DATE_STEP_TAKEN_TIMEOUT,
    ) {
        StepAnswer::Answered(outcome) => {
            if let DateStepOutcome::Refused { reason } = &outcome {
                info!("[HTTP-Status] POST /date/step refused: {}", reason);
            }
            date_step_trigger::outcome_response(&outcome)
        }
        StepAnswer::Abandoned => (
            503,
            date_step_trigger::refusal_body(
                "the sync loop did not take the request in time: nothing was announced",
            ),
        ),
        StepAnswer::TakenUnanswered => {
            warn!("[HTTP-Status] POST /date/step: the sync loop took it and gave no answer");
            (
                500,
                date_step_trigger::unknown_body(
                    "the sync loop took the request and gave no answer: whether a step was \
                     announced is unknown, read /status.date_step_trigger_last and the log",
                ),
            )
        }
    }
}

/// dsync#228 — `POST /ui-usage`: guarded like `POST /date/step` (loopback peer, loopback `Host`,
/// the `X-Dsync-Usage` header: 403), then the body's control is recorded (`204`; a bad body or id
/// is `400`; no book `503`).
fn handle_usage_post(
    stream: &TcpStream,
    request: &[u8],
    usage: Option<&UsageStore>,
) -> (u16, String) {
    let peer = stream.peer_addr().ok().map(|a| a.ip());
    if !peer.is_some_and(date_step_trigger::peer_allowed) {
        warn!(
            "[UI-Usage] POST /ui-usage from {:?} refused: loopback only",
            peer
        );
        return (
            403,
            date_step_trigger::refusal_body("usage is recorded from loopback only"),
        );
    }
    if !date_step_trigger::has_loopback_host(request) {
        warn!("[UI-Usage] POST /ui-usage refused: no loopback Host");
        return (
            403,
            date_step_trigger::refusal_body("usage needs a loopback Host"),
        );
    }
    if !date_step_trigger::has_header(request, ui_usage::USAGE_HEADER) {
        warn!("[UI-Usage] POST /ui-usage refused: no X-Dsync-Usage header");
        return (
            403,
            date_step_trigger::refusal_body("usage needs the X-Dsync-Usage header"),
        );
    }
    let Some(store) = usage else {
        return (
            503,
            date_step_trigger::refusal_body("no usage book in this process"),
        );
    };
    let (control, action) = match ui_usage::parse_post(request) {
        Ok(v) => v,
        Err(e) => {
            warn!("[UI-Usage] POST /ui-usage refused: {}", e);
            return (400, date_step_trigger::refusal_body(&e));
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    match store.record(&control, &action, now) {
        Ok(()) => (204, String::new()),
        Err(e) => {
            warn!("[UI-Usage] POST /ui-usage refused: {}", e);
            (400, date_step_trigger::refusal_body(&e))
        }
    }
}

/// The whole request head must arrive within this (one deadline, not per read: a client
/// dripping a byte at a time must not hold a connection slot for minutes).
const REQUEST_HEAD_DEADLINE: Duration = Duration::from_secs(2);

/// Read until the request head is complete (the blank line after the headers, `\r\n\r\n` or a
/// bare `\n\n`), the buffer is full, the peer closes or [`REQUEST_HEAD_DEADLINE`] passes
/// (dsync#233 review: a request line split across packets must still route, or `GET /api/config`
/// would get the status with 200). A request whose first packet already holds the head is read
/// exactly as before (one read).
fn read_request_head(stream: &mut TcpStream, buf: &mut [u8]) -> usize {
    let deadline = std::time::Instant::now() + REQUEST_HEAD_DEADLINE;
    let mut n = 0;
    while n < buf.len() {
        let Some(left) = deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        if stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
        let head = &buf[..n];
        if head.windows(4).any(|w| w == b"\r\n\r\n") || head.windows(2).any(|w| w == b"\n\n") {
            break;
        }
    }
    n
}

/// dsync#233 — `GET /api/status`: the status snapshot with the contract fields.
fn contract_status(
    status: &Arc<RwLock<SyncStatus>>,
    contract: Option<&ContractSource>,
) -> (u16, Vec<u8>) {
    let ctx = match contract {
        Some(c) => c.context(),
        None => ContractContext {
            run_id: String::new(),
            loop_state: LoopState::Running,
            machine: rig_contract::Machine {
                name: None,
                addresses: Vec::new(),
            },
            machine_problems: Vec::new(),
            rtc: None,
        },
    };
    // The lock is held only to copy the snapshot; the envelope is built after it is released.
    let snapshot = match status.read() {
        Ok(guard) => guard.clone(),
        Err(e) => {
            error!("[HTTP-Status] Status lock poisoned: {}", e);
            return (500, b"{}".to_vec());
        }
    };
    match rig_contract::envelope(&snapshot, &ctx) {
        Ok(body) => (200, body),
        Err(e) => {
            error!(
                "[HTTP-Status] Failed to serialize the contract status: {}",
                e
            );
            (500, b"{}".to_vec())
        }
    }
}

fn write_response(stream: &mut TcpStream, code: u16, body: &[u8]) {
    let reason = match code {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        code,
        reason,
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deep-review finding (post-#48-review hardening): `InFlightGuard` exists
    /// specifically so a panic inside `handle_connection` can't permanently leak a
    /// connection-cap slot. Prove the mechanism directly — construct the guard,
    /// panic while it's alive, and confirm the counter still released.
    #[test]
    fn test_in_flight_guard_releases_slot_even_on_panic() {
        let counter = Arc::new(AtomicUsize::new(1)); // simulate one in-flight slot
        let counter_for_closure = counter.clone();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = InFlightGuard {
                counter: counter_for_closure,
            };
            panic!("simulated handler panic while a connection slot is held");
        }));

        assert!(result.is_err(), "the panic should have propagated");
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "InFlightGuard must release its slot even when the guarded code panics"
        );
    }

    fn locked_status() -> Arc<RwLock<SyncStatus>> {
        let status = SyncStatus {
            is_locked: true,
            mode: "LOCK".to_string(),
            offset_ns: 1234,
            ntp_offset_us: -150,
            ..Default::default()
        };
        Arc::new(RwLock::new(status))
    }

    /// #47: the HTTP endpoint must serve BYTE-IDENTICAL JSON to what the named pipe
    /// emits — i.e. `SyncStatus::to_json_bytes()`, the one shared serialization. This
    /// is the RED test: at this point `handle_connection` always answers `{}`, so it
    /// fails on the body comparison (not on connectivity — the request/response
    /// plumbing itself already works).
    #[test]
    fn test_http_status_endpoint_serves_same_json_as_pipe_payload() {
        let status = locked_status();
        let expected = status
            .read()
            .expect("read status")
            .to_json_bytes()
            .expect("serialize status");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local_addr").port();
        spawn_accept_loop(listener, status, None, None, None);

        let mut conn = TcpStream::connect(("127.0.0.1", port)).expect("connect to status endpoint");
        conn.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        conn.write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("write request");

        let mut response = Vec::new();
        conn.read_to_end(&mut response).expect("read response");
        let response = String::from_utf8(response).expect("response is valid utf8");

        let (headers, body) = response
            .split_once("\r\n\r\n")
            .expect("well-formed HTTP response (headers + body)");
        assert!(
            headers.starts_with("HTTP/1.1 200"),
            "expected 200 OK, got headers: {}",
            headers
        );
        assert!(
            headers
                .to_lowercase()
                .contains("content-type: application/json"),
            "expected JSON content-type, got headers: {}",
            headers
        );

        // The body must be byte-identical to the SAME serialization the named pipe
        // uses (SyncStatus::to_json_bytes) — no separate ad-hoc JSON building for
        // HTTP (the "one implementation, two consumers" requirement from #47).
        assert_eq!(
            body.as_bytes(),
            expected.as_slice(),
            "HTTP status body must match the pipe's SyncStatus::to_json_bytes() payload exactly"
        );
    }

    #[test]
    fn test_start_http_status_server_bind_failure_does_not_panic() {
        // Occupy a port, then try to start the server on the SAME port — bind must
        // fail gracefully (logged, no server thread), never panic the caller.
        let blocker = TcpListener::bind("127.0.0.1:0").expect("bind blocker");
        let port = blocker.local_addr().expect("local_addr").port();

        let status = Arc::new(RwLock::new(SyncStatus::default()));
        // Bind on the SAME port via 127.0.0.1 explicitly is not what production code
        // does (it binds 0.0.0.0), but occupying the port on 0.0.0.0 across all
        // interfaces is the scenario we care about proving doesn't panic — reuse the
        // already-bound `blocker` port number against start_http_status_server.
        start_http_status_server(status, port, None, None, None);
        // No assertion beyond "did not panic" — a bind failure is logged and the
        // function returns normally.
        drop(blocker);
    }

    /// #47 review finding: `spawn_accept_loop` used to spawn ONE unbounded OS thread
    /// per accepted connection with no cap. Under a connection flood (port scanner,
    /// misbehaving client), that risks exhausting the process's thread limit — and
    /// since the un-capped code used a bare `thread::spawn` (which PANICS if the OS
    /// can't create a thread), the panic would unwind and kill the single accept-loop
    /// thread, permanently disabling the endpoint for the rest of the process's life.
    ///
    /// RED: proves the cap actually rejects a connection beyond
    /// `MAX_CONCURRENT_CONNECTIONS` (closes it immediately, no response written)
    /// rather than queuing/serving it — this fails against the un-capped code because
    /// every connection gets served.
    #[test]
    fn test_connection_cap_rejects_connections_beyond_the_limit() {
        let status = Arc::new(RwLock::new(SyncStatus::default()));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local_addr").port();
        spawn_accept_loop(listener, status, None, None, None);

        // Hold MAX_CONCURRENT_CONNECTIONS connections open. Each server-side handler
        // thread blocks on its 2s read timeout (we never write anything), so the
        // in-flight count stays elevated for the duration of this test.
        let mut held: Vec<TcpStream> = Vec::new();
        for i in 0..MAX_CONCURRENT_CONNECTIONS {
            let conn = TcpStream::connect(("127.0.0.1", port))
                .unwrap_or_else(|e| panic!("connect #{} under the cap failed: {}", i, e));
            held.push(conn);
        }
        // Give the single accept-loop thread time to actually accept() each of the
        // above (TCP connect() completes via the kernel backlog before accept() does)
        // and bump the in-flight counter for all of them.
        thread::sleep(Duration::from_millis(300));

        // One more, over the cap, must be rejected: the accept loop closes it
        // immediately without ever spawning a handler or writing a response.
        let mut over_cap = TcpStream::connect(("127.0.0.1", port)).expect("connect over the cap");
        over_cap
            .set_read_timeout(Some(Duration::from_millis(800)))
            .expect("set read timeout");
        let mut buf = [0u8; 16];
        match over_cap.read(&mut buf) {
            Ok(0) => {} // closed cleanly with no bytes — rejected, exactly as expected
            other => panic!(
                "expected the over-cap connection to be closed with no response, got {:?}",
                other
            ),
        }

        drop(held);
    }

    /// dsync#126 — send one raw request to a test server, return (headers, body).
    fn exchange(port: u16, raw: &[u8]) -> (String, String) {
        let mut conn = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        conn.write_all(raw).expect("write request");
        let mut response = Vec::new();
        conn.read_to_end(&mut response).expect("read response");
        let response = String::from_utf8(response).expect("utf8");
        let (headers, body) = response.split_once("\r\n\r\n").expect("headers + body");
        (headers.to_string(), body.to_string())
    }

    /// A test server whose "sync loop" takes every date-step request and answers it with
    /// `outcome` (`None`: it never takes the request, like a loop blocked past the timeout).
    fn server_with_loop(outcome: Option<DateStepOutcome>) -> u16 {
        let (tx, rx) = date_step_trigger::channel();
        thread::spawn(move || {
            let mut kept = Vec::new();
            for req in rx {
                match outcome.clone() {
                    Some(o) => {
                        assert!(req.take(), "the loop takes a pending request");
                        let _ = req.reply.send(o);
                    }
                    None => kept.push(req), // never taken, never answered
                }
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local_addr").port();
        spawn_accept_loop(listener, locked_status(), Some(tx), None, None);
        port
    }

    /// A test server whose "sync loop" takes every date-step request and drops it unanswered
    /// (a loop that unwound while acting on it).
    fn server_with_loop_that_drops_taken_requests() -> u16 {
        let (tx, rx) = date_step_trigger::channel();
        thread::spawn(move || {
            for req in rx {
                assert!(req.take(), "the loop takes a pending request");
                drop(req);
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local_addr").port();
        spawn_accept_loop(listener, locked_status(), Some(tx), None, None);
        port
    }

    const POST_STEP: &[u8] = b"POST /date/step HTTP/1.1\r\nHost: 127.0.0.1:8898\r\nX-Dsync-Step: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[test]
    fn a_loopback_post_date_step_reaches_the_sync_loop_and_answers_202_126() {
        let port = server_with_loop(Some(DateStepOutcome::Accepted {
            amount_ns: 247_297_000,
            land_ptp_ns: 42_000_000_000,
            due_in_ms: 10_000,
            seq: 6,
        }));
        let (headers, body) = exchange(port, POST_STEP);
        assert!(headers.starts_with("HTTP/1.1 202 Accepted"), "{headers}");
        let v: serde_json::Value = serde_json::from_str(&body).expect("JSON body");
        assert_eq!(v["accepted"], true, "{body}");
        assert_eq!(v["amount_ns"], 247_297_000, "{body}");
        assert_eq!(v["land_ptp_ns"], 42_000_000_000_i64, "{body}");
        assert_eq!(v["seq"], 6, "{body}");
    }

    #[test]
    fn a_refused_date_step_is_409_with_the_reason_and_never_accepted_126() {
        let port = server_with_loop(Some(DateStepOutcome::Refused {
            reason: "the fleet is not behind UTC".to_string(),
        }));
        let (headers, body) = exchange(port, POST_STEP);
        assert!(headers.starts_with("HTTP/1.1 409 Conflict"), "{headers}");
        let v: serde_json::Value = serde_json::from_str(&body).expect("JSON body");
        assert_eq!(v["accepted"], false, "{body}");
        assert_eq!(v["reason"], "the fleet is not behind UTC", "{body}");
    }

    #[test]
    fn a_sync_loop_that_does_not_answer_is_503_never_accepted_126() {
        let port = server_with_loop(None);
        let (headers, body) = exchange(port, POST_STEP);
        assert!(
            headers.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{headers}"
        );
        assert!(body.contains(r#""accepted":false"#), "{body}");
        // No loop wired at all: 503 too.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local_addr").port();
        spawn_accept_loop(listener, locked_status(), None, None, None);
        let (headers, _) = exchange(port, POST_STEP);
        assert!(headers.starts_with("HTTP/1.1 503"), "{headers}");
    }

    #[test]
    fn a_taken_request_left_unanswered_is_500_unknown_never_the_503_of_nothing_announced_126() {
        let port = server_with_loop_that_drops_taken_requests();
        let (headers, body) = exchange(port, POST_STEP);
        assert!(
            headers.starts_with("HTTP/1.1 500 Internal Server Error"),
            "{headers}"
        );
        let v: serde_json::Value = serde_json::from_str(&body).expect("JSON body");
        assert!(v["accepted"].is_null(), "unknown, not refused: {body}");
        assert!(
            v["reason"]
                .as_str()
                .is_some_and(|r| r.contains("date_step_trigger_last")),
            "{body}"
        );
    }

    #[test]
    fn the_step_route_wants_post_and_every_other_request_still_gets_the_status_126() {
        let status = locked_status();
        let expected = status
            .read()
            .expect("read status")
            .to_json_bytes()
            .expect("serialize status");
        // A loop that would accept: a GET must never reach it.
        let port = server_with_loop(Some(DateStepOutcome::Accepted {
            amount_ns: 1,
            land_ptp_ns: 1,
            due_in_ms: 1,
            seq: 1,
        }));
        let (headers, body) = exchange(
            port,
            b"GET /date/step HTTP/1.1\r\nConnection: close\r\n\r\n",
        );
        assert!(
            headers.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "{headers}"
        );
        assert!(body.contains(r#""accepted":false"#), "{body}");
        for raw in [
            &b"GET /status HTTP/1.1\r\nConnection: close\r\n\r\n"[..],
            &b"POST /status HTTP/1.1\r\nConnection: close\r\n\r\n"[..],
            &b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n"[..],
        ] {
            let (headers, body) = exchange(port, raw);
            assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
            assert_eq!(body.as_bytes(), expected.as_slice(), "the status JSON");
        }
    }

    #[test]
    fn a_step_request_without_the_step_header_is_403_and_never_reaches_the_loop_126() {
        // A loop that would accept: a request without the header must never reach it.
        let port = server_with_loop(Some(DateStepOutcome::Accepted {
            amount_ns: 1,
            land_ptp_ns: 1,
            due_in_ms: 1,
            seq: 1,
        }));
        let (headers, body) = exchange(
            port,
            b"POST /date/step HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        assert!(headers.starts_with("HTTP/1.1 403 Forbidden"), "{headers}");
        assert!(body.contains(r#""accepted":false"#), "{body}");
        assert!(body.contains("X-Dsync-Step"), "{body}");
    }

    #[test]
    fn a_step_request_naming_another_host_is_403_and_never_reaches_the_loop_126() {
        let port = server_with_loop(Some(DateStepOutcome::Accepted {
            amount_ns: 1,
            land_ptp_ns: 1,
            due_in_ms: 1,
            seq: 1,
        }));
        let (headers, body) = exchange(
            port,
            b"POST /date/step HTTP/1.1\r\nHost: strih.lan:8898\r\nX-Dsync-Step: 1\r\nConnection: close\r\n\r\n",
        );
        assert!(headers.starts_with("HTTP/1.1 403 Forbidden"), "{headers}");
        assert!(body.contains("loopback Host"), "{body}");
    }

    /// dsync#228 — a server with a usage book in a temp dir.
    fn usage_server() -> (u16, Arc<UsageStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(UsageStore::load(Some(dir.path().join("ui-usage.json"))));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        spawn_accept_loop(listener, locked_status(), None, Some(store.clone()), None);
        (port, store, dir)
    }

    fn usage_post(control: &str, host: &str, header: bool) -> Vec<u8> {
        let body = format!("{{\"control\":\"{}\",\"action\":\"click\"}}", control);
        format!(
            "POST /ui-usage HTTP/1.1\r\nHost: {}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            host,
            if header { "X-Dsync-Usage: 1\r\n" } else { "" },
            body.len(),
            body
        )
        .into_bytes()
    }

    #[test]
    fn a_tray_click_posted_on_loopback_shows_in_the_summary_228() {
        let (port, _store, dir) = usage_server();
        for _ in 0..2 {
            let (headers, _) =
                exchange(port, &usage_post("restart_service", "127.0.0.1:8898", true));
            assert!(headers.starts_with("HTTP/1.1 204"), "{headers}");
        }
        let (headers, body) = exchange(
            port,
            b"GET /ui-usage/summary HTTP/1.1\r\nHost: dsg.lan:8898\r\nConnection: close\r\n\r\n",
        );
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["controls"]["restart_service"]["count"], 2);
        assert_eq!(v["controls"]["restart_service"]["distinct_days"], 1);
        assert!(dir.path().join("ui-usage.json").exists());
    }

    #[test]
    fn a_usage_post_without_the_header_or_a_loopback_host_or_with_a_bad_id_is_refused_228() {
        let (port, store, _dir) = usage_server();
        let (h, b) = exchange(port, &usage_post("quit", "127.0.0.1", false));
        assert!(h.starts_with("HTTP/1.1 403"), "{h}");
        assert!(b.contains("X-Dsync-Usage"), "{b}");
        let (h, _) = exchange(port, &usage_post("quit", "evil.example", true));
        assert!(h.starts_with("HTTP/1.1 403"), "{h}");
        let (h, _) = exchange(port, &usage_post("Not An Id", "localhost", true));
        assert!(h.starts_with("HTTP/1.1 400"), "{h}");
        let (h, _) = exchange(
            port,
            b"GET /ui-usage HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        assert!(h.starts_with("HTTP/1.1 405"), "{h}");
        assert_eq!(store.summary()["controls"], serde_json::json!({}));
    }

    #[test]
    fn the_status_route_is_unchanged_beside_the_usage_routes_228() {
        let (port, _store, _dir) = usage_server();
        let (h, body) = exchange(port, b"GET /status HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(h.starts_with("HTTP/1.1 200 OK"), "{h}");
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["mode"], "LOCK");
    }

    /// dsync#233 — a test server with the contract source (`heartbeat`, `machine.json` text).
    fn contract_server(
        heartbeat: Option<Arc<LoopHeartbeat>>,
        identity: Option<&str>,
    ) -> (u16, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let identity_file = dir.path().join("machine.json");
        if let Some(text) = identity {
            std::fs::write(&identity_file, text).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        let source = ContractSource {
            run_id: "run-1".to_string(),
            heartbeat,
            machine: Some(serde_json::json!({"name": "fohabl", "addresses": ["10.77.8.21"]})),
            identity_file,
            started: std::time::Instant::now(),
            rtc: true,
        };
        spawn_accept_loop(
            listener,
            locked_status(),
            None,
            None,
            Some(Arc::new(source)),
        );
        (port, dir)
    }

    fn running_heartbeat() -> Arc<LoopHeartbeat> {
        let h = Arc::new(LoopHeartbeat::new());
        h.beat();
        h
    }

    #[test]
    fn api_status_is_the_status_with_the_contract_fields_233() {
        let (port, _dir) = contract_server(Some(running_heartbeat()), None);
        let (h, body) = exchange(
            port,
            b"GET /api/status HTTP/1.1\r\nConnection: close\r\n\r\n",
        );
        assert!(h.starts_with("HTTP/1.1 200 OK"), "{h}");
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        let plain: serde_json::Value =
            serde_json::from_slice(&locked_status().read().unwrap().to_json_bytes().unwrap())
                .unwrap();
        for (k, val) in plain.as_object().unwrap() {
            assert_eq!(v.get(k), Some(val), "field {k} kept");
        }
        assert_eq!(v["app"], "dsync");
        assert_eq!(v["run_id"], "run-1");
        assert_eq!(v["health"], "ok");
        assert_eq!(v["problems"], serde_json::json!([]));
        assert_eq!(v["contract"], 2);
        assert_eq!(
            v["machine"],
            serde_json::json!({"name": "fohabl", "addresses": ["10.77.8.21"]})
        );
        assert_eq!(v["state"], "on");
        assert_eq!(v["switchable"], false);
        // dsync#237: present exactly where this machine has an RTC to keep; the keeper is
        // whichever time service runs here (a CI runner may run chronyd).
        match crate::rtc_sync::detect_keeper() {
            Some(keeper) => {
                assert_eq!(v["rtc"]["keeper"], keeper.name());
                let offset = &v["rtc"]["offset_s"];
                assert!(offset.is_i64(), "a readable RTC gives a number: {offset}");
            }
            None => assert!(v.get("rtc").is_none(), "{}", v["rtc"]),
        }
    }

    #[test]
    fn the_mediabox_identity_file_names_the_machine_on_the_wire_233() {
        let (port, _dir) = contract_server(
            Some(running_heartbeat()),
            Some(
                r#"{"name": "mediabox-besiedka-snv", "venue": "snv", "addresses": ["10.77.8.40"]}"#,
            ),
        );
        let (_, body) = exchange(
            port,
            b"GET /api/status HTTP/1.1\r\nConnection: close\r\n\r\n",
        );
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["machine"]["name"], "mediabox-besiedka-snv");
        assert_eq!(v["machine"]["addresses"], serde_json::json!(["10.77.8.40"]));
    }

    #[test]
    fn a_stopped_sync_loop_is_bad_on_the_wire_233() {
        let stale = Arc::new(LoopHeartbeat::last_beat_ago(Duration::from_secs(10)));
        let (port, _dir) = contract_server(Some(stale), None);
        let (_, body) = exchange(
            port,
            b"GET /api/status HTTP/1.1\r\nConnection: close\r\n\r\n",
        );
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["health"], "bad");
        assert!(v["problems"][0]
            .as_str()
            .unwrap()
            .starts_with("the sync loop stopped"));
    }

    #[test]
    fn dsync_has_no_settings_so_config_schema_sources_are_404_233() {
        let (port, _dir) = contract_server(None, None);
        for path in ["/api/config", "/api/schema", "/api/sources"] {
            let raw = format!("GET {path} HTTP/1.1\r\nConnection: close\r\n\r\n");
            let (h, body) = exchange(port, raw.as_bytes());
            assert!(h.starts_with("HTTP/1.1 404 Not Found"), "{path}: {h}");
            assert!(body.contains("\"error\""), "{path}: {body}");
        }
    }

    #[test]
    fn put_api_state_is_refused_dsync_is_the_clock_233() {
        let (port, _dir) = contract_server(None, None);
        let (h, body) = exchange(
            port,
            b"PUT /api/state HTTP/1.1\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"state\":\"off\"}",
        );
        assert!(h.starts_with("HTTP/1.1 400"), "{h}");
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(
            v,
            serde_json::json!({"error": "dsync is the clock: never switched off"})
        );
    }

    #[test]
    fn the_old_status_paths_keep_the_pipe_bytes_beside_the_contract_233() {
        let (port, _dir) = contract_server(Some(running_heartbeat()), None);
        let expected =
            String::from_utf8(locked_status().read().unwrap().to_json_bytes().unwrap()).unwrap();
        for path in ["/status", "/"] {
            let raw = format!("GET {path} HTTP/1.1\r\nConnection: close\r\n\r\n");
            let (h, body) = exchange(port, raw.as_bytes());
            assert!(h.starts_with("HTTP/1.1 200 OK"), "{path}: {h}");
            assert_eq!(body, expected, "{path}");
        }
    }

    #[test]
    fn an_unreadable_identity_file_or_a_bad_config_machine_is_warn_on_the_wire_233() {
        let dir = tempfile::tempdir().unwrap();
        let identity_file = dir.path().join("machine.json");
        std::fs::create_dir(&identity_file).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let source = ContractSource {
            run_id: "r".to_string(),
            heartbeat: Some(running_heartbeat()),
            machine: Some(serde_json::json!({"name": 7})),
            identity_file,
            started: std::time::Instant::now(),
            rtc: false,
        };
        spawn_accept_loop(
            listener,
            locked_status(),
            None,
            None,
            Some(Arc::new(source)),
        );
        let (_, body) = exchange(
            port,
            b"GET /api/status HTTP/1.1\r\nConnection: close\r\n\r\n",
        );
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(v["health"], "warn");
        let problems: Vec<&str> = v["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("cannot be read"), "{problems:?}");
        assert!(
            problems[1].starts_with("machine in config.json is not valid"),
            "{problems:?}"
        );
        assert_eq!(v["machine"]["name"], serde_json::Value::Null);
    }

    #[test]
    fn a_request_line_split_across_packets_still_routes_233() {
        let (port, _dir) = contract_server(None, None);
        let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        conn.set_nodelay(true).unwrap();
        conn.write_all(b"GET /api/con").unwrap();
        conn.flush().unwrap();
        thread::sleep(Duration::from_millis(200));
        conn.write_all(b"fig HTTP/1.1\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = Vec::new();
        conn.read_to_end(&mut response).unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 404 Not Found"), "{response}");
    }

    #[test]
    fn a_client_dripping_its_request_is_cut_at_the_head_deadline_233() {
        let (port, _dir) = contract_server(None, None);
        let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        conn.set_nodelay(true).unwrap();
        let start = std::time::Instant::now();
        // One byte every 300 ms, never ending the head: the server must answer (as an unrouted
        // request) by the 2 s head deadline, not wait 2 s per byte.
        let writer = thread::spawn({
            let mut w = conn.try_clone().unwrap();
            move || {
                for b in b"GET /statusxxxxxxxxxxxxxxxxxxxx" {
                    if w.write_all(&[*b]).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(300));
                }
            }
        });
        let mut response = Vec::new();
        let _ = conn.read_to_end(&mut response);
        let took = start.elapsed();
        assert!(
            took < Duration::from_millis(3500),
            "answered after {took:?}"
        );
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"));
        let _ = writer.join();
    }

    #[test]
    fn a_head_ended_by_bare_newlines_is_answered_at_once_233() {
        let (port, _dir) = contract_server(None, None);
        let start = std::time::Instant::now();
        let (h, _) = exchange(port, b"GET /api/schema HTTP/1.1\nConnection: close\n\n");
        assert!(h.starts_with("HTTP/1.1 404"), "{h}");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
    }
}
