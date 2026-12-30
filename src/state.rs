//! State shared between the UI thread, the cursor monitor and HTTP handlers.

use crate::broker::{Broker, Status};
use crate::config::Config;
use crate::turns::Turns;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Sessions unused for this long are dropped: over HTTP, clients can go away
/// without ending theirs. One that does come back is told to start a new one.
const SESSION_IDLE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_SESSIONS: usize = 1000;

pub struct Session {
    /// `clientInfo.name` from the MCP initialize request.
    pub client_name: String,
    /// Name the agent chose for itself in `request_control` (overrides client_name).
    pub agent_name: Option<String>,
    pub last_used: Instant,
    pub calls: Arc<Calls>,
}

/// What a session's calls, each on its own thread, need to know of each other.
#[derive(Default)]
pub struct Calls {
    pub turns: Arc<Turns>,
    /// Ids of calls the client cancelled. The notification can overtake the
    /// call itself, so it's remembered until the call has seen it.
    cancelled: Mutex<VecDeque<Value>>,
    /// Counts `request_control` calls.
    requests: AtomicU64,
}

impl Calls {
    pub fn cancel(&self, id: &Value) {
        const REMEMBER: usize = 64;
        let mut c = self.cancelled.lock().unwrap();
        c.push_back(id.clone());
        if c.len() > REMEMBER {
            c.pop_front();
        }
    }

    /// The call with this id has ended. Returns whether it was cancelled.
    pub fn finish(&self, id: &Value) -> bool {
        let mut c = self.cancelled.lock().unwrap();
        let before = c.len();
        c.retain(|i| i != id);
        c.len() != before
    }
}

/// One call, and how to tell whether anyone still waits for its result.
pub struct Caller<'a> {
    pub session: &'a str,
    pub id: &'a Value,
    pub calls: Arc<Calls>,
    pub connected: &'a dyn Fn() -> bool,
}

impl Caller<'_> {
    pub fn cancelled(&self) -> bool {
        self.calls.cancelled.lock().unwrap().contains(self.id)
    }
    pub fn gone(&self) -> bool {
        self.cancelled() || !(self.connected)()
    }
}

impl Session {
    pub fn new(client_name: String) -> Self {
        Self {
            client_name,
            agent_name: None,
            last_used: Instant::now(),
            calls: Arc::default(),
        }
    }

    pub fn display_name(&self) -> String {
        self.agent_name
            .clone()
            .unwrap_or_else(|| self.client_name.clone())
    }
}

pub struct Shared {
    broker: Mutex<Broker>,
    changed: Condvar,
    pub sessions: Mutex<HashMap<String, Session>>,
    pub config: Mutex<Config>,
    egui_ctx: OnceLock<eframe::egui::Context>,
    /// Set by the monitor if the cursor position cannot be read (e.g. Wayland).
    pub cursor_error: Mutex<Option<String>>,
    /// The bell window in cursor coordinates (min x, min y, max x, max y),
    /// so the monitor knows when the cursor is near it.
    pub window_rect: Mutex<Option<[i32; 4]>>,
    /// The low-level input hook is installed (Windows).
    pub hook_active: AtomicBool,
    /// MCP messages being handled right now.
    pub calls_in_progress: AtomicUsize,
}

impl Shared {
    pub fn new(config: Config) -> Self {
        Self {
            broker: Mutex::new(Broker::new(config.broker_settings())),
            changed: Condvar::new(),
            sessions: Mutex::new(HashMap::new()),
            config: Mutex::new(config),
            egui_ctx: OnceLock::new(),
            cursor_error: Mutex::new(None),
            window_rect: Mutex::new(None),
            hook_active: AtomicBool::new(false),
            calls_in_progress: AtomicUsize::new(0),
        }
    }

    /// Physical input is being told apart from injected input right now.
    pub fn hardware_detection(&self) -> bool {
        self.hook_active.load(Ordering::Relaxed)
            && self.config.lock().unwrap().detection == crate::config::Detection::Hardware
    }

    pub fn set_egui_ctx(&self, ctx: eframe::egui::Context) {
        let _ = self.egui_ctx.set(ctx);
    }

    fn lock(&self) -> MutexGuard<'_, Broker> {
        self.broker.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Redraw the bell soon.
    pub fn repaint(&self) {
        if let Some(ctx) = self.egui_ctx.get() {
            ctx.request_repaint();
        }
    }

    /// Whether `pos` is over the bell's window or just outside it.
    pub fn cursor_near_window(&self, pos: (i32, i32)) -> bool {
        const MARGIN: i32 = 8;
        self.window_rect
            .lock()
            .unwrap()
            .is_some_and(|[x0, y0, x1, y1]| {
                (x0 - MARGIN..=x1 + MARGIN).contains(&pos.0)
                    && (y0 - MARGIN..=y1 + MARGIN).contains(&pos.1)
            })
    }

    /// Record why the cursor can't be read (`None`: it can again).
    pub fn set_cursor_error(&self, error: Option<String>) {
        let mut current = self.cursor_error.lock().unwrap();
        if *current != error {
            *current = error;
            drop(current);
            self.repaint();
        }
    }

    fn notify(&self) {
        self.changed.notify_all();
        self.repaint();
    }

    /// Run `f` against the broker, then advance timers and wake anyone
    /// waiting for a change.
    pub fn with<R>(&self, f: impl FnOnce(&mut Broker, Instant) -> R) -> R {
        let mut b = self.lock();
        let v0 = b.version();
        let now = Instant::now();
        let r = f(&mut b, now);
        b.tick(now);
        let changed = b.version() != v0;
        drop(b);
        if changed {
            self.notify();
        }
        r
    }

    /// Wake calls that are waiting for a change, to check for cancellation.
    pub fn wake(&self) {
        self.changed.notify_all();
    }

    /// Register a new session, dropping abandoned ones.
    pub fn add_session(&self, id: String, session: Session) {
        let busy: Vec<String> = self.with(|b, _| {
            let holder = b.holder().map(|l| l.session.clone());
            let queued = b.queue().iter().map(|r| r.session.clone());
            queued.chain(holder).collect()
        });
        let mut sessions = self.sessions.lock().unwrap();
        let dropped = abandoned(&sessions, &busy, Instant::now());
        for s in &dropped {
            sessions.remove(s);
        }
        sessions.insert(id, session);
        drop(sessions);
        for s in &dropped {
            self.with(|b, now| b.forget(s, now));
        }
    }

    /// Request the mouse and wait up to `wait` for a decision. If the client
    /// cancels the call or disconnects, its request is withdrawn: nobody
    /// would learn that it was granted.
    pub fn request_and_wait(
        &self,
        caller: &Caller,
        agent: &str,
        task: &str,
        wait: Duration,
    ) -> Status {
        /// Asking the system about the connection is slower than a flag.
        const CHECK_CONNECTION: Duration = Duration::from_secs(1);
        let session = caller.session;
        let start = Instant::now();
        let deadline = start + wait;
        let mut checked = start;
        let mut waited = false;
        let mut b = self.lock();
        // Counted and compared under the broker's lock, together with the
        // change to the queue that goes with it.
        let requests = &caller.calls.requests;
        let number = requests.fetch_add(1, Ordering::SeqCst) + 1;
        let mut v0 = b.version();
        let mut st = b.request(session, agent, task, start);
        let gone = loop {
            // Only announce changes made since the last announcement: otherwise
            // two waiting requests keep waking each other up in a busy loop.
            if b.version() != v0 {
                v0 = b.version();
                self.notify();
            }
            let now = Instant::now();
            if !matches!(st, Status::Queued { .. }) || now >= deadline {
                drop(b);
                // A lease the session had before this call isn't ours to give up.
                break waited && caller.gone();
            }
            waited = true;
            let timeout = (deadline - now).min(Duration::from_millis(500));
            b = self
                .changed
                .wait_timeout(b, timeout)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            let check = checked.elapsed() >= CHECK_CONNECTION;
            if check || caller.cancelled() {
                drop(b);
                if caller.gone() {
                    break true;
                }
                checked = Instant::now();
                b = self.lock();
            }
            let now = Instant::now();
            b.tick(now);
            st = b.poll(session, now);
        };
        // After a timeout the client may already have asked again; then the
        // request belongs to that newer call.
        if gone {
            self.with(|b, now| {
                if requests.load(Ordering::SeqCst) == number {
                    b.release(session, now);
                }
            });
        }
        st
    }
}

/// Sessions to drop before adding one: those unused for `SESSION_IDLE` and,
/// at `MAX_SESSIONS`, the least recently used. Never one that is waiting or
/// in control.
fn abandoned(sessions: &HashMap<String, Session>, busy: &[String], now: Instant) -> Vec<String> {
    let mut idle: Vec<(&String, Instant)> = sessions
        .iter()
        .filter(|(id, _)| !busy.contains(id))
        .map(|(id, s)| (id, s.last_used))
        .collect();
    idle.sort_by_key(|(_, used)| *used);
    let surplus = (sessions.len() + 1).saturating_sub(MAX_SESSIONS);
    idle.iter()
        .enumerate()
        .filter(|(i, (_, used))| {
            *i < surplus || now.saturating_duration_since(*used) >= SESSION_IDLE
        })
        .map(|(_, (id, _))| id.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_sessions_are_dropped() {
        let t = Instant::now();
        let session = |used: Instant| Session {
            last_used: used,
            ..Session::new("x".into())
        };
        let mut sessions = HashMap::from([
            ("old".to_string(), session(t)),
            ("waiting".to_string(), session(t)),
            ("recent".to_string(), session(t + SESSION_IDLE / 2)),
        ]);
        let busy = ["waiting".to_string()];
        assert!(abandoned(&sessions, &busy, t + SESSION_IDLE / 2).is_empty());
        assert_eq!(abandoned(&sessions, &busy, t + SESSION_IDLE), ["old"]);
        for i in sessions.len()..MAX_SESSIONS {
            sessions.insert(format!("s{i}"), session(t + Duration::from_secs(1)));
        }
        assert_eq!(
            abandoned(&sessions, &busy, t + Duration::from_secs(2)),
            ["old"]
        );
    }
}
