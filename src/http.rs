//! Local HTTP server exposing the MCP "Streamable HTTP" transport at
//! `http://127.0.0.1:<port>/mcp` (JSON responses only), plus `/status`.

use crate::mcp;
use crate::peer::{self, Peer};
use crate::state::{Session, Shared};
use serde_json::{Value, json};
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime};
use tiny_http::{Header, Method, Request, Response, Server};

pub const SESSION_HEADER: &str = "Mcp-Session-Id";

/// Far more than the longest text `type_text` accepts.
const MAX_BODY: usize = 1 << 20;
/// Calls handled at the same time; each waiting agent takes one.
const MAX_CALLS: usize = 64;
/// More for messages that are answered at once, so that agents can still
/// cancel a request or release control when all calls are taken.
const RESERVED: usize = 16;

/// Counts a message as being handled until it's dropped.
struct Slot<'a> {
    used: &'a AtomicUsize,
    /// Taken from the reserve: only for messages that don't take long.
    reserved: bool,
}

impl<'a> Slot<'a> {
    fn take(used: &'a AtomicUsize) -> Option<Self> {
        let before = used.fetch_add(1, Ordering::SeqCst);
        // Counted either way, so dropping it is always right.
        let slot = Slot {
            used,
            reserved: before >= MAX_CALLS,
        };
        (before < MAX_CALLS + RESERVED).then_some(slot)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.used.fetch_sub(1, Ordering::SeqCst);
    }
}

fn new_session_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut out = String::new();
    for _ in 0..2 {
        // RandomState is seeded from OS randomness.
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        h.write_u128(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        out += &format!("{:016x}", h.finish());
    }
    out
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn get_header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn json_response(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(header("Content-Type", "application/json"))
}

/// Bind the server. Fails if the port is taken (usually: already running).
pub fn bind(port: u16) -> Result<Server, String> {
    Server::http(("127.0.0.1", port)).map_err(|e| e.to_string())
}

pub fn spawn(server: Server, shared: Arc<Shared>, port: u16) {
    let server = Arc::new(server);
    std::thread::Builder::new()
        .name("http".into())
        .spawn(move || {
            for req in server.incoming_requests() {
                let shared = shared.clone();
                // tool calls may block for a long time (request_control waits)
                std::thread::spawn(move || handle(req, &shared, port));
            }
        })
        .expect("spawn http thread");
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
}

/// Splits `host[:port]`, where host may be a bracketed IPv6 address.
fn split_host_port(s: &str) -> (&str, Option<&str>) {
    match s.rfind(':') {
        Some(i) if !s[i..].contains(']') => (&s[..i], Some(&s[i + 1..])),
        _ => (s, None),
    }
}

/// The `Host` header must name this server exactly (defeats DNS rebinding).
fn host_allowed(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else { return true };
    let (name, p) = split_host_port(host);
    is_loopback(name) && p.and_then(|p| p.parse::<u16>().ok()) == Some(port)
}

/// Requests from web pages carry an `Origin`; only local pages are accepted.
/// The host is compared exactly, so `http://localhost.example.com` is refused.
fn origin_allowed(origin: Option<&str>) -> bool {
    let Some(origin) = origin else { return true };
    let Some(rest) = origin
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("http://"))
        .map(|_| &origin[7..])
    else {
        return false;
    };
    let (name, p) = split_host_port(rest);
    is_loopback(name) && p.is_none_or(|p| p.parse::<u16>().is_ok())
}

/// A browser can only POST `application/json` cross-origin after a CORS
/// preflight, which this server never approves.
fn is_json(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| {
        ct.split(';')
            .next()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
    })
}

/// Answer a request without having read its body.
fn refuse(req: Request, status: u16, why: &str) {
    let resp = Response::from_string(why).with_status_code(status);
    // tiny_http skips an unread body by allocating all of its declared size.
    // For an absurd size that would abort the app, so leave the connection
    // hanging instead of letting tiny_http clean it up.
    const MAX_SKIP: usize = 64 << 20;
    if req.body_length().is_some_and(|len| len > MAX_SKIP) {
        std::mem::forget(req.upgrade("none", resp));
    } else {
        let _ = req.respond(resp);
    }
}

fn handle(mut req: Request, shared: &Shared, port: u16) {
    if !host_allowed(get_header(&req, "Host"), port) || !origin_allowed(get_header(&req, "Origin"))
    {
        return refuse(req, 403, "forbidden");
    }
    let client = req.remote_addr().copied();
    match peer::look_up(client, port) {
        Peer::SameUser | Peer::Unknown => {}
        Peer::OtherUser => {
            return refuse(
                req,
                403,
                "this Deskbell belongs to another user account on this computer; \
                 to use your own, choose a different port in its settings",
            );
        }
        Peer::Gone => {
            return refuse(
                req,
                403,
                "can't tell which user account this connection comes from",
            );
        }
    }
    let path = req.url().split('?').next().unwrap_or("").to_string();
    let method = req.method().clone();
    match (method, path.as_str()) {
        (Method::Get, "/status") => {
            let _ = req.respond(json_response(200, &status_json(shared)));
        }
        (Method::Post, "/mcp") => {
            if !is_json(get_header(&req, "Content-Type")) {
                return refuse(req, 415, "Content-Type must be application/json");
            }
            let Some(slot) = Slot::take(&shared.calls_in_progress) else {
                return refuse(req, 503, "too many calls at the same time");
            };
            if req.body_length().is_some_and(|len| len > MAX_BODY) {
                return refuse(req, 413, "request too large");
            }
            let mut body = String::new();
            // A chunked body doesn't declare its size.
            let mut limited = req.as_reader().take(MAX_BODY as u64 + 1);
            if limited.read_to_string(&mut body).is_err() {
                return refuse(req, 400, "bad body");
            }
            if body.len() > MAX_BODY {
                return refuse(req, 413, "request too large");
            }
            let session = get_header(&req, SESSION_HEADER).map(str::to_string);
            let connected = || peer::is_connected(client, port);
            let (status, out, new_session) =
                handle_mcp_post(shared, session, &body, slot.reserved, &connected);
            let mut resp = match out {
                Some(v) => json_response(status, &v),
                None => Response::from_string("").with_status_code(status),
            };
            if let Some(s) = new_session {
                resp = resp.with_header(header(SESSION_HEADER, &s));
            }
            let _ = req.respond(resp);
        }
        (Method::Delete, "/mcp") => {
            if let Some(s) = get_header(&req, SESSION_HEADER).map(str::to_string) {
                shared.sessions.lock().unwrap().remove(&s);
                shared.with(|b, now| b.forget(&s, now));
            }
            let _ = req.respond(Response::from_string("").with_status_code(200));
        }
        (Method::Get, "/mcp") => {
            // We don't offer a server->client SSE stream.
            refuse(req, 405, "");
        }
        _ => {
            refuse(req, 404, "not found");
        }
    }
}

/// Returns (http status, body, newly created session id).
fn handle_mcp_post(
    shared: &Shared,
    session: Option<String>,
    body: &str,
    quick_only: bool,
    connected: &dyn Fn() -> bool,
) -> (u16, Option<Value>, Option<String>) {
    let msg: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            return (
                400,
                Some(mcp::rpc_error(
                    &Value::Null,
                    -32700,
                    &format!("Parse error: {e}"),
                )),
                None,
            );
        }
    };
    if msg.is_array() {
        return (
            400,
            Some(mcp::rpc_error(
                &Value::Null,
                -32600,
                "JSON-RPC batches are not supported",
            )),
            None,
        );
    }

    if quick_only && mcp::can_take_long(&msg) {
        let id = msg.get("id").unwrap_or(&Value::Null);
        let error = mcp::rpc_error(id, -32000, "too many calls at the same time");
        return (503, Some(error), None);
    }

    if msg.get("method").and_then(Value::as_str) == Some("initialize") {
        let id = new_session_id();
        let client_name = msg
            .pointer("/params/clientInfo/title")
            .or_else(|| msg.pointer("/params/clientInfo/name"))
            .and_then(Value::as_str)
            .map(|n| mcp::clean_label(n, mcp::MAX_AGENT_CHARS))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Unknown agent".into());
        shared.add_session(id.clone(), Session::new(client_name));
        let resp = mcp::handle(shared, &id, &msg, connected);
        return (200, resp, Some(id));
    }

    let Some(session) = session else {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        return (
            400,
            Some(mcp::rpc_error(
                &id,
                -32600,
                "Missing Mcp-Session-Id header; send initialize first",
            )),
            None,
        );
    };
    let known = match shared.sessions.lock().unwrap().get_mut(&session) {
        Some(s) => {
            s.last_used = Instant::now();
            true
        }
        None => false,
    };
    if !known {
        // Spec: unknown session -> 404, client must re-initialize.
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        return (
            404,
            Some(mcp::rpc_error(&id, -32001, "Session not found")),
            None,
        );
    }
    match mcp::handle(shared, &session, &msg, connected) {
        Some(v) => (200, Some(v), None),
        None => (202, None, None),
    }
}

fn status_json(shared: &Shared) -> Value {
    let hardware = shared.hardware_detection();
    let (hw_total, injected_total) = crate::hook::totals();
    shared.with(|b, now| {
        json!({
            "holder": b.holder().map(|l| json!({
                "agent": l.agent, "task": l.task,
                "remaining_secs": l.expires_at.saturating_duration_since(now).as_secs(),
            })),
            "queue": b.queue().iter().map(|r| json!({ "agent": r.agent, "task": r.task })).collect::<Vec<_>>(),
            "auto_grant_in_secs": b.auto_grant_in(now).map(|d| d.as_secs()),
            "cursor": b.cursor(),
            "fullscreen": b.fullscreen(),
            "detection": if hardware { "hardware" } else { "movement" },
            "input_events": { "physical": hw_total, "software": injected_total },
        })
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn host_must_be_this_server() {
        for ok in [
            "127.0.0.1:47321",
            "localhost:47321",
            "LOCALHOST:47321",
            "[::1]:47321",
        ] {
            assert!(host_allowed(Some(ok), 47321), "{ok}");
        }
        assert!(host_allowed(None, 47321));
        for bad in [
            "127.0.0.1:1",
            "127.0.0.1",
            "evil.com:47321",
            "localhost.evil.com:47321",
            "127.0.0.1.nip.io:47321",
        ] {
            assert!(!host_allowed(Some(bad), 47321), "{bad}");
        }
    }

    #[test]
    fn origin_must_be_a_local_page() {
        for ok in [
            "http://localhost",
            "http://127.0.0.1:3000",
            "http://[::1]:8080",
            "HTTP://LocalHost",
        ] {
            assert!(origin_allowed(Some(ok)), "{ok}");
        }
        assert!(origin_allowed(None));
        for bad in [
            "http://localhost.evil.com",
            "http://127.0.0.1.nip.io",
            "http://localhost:80@evil.com",
            "http://localhost:x",
            "https://evil.com",
            "null",
            "",
        ] {
            assert!(!origin_allowed(Some(bad)), "{bad}");
        }
    }

    #[test]
    fn only_json_posts() {
        assert!(is_json(Some("application/json")));
        assert!(is_json(Some("Application/JSON; charset=utf-8")));
        for bad in [
            None,
            Some("text/plain"),
            Some("application/x-www-form-urlencoded"),
            Some(""),
        ] {
            assert!(!is_json(bad), "{bad:?}");
        }
    }

    use crate::broker::Status;
    use crate::config::Config;
    use std::io::Write;
    use std::net::TcpStream;
    use std::time::Duration;

    /// A widget without a window. Requests wait until a test answers them.
    pub fn serve() -> (Arc<Shared>, u16) {
        let server = bind(0).unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let shared = Arc::new(Shared::new(Config {
            auto_grant_idle_secs: 0,
            ..Config::default()
        }));
        spawn(server, shared.clone(), port);
        (shared, port)
    }

    pub fn wait_until(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn post(port: u16, session: &str, msg: &Value) -> (u16, String, String) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let mut r = agent
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("Content-Type", "application/json")
            .header(SESSION_HEADER, session)
            .send(msg.to_string())
            .unwrap();
        let new = r.headers().get(SESSION_HEADER);
        let new = new.map_or("", |v| v.to_str().unwrap()).to_string();
        (
            r.status().as_u16(),
            new,
            r.body_mut().read_to_string().unwrap(),
        )
    }

    fn start_session(port: u16) -> String {
        let init = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {} });
        post(port, "", &init).1
    }

    fn request_control(id: u32) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": "request_control", "arguments": { "task": "test", "wait_seconds": 60 } } })
    }

    fn cancel(id: u32) -> Value {
        json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id } })
    }

    fn queued(shared: &Shared) -> usize {
        shared.with(|b, _| b.queue().len())
    }

    /// Send a request by hand; the connection stays open.
    fn raw(port: u16, headers: &str, body: &str) -> TcpStream {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n{headers}\r\n{body}"
        )
        .unwrap();
        s
    }

    fn status_line(mut s: TcpStream) -> String {
        let mut buf = [0; 12];
        s.read_exact(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn a_cancelled_request_leaves_the_queue() {
        let (shared, port) = serve();
        let session = start_session(port);
        let s = session.clone();
        let call = std::thread::spawn(move || post(port, &s, &request_control(1)));
        wait_until("queued", || queued(&shared) == 1);
        assert_eq!(post(port, &session, &cancel(1)).0, 202);
        let (status, _, body) = call.join().unwrap();
        assert_eq!((status, body.as_str()), (202, ""));
        assert_eq!(queued(&shared), 0);
        // The cancellation can also get here before the call.
        post(port, &session, &cancel(2));
        assert_eq!(post(port, &session, &request_control(2)).0, 202);
        assert_eq!(queued(&shared), 0);
    }

    #[test]
    fn asking_again_before_cancelling_keeps_the_place() {
        let (shared, port) = serve();
        let session = start_session(port);
        let call = |id| {
            let s = session.clone();
            std::thread::spawn(move || post(port, &s, &request_control(id)))
        };
        let first = call(1);
        wait_until("queued", || queued(&shared) == 1);
        let second = call(2);
        wait_until("both waiting", || {
            shared.calls_in_progress.load(Ordering::SeqCst) == 2
        });
        std::thread::sleep(Duration::from_millis(200));
        post(port, &session, &cancel(1));
        assert_eq!(first.join().unwrap().0, 202);
        assert_eq!(queued(&shared), 1);
        shared.with(|b, now| b.user_allow(now));
        assert!(second.join().unwrap().2.contains("GRANTED"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn a_request_leaves_the_queue_when_its_client_disconnects() {
        let (shared, port) = serve();
        let session = start_session(port);
        let body = request_control(1).to_string();
        let headers = format!(
            "{SESSION_HEADER}: {session}\r\nContent-Length: {}\r\n",
            body.len()
        );
        let client = raw(port, &headers, &body);
        wait_until("queued", || queued(&shared) == 1);
        // Still there after the connection has been checked.
        std::thread::sleep(Duration::from_millis(1600));
        assert_eq!(queued(&shared), 1);
        drop(client);
        wait_until("withdrawn", || queued(&shared) == 0);
        let st = shared.with(|b, now| b.status(&session, now));
        assert!(matches!(st, Status::Idle { .. }));
    }

    #[test]
    fn large_bodies_are_refused() {
        let (_shared, port) = serve();
        let big = " ".repeat(MAX_BODY + 1);
        let len = format!("Content-Length: {}\r\n", big.len());
        assert_eq!(status_line(raw(port, &len, &big)), "HTTP/1.1 413");
        let chunked = format!("{:x}\r\n{big}\r\n0\r\n\r\n", big.len());
        let headers = "Transfer-Encoding: chunked\r\n";
        assert_eq!(status_line(raw(port, headers, &chunked)), "HTTP/1.1 413");
        // Sizes no computer could allocate, however the request is refused.
        for extra in ["", "Origin: http://example.com\r\n"] {
            let headers = format!("{extra}Content-Length: {}\r\n", u64::MAX / 4);
            let status = status_line(raw(port, &headers, ""));
            assert!(status == "HTTP/1.1 413" || status == "HTTP/1.1 403");
        }
        // Still serving, and the longest text allowed gets through.
        let session = start_session(port);
        let text = "\u{1F514}".repeat(10_000);
        let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": { "x": text } });
        assert_eq!(post(port, &session, &msg).0, 200);
    }

    #[test]
    fn calls_at_the_same_time_are_limited() {
        let (shared, port) = serve();
        let session = start_session(port);
        // Slots are freed just after the answer is sent, so wait for that before
        // changing the count.
        let wait_for_calls = |calls| {
            wait_until("slot freed", || {
                shared.calls_in_progress.load(Ordering::SeqCst) == calls
            });
        };
        wait_for_calls(0);
        shared
            .calls_in_progress
            .store(MAX_CALLS - 1, Ordering::SeqCst);
        let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        for _ in 0..3 {
            assert_eq!(post(port, &session, &ping).0, 200);
            wait_for_calls(MAX_CALLS - 1);
        }
        // Then only messages that are answered at once get through.
        shared.calls_in_progress.store(MAX_CALLS, Ordering::SeqCst);
        assert_eq!(post(port, &session, &request_control(2)).0, 503);
        assert_eq!(post(port, &session, &cancel(3)).0, 202);
        wait_for_calls(MAX_CALLS);
        shared
            .calls_in_progress
            .store(MAX_CALLS + RESERVED, Ordering::SeqCst);
        assert_eq!(post(port, &session, &ping).0, 503);
    }
}
