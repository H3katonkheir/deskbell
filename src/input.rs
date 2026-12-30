//! Cursor monitoring and injected mouse actions (via enigo).

use crate::broker::Status;
use crate::state::Shared;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub type Point = (i32, i32);

const POLL_INTERVAL: Duration = Duration::from_millis(40);

/// `prompt`: allow enigo to open the macOS accessibility-permission prompt.
/// The monitor only reads the cursor, so it passes `false`.
fn enigo(prompt: bool) -> Result<Enigo, String> {
    let settings = Settings {
        open_prompt_to_get_permissions: prompt,
        ..Settings::default()
    };
    Enigo::new(&settings).map_err(|e| format!("cannot access the input system: {e}"))
}

/// Background thread: samples the global cursor position and drives the broker's timers.
pub fn spawn_monitor(shared: Arc<Shared>) {
    thread::Builder::new()
        .name("cursor-monitor".into())
        .spawn(move || {
            let hooked = crate::hook::start();
            shared
                .hook_active
                .store(hooked, std::sync::atomic::Ordering::Relaxed);
            let mut last_pos: Option<(i32, i32)> = None;
            let mut was_near = false;
            let mut idle_clock = crate::idle::Clock::new();
            let mut last_sample = Instant::now();
            let mut e = None;
            loop {
                if e.is_none() {
                    match enigo(false) {
                        Ok(x) => e = Some(x),
                        Err(err) => shared.set_cursor_error(Some(err)),
                    }
                }
                let pos = match e.as_ref().map(|e| e.location()) {
                    Some(Ok(p)) => {
                        shared.set_cursor_error(None);
                        Some(p)
                    }
                    Some(Err(err)) => {
                        shared
                            .set_cursor_error(Some(format!("cannot read cursor position: {err}")));
                        None
                    }
                    None => None,
                };
                // Always drain the hook so stale input doesn't pile up.
                let activity = crate::hook::take();
                let since_sample = last_sample.elapsed();
                last_sample = Instant::now();
                if let Some(p) = pos {
                    let hardware = shared.hardware_detection();
                    // Where typing isn't seen, only the system's idle time
                    // tells. Input that came with cursor movement is left to
                    // the movement checks, which tolerate jitter.
                    let typing_seen = hardware && crate::hook::keyboard_active();
                    let idle = if typing_seen { None } else { idle_clock.idle() };
                    let other_input = last_pos == Some(p) && idle.is_some_and(|d| d < since_sample);
                    let observable = typing_seen || idle.is_some();
                    if hardware {
                        let mut delta = (activity.hw_dx, activity.hw_dy);
                        // The cursor moved but no input event explains it
                        // (SetCursorPos, or input hidden from the hook).
                        let silent = activity.hw_events == 0 && activity.injected_events == 0;
                        if silent && last_pos.is_some_and(|lp| lp != p) {
                            crate::hook::resync(p);
                            if shared.config.lock().unwrap().unexplained_moves_are_user {
                                let lp = last_pos.unwrap();
                                delta = (p.0 - lp.0, p.1 - lp.1);
                            }
                        }
                        let typed = activity.hw_keys > 0
                            && shared.config.lock().unwrap().keyboard_takes_back;
                        shared.with(|b, now| {
                            b.observe_cursor(p);
                            b.on_user_input(delta, activity.hw_buttons > 0 || typed, now);
                            b.set_observable(observable, now);
                            // Typing always delays automatic grants, even
                            // where it doesn't take control back.
                            if activity.hw_keys > 0 {
                                b.on_presence(now);
                            }
                            if other_input {
                                b.on_other_input(now);
                            }
                        });
                    } else {
                        shared.with(|b, now| {
                            b.on_cursor(p, now);
                            b.set_observable(observable, now);
                            if other_input {
                                b.on_other_input(now);
                            }
                        });
                    }
                    // When idle the bell doesn't redraw by itself, so it relies on
                    // this to notice the cursor reaching it (to stop being
                    // click-through) and leaving it again.
                    // After the broker has the new position, which the bell reads.
                    let near = shared.cursor_near_window(p);
                    if near != was_near || (near && last_pos != Some(p)) {
                        shared.repaint();
                    }
                    was_near = near;
                    last_pos = Some(p);
                } else {
                    shared.with(|b, now| b.set_observable(false, now));
                }
                thread::sleep(POLL_INTERVAL);
            }
        })
        .expect("spawn monitor thread");
}

#[derive(Debug, Clone, Copy)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn parse(s: Option<&str>) -> Result<Self, String> {
        match s.unwrap_or("left") {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "middle" => Ok(Self::Middle),
            other => Err(format!(
                "unknown button '{other}' (use left, right or middle)"
            )),
        }
    }
    fn enigo(self) -> Button {
        match self {
            Self::Left => Button::Left,
            Self::Right => Button::Right,
            Self::Middle => Button::Middle,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Move {
        x: i32,
        y: i32,
    },
    Click {
        at: Option<(i32, i32)>,
        button: MouseButton,
        count: u32,
    },
    Drag {
        from: (i32, i32),
        to: (i32, i32),
        button: MouseButton,
    },
    Scroll {
        at: Option<(i32, i32)>,
        amount: i32,
        horizontal: bool,
    },
    Type {
        text: String,
    },
    /// A key combination: all but the last key are held while the last is pressed.
    Keys {
        keys: Vec<Key>,
        repeat: u32,
    },
}

#[derive(Debug, PartialEq)]
enum Segment<'a> {
    Text(&'a str),
    Key(Key),
}

impl Segment<'_> {
    fn chars(&self) -> usize {
        match self {
            Self::Text(t) => t.chars().count(),
            Self::Key(_) => 1,
        }
    }
}

/// [`segments`], with the text runs cut into pieces of [`TYPE_CHUNK`] characters.
fn steps(text: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    for seg in segments(text) {
        let Segment::Text(mut rest) = seg else {
            out.push(seg);
            continue;
        };
        while let Some((cut, _)) = rest.char_indices().nth(TYPE_CHUNK) {
            let (piece, tail) = rest.split_at(cut);
            out.push(Segment::Text(piece));
            rest = tail;
        }
        out.push(Segment::Text(rest));
    }
    out
}

/// Split text into plain runs and Enter/Tab key presses. enigo's own `text()`
/// sends '\n' and '\t' both as a key press *and* as a character on Windows,
/// which doubles them, so we never pass those characters to it.
fn segments(text: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev_cr = false;
    for (i, c) in text.char_indices() {
        let key = match c {
            '\r' => Some(Key::Return),
            '\n' if prev_cr => None, // "\r\n" is one line break
            '\n' => Some(Key::Return),
            '\t' => Some(Key::Tab),
            _ => {
                prev_cr = false;
                continue;
            }
        };
        if start < i {
            out.push(Segment::Text(&text[start..i]));
        }
        if let Some(k) = key {
            out.push(Segment::Key(k));
        }
        prev_cr = c == '\r';
        start = i + c.len_utf8();
    }
    if start < text.len() {
        out.push(Segment::Text(&text[start..]));
    }
    out
}

/// Characters that take Shift on a US keyboard.
fn needs_shift(c: char) -> bool {
    c.is_ascii_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(c)
}

/// Parse a combination such as `ctrl+shift+t`, `enter`, `alt+f4` or `a`.
/// A character on its own is kept as it is: `A` is a capital, `+` a plus.
pub fn parse_keys(combo: &str) -> Result<Vec<Key>, String> {
    let mut chars = combo.trim().chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Ok(vec![Key::Unicode(c)]);
    }
    let mut keys = Vec::new();
    // "ctrl++" means ctrl and the plus key
    let combo = combo.trim();
    let mut parts: Vec<&str> = combo.split('+').map(str::trim).collect();
    if combo.ends_with("++") {
        parts.truncate(parts.len() - 2);
        parts.push("+");
    }
    for part in parts {
        if part.is_empty() {
            return Err(format!("invalid key combination '{combo}'"));
        }
        keys.push(parse_key(part)?);
    }
    if keys.is_empty() {
        return Err("no keys given".into());
    }
    Ok(keys)
}

fn parse_key(name: &str) -> Result<Key, String> {
    let lower = name.to_ascii_lowercase();
    let key = match lower.as_str() {
        "ctrl" | "control" => Key::Control,
        "shift" => Key::Shift,
        "alt" | "option" | "opt" => Key::Alt,
        "meta" | "win" | "windows" | "super" | "cmd" | "command" => Key::Meta,
        "enter" | "return" => Key::Return,
        "tab" => Key::Tab,
        "esc" | "escape" => Key::Escape,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "space" => Key::Space,
        "up" | "arrowup" => Key::UpArrow,
        "down" | "arrowdown" => Key::DownArrow,
        "left" | "arrowleft" => Key::LeftArrow,
        "right" | "arrowright" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "pgup" => Key::PageUp,
        "pagedown" | "pgdn" => Key::PageDown,
        "capslock" => Key::CapsLock,
        #[cfg(not(target_os = "macos"))]
        "insert" | "ins" => Key::Insert,
        #[cfg(not(target_os = "macos"))]
        "printscreen" | "prtsc" => Key::PrintScr,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => {
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                // Shortcuts use the unshifted key: ctrl+A means ctrl+a.
                (Some(c), None) => Key::Unicode(c.to_ascii_lowercase()),
                _ => return Err(format!("unknown key '{name}'")),
            }
        }
    };
    Ok(key)
}

fn sleep_ms(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

/// Why an action ended early.
enum Stop {
    /// The session no longer holds the lease.
    Lost(Status),
    Input(enigo::InputError),
}

impl From<enigo::InputError> for Stop {
    fn from(e: enigo::InputError) -> Self {
        Self::Input(e)
    }
}

/// Characters typed between two checks, and the pause after them. Without the
/// pause thousands of keystrokes could be queued before the user is noticed.
const TYPE_CHUNK: usize = 5;
const TYPE_PAUSE_MS: u64 = 5;
/// Wheel notches turned between two checks.
const SCROLL_CHUNK: i32 = 5;

/// A running action: injects input in small steps, and checks before each one
/// that the user hasn't taken control back.
struct Runner<'a, E> {
    e: &'a mut E,
    shared: &'a Shared,
    session: &'a str,
    /// Something has been injected already.
    started: bool,
    /// Characters typed so far, of how many.
    typed: Option<(usize, usize)>,
}

impl<E: Mouse + Keyboard> Runner<'_, E> {
    fn check(&mut self) -> Result<(), Stop> {
        let pos = if self.shared.hardware_detection() {
            None
        } else {
            Some(self.e.location()?)
        };
        self.shared
            .with(|b, now| b.check_action(self.session, pos, now))
            .map_err(Stop::Lost)
    }

    fn pause(&mut self, ms: u64) -> Result<(), Stop> {
        sleep_ms(ms);
        self.check()
    }

    fn move_to(&mut self, (x, y): Point) -> Result<(), Stop> {
        let before = self.e.location()?;
        self.e.move_mouse(x, y, Coordinate::Abs)?;
        // The position can lag behind the move for a moment (macOS), and never
        // gets there if the target is off screen.
        let mut pos = self.e.location()?;
        for _ in 0..10 {
            if pos == (x, y) {
                break;
            }
            sleep_ms(2);
            pos = self.e.location()?;
        }
        self.shared.with(|b, _| b.action_moved_cursor(before, pos));
        Ok(())
    }

    fn run(&mut self, action: &Action) -> Result<(), Stop> {
        self.check()?;
        self.started = true;
        match *action {
            Action::Type { ref text } => self.type_text(text)?,
            Action::Keys { ref keys, repeat } => {
                for i in 0..repeat.clamp(1, 50) {
                    if i > 0 {
                        self.pause(30)?;
                    }
                    self.press(keys)?;
                }
            }
            Action::Move { x, y } => self.move_to((x, y))?,
            Action::Click { at, button, count } => {
                if let Some(p) = at {
                    self.move_to(p)?;
                    self.pause(30)?;
                }
                for i in 0..count.clamp(1, 3) {
                    if i > 0 {
                        self.pause(40)?;
                    }
                    self.e.button(button.enigo(), Direction::Click)?;
                }
            }
            Action::Drag { from, to, button } => {
                self.move_to(from)?;
                self.pause(50)?;
                let pressed = self.e.button(button.enigo(), Direction::Press);
                let dragged = match pressed {
                    Ok(()) => self.drag(from, to),
                    Err(e) => Err(e.into()),
                };
                // Never leave the button down, whatever went wrong.
                let released = self.e.button(button.enigo(), Direction::Release);
                dragged?;
                released?;
            }
            Action::Scroll {
                at,
                amount,
                horizontal,
            } => {
                if let Some(p) = at {
                    self.move_to(p)?;
                    self.pause(30)?;
                }
                let axis = if horizontal {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                let mut left = amount;
                while left != 0 {
                    let n = left.clamp(-SCROLL_CHUNK, SCROLL_CHUNK);
                    self.e.scroll(n, axis)?;
                    left -= n;
                    if left != 0 {
                        self.pause(10)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn drag(&mut self, from: Point, to: Point) -> Result<(), Stop> {
        const STEPS: i32 = 12;
        self.pause(50)?;
        for i in 1..=STEPS {
            self.move_to((
                from.0 + (to.0 - from.0) * i / STEPS,
                from.1 + (to.1 - from.1) * i / STEPS,
            ))?;
            self.pause(16)?;
        }
        self.pause(50)
    }

    fn type_text(&mut self, text: &str) -> Result<(), Stop> {
        let steps = steps(text);
        let total = steps.iter().map(Segment::chars).sum();
        let mut done = 0;
        self.typed = Some((0, total));
        for (i, step) in steps.iter().enumerate() {
            if i > 0 {
                self.pause(TYPE_PAUSE_MS)?;
            }
            match step {
                Segment::Text(t) => self.e.text(t)?,
                Segment::Key(k) => self.e.key(*k, Direction::Click)?,
            }
            done += step.chars();
            self.typed = Some((done, total));
        }
        Ok(())
    }

    /// Press the last key while holding the others.
    fn press(&mut self, keys: &[Key]) -> Result<(), Stop> {
        let (last, held) = keys
            .split_last()
            .expect("parse_keys returns at least one key");
        if let ([], Key::Unicode(c)) = (held, *last)
            && needs_shift(c)
        {
            // As a key, Windows and macOS would press it without Shift.
            self.e.text(c.encode_utf8(&mut [0; 4]))?;
            return Ok(());
        }
        let mut result = Ok(());
        let mut down = 0;
        for k in held {
            result = self.e.key(*k, Direction::Press);
            if result.is_err() {
                break;
            }
            down += 1;
        }
        if result.is_ok() {
            result = self.e.key(*last, Direction::Click);
        }
        // Always release every modifier, even if something failed.
        for k in held[..down].iter().rev() {
            result = result.and(self.e.key(*k, Direction::Release));
        }
        Ok(result?)
    }
}

/// Perform an action on behalf of `session`, which must hold the lease.
/// Returns the cursor position afterwards.
pub fn perform(shared: &Shared, session: &str, action: &Action) -> Result<Point, PerformError> {
    // One at a time: two actions would take each other's cursor movement for
    // the user's.
    static RUNNING: Mutex<()> = Mutex::new(());
    let _running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    shared
        .with(|b, now| b.begin_action(session, now))
        .map_err(PerformError::NoLease)?;
    let _acting = Acting { shared };
    let mut e = enigo(true).map_err(PerformError::Input)?;
    perform_with(&mut e, shared, session, action)
}

fn perform_with<E: Mouse + Keyboard>(
    e: &mut E,
    shared: &Shared,
    session: &str,
    action: &Action,
) -> Result<Point, PerformError> {
    let mut runner = Runner {
        e,
        shared,
        session,
        started: false,
        typed: None,
    };
    match runner.run(action) {
        Ok(()) => e
            .location()
            .map_err(|err| PerformError::Input(format!("cannot read cursor position: {err}"))),
        Err(Stop::Lost(status)) if !runner.started => Err(PerformError::NoLease(status)),
        Err(Stop::Lost(status)) => Err(PerformError::Stopped {
            status,
            typed: runner.typed,
        }),
        Err(Stop::Input(err)) => Err(PerformError::Input(format!(
            "input simulation failed: {err}"
        ))),
    }
}

/// Ends an action when dropped, even if input simulation panics: otherwise
/// the broker would think an action is still running and, in movement mode,
/// ignore the user's mouse for good.
struct Acting<'a> {
    shared: &'a Shared,
}

impl Drop for Acting<'_> {
    fn drop(&mut self) {
        self.shared.with(|b, now| b.end_action(now));
    }
}

pub enum PerformError {
    /// Nothing was done.
    NoLease(Status),
    /// The lease ended while the action was running.
    Stopped {
        status: Status,
        /// Characters typed, of how many (only for typing).
        typed: Option<(usize, usize)>,
    },
    Input(String),
}

/// Returns (main display size, cursor position).
pub fn screen_info() -> Result<(Point, Point), String> {
    let e = enigo(false)?;
    let size = e.main_display().map_err(|err| err.to_string())?;
    let pos = e.location().map_err(|err| err.to_string())?;
    Ok((size, pos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_combinations() {
        assert_eq!(
            parse_keys("ctrl+s").unwrap(),
            vec![Key::Control, Key::Unicode('s')]
        );
        assert_eq!(
            parse_keys(" Ctrl + Shift + T ").unwrap(),
            vec![Key::Control, Key::Shift, Key::Unicode('t')]
        );
        assert_eq!(parse_keys("enter").unwrap(), vec![Key::Return]);
        assert_eq!(parse_keys("alt+F4").unwrap(), vec![Key::Alt, Key::F4]);
        assert_eq!(
            parse_keys("ctrl++").unwrap(),
            vec![Key::Control, Key::Unicode('+')]
        );
        assert_eq!(parse_keys("+").unwrap(), vec![Key::Unicode('+')]);
        assert_eq!(parse_keys("A").unwrap(), vec![Key::Unicode('A')]);
        assert_eq!(parse_keys(" a ").unwrap(), vec![Key::Unicode('a')]);
        assert_eq!(
            parse_keys("ctrl+A").unwrap(),
            vec![Key::Control, Key::Unicode('a')]
        );
        assert!(parse_keys("ctrl+").is_err());
        assert!(parse_keys("++").is_err());
        assert!(parse_keys("hyper+x").is_err());
        assert!(parse_keys("").is_err());
    }

    #[test]
    fn splits_text_into_runs_and_keys() {
        use Segment::{Key as K, Text};
        assert_eq!(
            segments("Héllo ✓\nline2\tx"),
            vec![
                Text("Héllo ✓"),
                K(Key::Return),
                Text("line2"),
                K(Key::Tab),
                Text("x")
            ]
        );
        assert_eq!(
            segments("a\r\nb"),
            vec![Text("a"), K(Key::Return), Text("b")]
        );
        assert_eq!(segments("\n\n"), vec![K(Key::Return), K(Key::Return)]);
        assert_eq!(segments(""), vec![]);
    }

    /// Records what is injected. After `user_moves_after` events the "user"
    /// pushes the mouse; the event numbered `fail_at` fails.
    #[derive(Default)]
    struct FakeInput {
        pos: Point,
        log: Vec<String>,
        user_moves_after: Option<usize>,
        fail_at: Option<usize>,
    }

    impl FakeInput {
        fn event(&mut self, what: String) -> enigo::InputResult<()> {
            if self.fail_at == Some(self.log.len()) {
                self.fail_at = None;
                return Err(enigo::InputError::Simulate("test"));
            }
            self.log.push(what);
            if self.user_moves_after == Some(self.log.len()) {
                self.pos.0 += 50;
            }
            Ok(())
        }
    }

    impl Mouse for FakeInput {
        fn button(&mut self, b: Button, d: Direction) -> enigo::InputResult<()> {
            self.event(format!("{b:?} {d:?}"))
        }
        fn move_mouse(&mut self, x: i32, y: i32, _: Coordinate) -> enigo::InputResult<()> {
            self.pos = (x, y);
            self.event(format!("move {x},{y}"))
        }
        fn scroll(&mut self, n: i32, _: Axis) -> enigo::InputResult<()> {
            self.event(format!("scroll {n}"))
        }
        fn main_display(&self) -> enigo::InputResult<(i32, i32)> {
            Ok((1920, 1080))
        }
        fn location(&self) -> enigo::InputResult<(i32, i32)> {
            Ok(self.pos)
        }
    }

    impl Keyboard for FakeInput {
        fn fast_text(&mut self, _: &str) -> enigo::InputResult<Option<()>> {
            Ok(None)
        }
        fn text(&mut self, t: &str) -> enigo::InputResult<()> {
            self.event(format!("text {t}"))
        }
        fn key(&mut self, k: Key, d: Direction) -> enigo::InputResult<()> {
            self.event(format!("{k:?} {d:?}"))
        }
        fn raw(&mut self, _: u16, _: Direction) -> enigo::InputResult<()> {
            unimplemented!()
        }
    }

    /// Run an action for a session that holds the lease, well past the grace
    /// period after the grant.
    fn act(e: &mut FakeInput, action: Action) -> Result<Point, PerformError> {
        let shared = Shared::new(crate::config::Config::default());
        let granted = std::time::Instant::now() - Duration::from_secs(5);
        shared.with(|b, _| {
            b.on_cursor(e.pos, granted);
            b.request("s", "Agent", "task", granted);
            assert!(b.user_allow(granted));
        });
        assert!(shared.with(|b, now| b.begin_action("s", now)).is_ok());
        perform_with(e, &shared, "s", &action)
    }

    fn drag() -> Action {
        Action::Drag {
            from: (0, 0),
            to: (600, 600),
            button: MouseButton::Left,
        }
    }

    #[test]
    fn typing_runs_to_the_end_when_left_alone() {
        let mut e = FakeInput::default();
        let action = Action::Type {
            text: "Héllo wörld\n".into(),
        };
        assert!(act(&mut e, action).is_ok());
        assert_eq!(
            e.log,
            ["text Héllo", "text  wörl", "text d", "Return Click"]
        );
    }

    #[test]
    fn typing_stops_when_the_user_moves_the_mouse() {
        let mut e = FakeInput {
            user_moves_after: Some(3),
            ..Default::default()
        };
        let text = "\n".repeat(400);
        let Err(PerformError::Stopped { status, typed }) = act(&mut e, Action::Type { text })
        else {
            panic!("should have been stopped")
        };
        assert_eq!(typed, Some((3, 400)));
        assert_eq!(e.log.len(), 3);
        assert_eq!(
            status,
            Status::Idle {
                last: Some(crate::broker::Ended::RevokedByMovement)
            }
        );
    }

    #[test]
    fn repeats_and_scrolling_stop_too() {
        for action in [
            Action::Keys {
                keys: parse_keys("down").unwrap(),
                repeat: 50,
            },
            Action::Scroll {
                at: None,
                amount: -100,
                horizontal: false,
            },
        ] {
            let mut e = FakeInput {
                user_moves_after: Some(2),
                ..Default::default()
            };
            assert!(matches!(
                act(&mut e, action),
                Err(PerformError::Stopped { typed: None, .. })
            ));
            assert_eq!(e.log.len(), 2);
        }
    }

    #[test]
    fn a_drag_always_lets_go_of_the_button() {
        // Events: move, press, 12 moves, release.
        let mut e = FakeInput::default();
        assert!(act(&mut e, drag()).is_ok());
        assert_eq!(e.log.len(), 15);
        assert_eq!(e.log.last().unwrap(), "Left Release");

        let mut e = FakeInput {
            user_moves_after: Some(2),
            ..Default::default()
        };
        assert!(matches!(
            act(&mut e, drag()),
            Err(PerformError::Stopped { .. })
        ));
        assert_eq!(e.log.len(), 3);
        assert_eq!(e.log.last().unwrap(), "Left Release");

        let mut e = FakeInput {
            fail_at: Some(6),
            ..Default::default()
        };
        assert!(matches!(act(&mut e, drag()), Err(PerformError::Input(_))));
        assert_eq!(e.log.last().unwrap(), "Left Release");
    }

    #[test]
    fn a_failed_combination_releases_its_modifiers() {
        for (fail_at, expected) in [
            (1, vec!["Control Press", "Control Release"]),
            (
                2,
                vec![
                    "Control Press",
                    "Shift Press",
                    "Shift Release",
                    "Control Release",
                ],
            ),
        ] {
            let mut e = FakeInput {
                fail_at: Some(fail_at),
                ..Default::default()
            };
            let keys = parse_keys("ctrl+shift+t").unwrap();
            assert!(act(&mut e, Action::Keys { keys, repeat: 1 }).is_err());
            assert_eq!(e.log, expected);
        }
    }

    #[test]
    fn a_lone_shifted_character_is_sent_as_text() {
        for (keys, expected) in [
            ("+", "text +"),
            ("A", "text A"),
            ("a", "Unicode('a') Click"),
        ] {
            let mut e = FakeInput::default();
            let keys = parse_keys(keys).unwrap();
            assert!(act(&mut e, Action::Keys { keys, repeat: 1 }).is_ok());
            assert_eq!(e.log, [expected]);
        }
    }
}
