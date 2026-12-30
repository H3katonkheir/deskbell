//! `deskbell mcp`: a stdio MCP server that forwards every message to the
//! running bell widget over HTTP, starting the widget if needed.
//! This is what you register in MCP clients that only speak stdio.

use crate::http::SESSION_HEADER;
use crate::mcp;
use crate::turns::Turns;
use serde_json::Value;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Bridge {
    agent: ureq::Agent,
    url: String,
    session: Mutex<Option<String>>,
    /// Held while starting a new session, so that calls failing together share one.
    renewing: Mutex<()>,
    /// The original initialize message, replayed if the widget restarts.
    init_msg: Mutex<Option<Value>>,
    stdout: Mutex<Box<dyn Write + Send>>,
    turns: Arc<Turns>,
}

struct Reply {
    status: u16,
    session: Option<String>,
    body: String,
}

fn is_initialize(msg: &Value) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("initialize")
}

impl Bridge {
    fn send(&self, msg: &Value, session: Option<&str>) -> Result<Reply, String> {
        let mut req = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if let Some(s) = session {
            req = req.header(SESSION_HEADER, s);
        }
        let unreachable = |e: ureq::Error| {
            format!(
                "The deskbell widget is not running or unreachable ({e}). Ask the user to start it."
            )
        };
        let mut resp = req.send(msg.to_string()).map_err(unreachable)?;
        Ok(Reply {
            status: resp.status().as_u16(),
            session: resp
                .headers()
                .get(SESSION_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            body: resp.body_mut().read_to_string().map_err(unreachable)?,
        })
    }

    /// Send a message in the current session. If the widget doesn't know the
    /// session (it has restarted), start a new one and try once more.
    fn post(&self, msg: &Value) -> Result<Reply, String> {
        if is_initialize(msg) {
            let reply = self.send(msg, None)?;
            if reply.session.is_some() {
                *self.session.lock().unwrap() = reply.session.clone();
            }
            return Ok(reply);
        }
        let session = self.session.lock().unwrap().clone();
        if session.is_some() {
            let reply = self.send(msg, session.as_deref())?;
            if reply.status != 404 {
                return Ok(reply);
            }
        }
        let session = self.renew_session(session)?;
        self.send(msg, session.as_deref())
    }

    /// Replace a session that turned out to be `lost`, unless another call
    /// already has. Returns the session to use.
    fn renew_session(&self, lost: Option<String>) -> Result<Option<String>, String> {
        let _renewing = self.renewing.lock().unwrap();
        let current = self.session.lock().unwrap().clone();
        if current != lost {
            return Ok(current);
        }
        let Some(init) = self.init_msg.lock().unwrap().clone() else {
            return Ok(None); // the widget will ask for initialize
        };
        let reply = self.send(&init, None)?;
        if reply.session.is_none() {
            return Err(refusal(&reply));
        }
        let note = serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let _ = self.send(&note, reply.session.as_deref());
        *self.session.lock().unwrap() = reply.session.clone();
        Ok(reply.session)
    }

    /// Tell the widget this session is over, so a queued request or a lease
    /// doesn't outlive the agent (the bell would keep ringing for it).
    fn end_session(&self) {
        let Some(session) = self.session.lock().unwrap().take() else {
            return;
        };
        let _ = self
            .agent
            .delete(&self.url)
            .config()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .header(SESSION_HEADER, session)
            .call();
    }

    fn write(&self, line: &str) {
        let mut out = self.stdout.lock().unwrap();
        let _ = writeln!(out, "{}", line.trim());
        let _ = out.flush();
    }

    fn forward(&self, msg: &Value) {
        let result = self.post(msg);
        // Only requests are answered, not notifications.
        let Some(id) = msg.get("id").filter(|_| msg.get("method").is_some()) else {
            return;
        };
        let answer = match result {
            Ok(reply) => answer(id, &reply),
            Err(why) => Some(mcp::rpc_error(id, -32000, &why)),
        };
        if let Some(a) = answer {
            self.write(&a.to_string());
        }
    }

    /// Handle a message from the client. Must be called in the order they arrive.
    fn dispatch(self: &Arc<Self>, msg: Value) {
        let method = msg.get("method").and_then(Value::as_str);
        if method == Some("initialize") {
            *self.init_msg.lock().unwrap() = Some(msg.clone());
            // Must complete before anything else so the session id is known.
            self.forward(&msg);
            return;
        }
        if method == Some(mcp::CANCELLED)
            && let Some(id) = msg.pointer("/params/requestId")
        {
            self.turns.cancel(id);
        }
        // Actions run one after the other. Asking for control and giving it
        // back wait for the actions before them, but nothing waits for them
        // (asking can take minutes). Everything else goes straight through,
        // so a lease can be renewed during a long action.
        let tool = msg
            .pointer("/params/name")
            .and_then(Value::as_str)
            .filter(|_| method == Some("tools/call"))
            .unwrap_or("");
        let action = mcp::is_action(tool);
        let turn = (action || matches!(tool, "request_control" | "release_control"))
            .then(|| self.turns.take(msg.get("id").unwrap_or(&Value::Null)));
        // Tool calls can block for a long time; keep reading stdin meanwhile.
        let bridge = self.clone();
        std::thread::spawn(move || {
            if turn.as_ref().is_some_and(|t| !t.wait()) {
                return; // cancelled before it was sent
            }
            let _turn = turn.filter(|_| action);
            bridge.forward(&msg);
        });
    }
}

/// Why the widget (or whatever answered on its port) turned a message down.
fn refusal(reply: &Reply) -> String {
    let json: Option<Value> = serde_json::from_str(&reply.body).ok();
    let why = json
        .as_ref()
        .and_then(|j| j.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or(&reply.body);
    let why = mcp::clean_label(why, 300);
    format!("Deskbell refused the call (HTTP {}): {why}", reply.status)
}

/// What to tell the client about the request `id`, if anything. Only a real
/// JSON-RPC answer is passed on; anything else becomes an error.
fn answer(id: &Value, reply: &Reply) -> Option<Value> {
    if let Ok(json) = serde_json::from_str::<Value>(&reply.body)
        && json.get("id") == Some(id)
        && (json.get("result").is_some() || json.get("error").is_some())
    {
        return Some(json);
    }
    if reply.status == 202 {
        return None; // accepted without an answer: the call was cancelled
    }
    Some(mcp::rpc_error(id, -32000, &refusal(reply)))
}

#[derive(PartialEq)]
enum Widget {
    Running,
    /// Something answers on the port, but not a bell we can use.
    PortTaken,
    NotRunning,
}

fn find_widget(agent: &ureq::Agent, port: u16) -> Widget {
    match agent.get(format!("http://127.0.0.1:{port}/status")).call() {
        Ok(r) if r.status().is_success() => Widget::Running,
        Ok(_) => Widget::PortTaken,
        Err(_) => Widget::NotRunning,
    }
}

/// Windows' CreateProcess inherits every inheritable handle, including the
/// pipes our MCP client gave us as stdio. If the long-lived widget inherited
/// them, the client would never see EOF on our stdout after we exit.
#[cfg(windows)]
fn make_stdio_uninheritable() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n: u32) -> *mut c_void;
        fn SetHandleInformation(h: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for n in [-10i32, -11, -12] {
        // SAFETY: plain Win32 calls on our own std handles.
        unsafe {
            let h = GetStdHandle(n as u32);
            if !h.is_null() && h as isize != -1 {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

fn launch_widget() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    #[cfg(windows)]
    make_stdio_uninheritable();
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env(crate::startup::QUIET_ENV, "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        if cmd.spawn().is_ok() {
            return;
        }
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let _ = cmd.spawn();
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(None)
        .timeout_connect(Some(Duration::from_secs(2)))
        .build()
        .into()
}

pub fn run(port: u16, agent_name: Option<String>, autostart: bool) {
    let agent = http_agent();

    if autostart && find_widget(&agent, port) == Widget::NotRunning {
        launch_widget();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && find_widget(&agent, port) == Widget::NotRunning {
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    let bridge = Arc::new(Bridge {
        agent,
        url: format!("http://127.0.0.1:{port}/mcp"),
        session: Mutex::new(None),
        init_msg: Mutex::new(None),
        renewing: Mutex::new(()),
        stdout: Mutex::new(Box::new(std::io::stdout())),
        turns: Arc::default(),
    });

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let mut msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                bridge.write(
                    &mcp::rpc_error(&Value::Null, -32700, &format!("Parse error: {e}")).to_string(),
                );
                continue;
            }
        };
        if is_initialize(&msg)
            && let Some(name) = &agent_name
            && let Some(params) = msg.get_mut("params").and_then(Value::as_object_mut)
        {
            params.insert(
                "clientInfo".into(),
                serde_json::json!({ "name": name, "version": "0" }),
            );
        }
        bridge.dispatch(msg);
    }
    // stdin closed: the MCP client is gone. Calls still in flight die with
    // this process; deleting the session also ends any request_control
    // that is blocked waiting in the widget.
    bridge.end_session();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::tests::{serve, wait_until};
    use serde_json::json;

    /// Collects what the bridge writes to its client.
    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Output {
        fn messages(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap().clone();
            let text = String::from_utf8(bytes).unwrap();
            text.lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    fn bridge(port: u16) -> (Arc<Bridge>, Output) {
        let out = Output::default();
        let bridge = Arc::new(Bridge {
            agent: http_agent(),
            url: format!("http://127.0.0.1:{port}/mcp"),
            session: Mutex::new(None),
            init_msg: Mutex::new(None),
            renewing: Mutex::new(()),
            stdout: Mutex::new(Box::new(out.clone())),
            turns: Arc::default(),
        });
        (bridge, out)
    }

    fn initialize() -> Value {
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {} })
    }

    fn call(id: u32, tool: &str) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool } })
    }

    #[test]
    fn calls_that_lose_the_session_together_share_a_new_one() {
        let (shared, port) = serve();
        let (bridge, out) = bridge(port);
        bridge.dispatch(initialize());
        for round in 1..=5 {
            // As if the widget had restarted.
            shared.sessions.lock().unwrap().clear();
            for i in 0..8 {
                bridge.dispatch(call(i, "control_status"));
            }
            wait_until("answers", || out.messages().len() == 1 + round * 8);
            assert_eq!(shared.sessions.lock().unwrap().len(), 1);
        }
        assert!(out.messages().iter().all(|m| m.get("result").is_some()));
    }

    /// A stand-in widget that notes the calls it gets and takes a while over actions.
    fn slow_widget() -> (u16, Arc<Mutex<Vec<String>>>) {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let log = log.clone();
                std::thread::spawn(move || {
                    let msg: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    let id = &msg["id"];
                    let note = |what: &str| log.lock().unwrap().push(format!("{what} {id}"));
                    if msg["method"] == "tools/call" {
                        note("start");
                        if mcp::is_action(msg["params"]["name"].as_str().unwrap()) {
                            std::thread::sleep(Duration::from_millis(150));
                        }
                        note("end");
                    }
                    let session =
                        tiny_http::Header::from_bytes(SESSION_HEADER.as_bytes(), b"s").unwrap();
                    let body = json!({ "jsonrpc": "2.0", "id": id, "result": {} }).to_string();
                    let _ =
                        req.respond(tiny_http::Response::from_string(body).with_header(session));
                });
            }
        });
        (port, seen)
    }

    #[test]
    fn actions_run_one_at_a_time_in_order() {
        let (port, log) = slow_widget();
        let (bridge, out) = bridge(port);
        bridge.dispatch(initialize());
        for (id, tool) in ["type_text", "mouse_click", "press_keys", "release_control"]
            .iter()
            .enumerate()
        {
            bridge.dispatch(call(id as u32 + 1, tool));
        }
        // Doesn't wait for the actions.
        bridge.dispatch(call(9, "renew_control"));
        wait_until("answers", || out.messages().len() == 6);
        let mut log = log.lock().unwrap().clone();
        let renewed = log.iter().position(|l| l == "end 9").unwrap();
        assert!(renewed < log.iter().position(|l| l == "end 1").unwrap());
        log.retain(|l| !l.ends_with(" 9"));
        let expected = [
            "start 1", "end 1", "start 2", "end 2", "start 3", "end 3", "start 4", "end 4",
        ];
        assert_eq!(log, expected);
    }

    #[test]
    fn a_cancelled_action_is_not_sent_and_holds_nothing_up() {
        let (port, log) = slow_widget();
        let (bridge, out) = bridge(port);
        bridge.dispatch(initialize());
        for id in 1..=3 {
            bridge.dispatch(call(id, "type_text"));
        }
        bridge.dispatch(
            json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": 2 } }),
        );
        wait_until("answers", || out.messages().len() == 3);
        let log = log.lock().unwrap().clone();
        assert_eq!(log, ["start 1", "end 1", "start 3", "end 3"]);
    }

    #[test]
    fn only_json_rpc_answers_are_passed_on() {
        let id = json!(7);
        let reply = |status, body: &str| {
            answer(
                &id,
                &Reply {
                    status,
                    session: None,
                    body: body.into(),
                },
            )
        };
        let ok = json!({ "jsonrpc": "2.0", "id": 7, "result": {} });
        assert_eq!(reply(200, &ok.to_string()), Some(ok));
        assert_eq!(reply(202, ""), None);
        for (status, body, expected) in [
            (403, "forbidden", "HTTP 403): forbidden"),
            (500, "", "HTTP 500)"),
            (200, "<html>\n</html>", "<html> </html>"),
            (
                400,
                r#"{"id":null,"error":{"message":"Missing"}}"#,
                "): Missing",
            ),
        ] {
            let a = reply(status, body).unwrap();
            assert_eq!(a["id"], 7);
            let message = a["error"]["message"].as_str().unwrap();
            assert!(message.contains(expected), "{message}");
        }
    }
}
