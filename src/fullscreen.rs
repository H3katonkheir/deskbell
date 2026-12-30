//! Notices when the user is in a full-screen app (a game, a video, a
//! presentation), so the bell can stay out of the way.
//!
//! What counts is the app the user is working in, i.e. the active window: a
//! full-screen video on another monitor doesn't while they work elsewhere. When
//! in doubt the answer is "no", because a wrong "yes" hides the bell and
//! declines every request.
//!
//! * Windows: the foreground window covers its whole monitor and isn't merely
//!   maximized, or a Direct3D app runs in exclusive full screen.
//! * macOS: the frontmost window says it's full screen (`AXFullScreen`, needs
//!   the Accessibility permission), or it can't say but fills a display.
//! * Linux (X11): the active window has the state `_NET_WM_STATE_FULLSCREEN`.

use crate::state::Shared;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Checks in a row without a full-screen app before the bell comes back, so it
/// doesn't flash up while focus moves between windows.
const CLEAR_AFTER: u32 = 2;

/// Background thread: tells the broker when full screen starts and ends.
/// Separate from the cursor monitor, which must never wait for another app.
pub fn spawn_monitor(shared: Arc<Shared>) {
    thread::Builder::new()
        .name("fullscreen-monitor".into())
        .spawn(move || {
            let mut detector = platform::Detector::new();
            let mut state = Debounced::default();
            loop {
                let enabled = shared.config.lock().unwrap().hide_in_fullscreen;
                let on = if enabled {
                    state.update(detector.active())
                } else {
                    state = Debounced::default();
                    false
                };
                shared.with(|b, now| b.set_fullscreen(on, now));
                thread::sleep(POLL_INTERVAL);
            }
        })
        .expect("spawn fullscreen monitor thread");
}

/// Turns on at once, and off after [`CLEAR_AFTER`] checks in a row.
#[derive(Default)]
struct Debounced {
    on: bool,
    clear: u32,
}

impl Debounced {
    fn update(&mut self, seen: bool) -> bool {
        if seen {
            self.on = true;
            self.clear = 0;
        } else if self.on {
            self.clear += 1;
            if self.clear >= CLEAR_AFTER {
                *self = Self::default();
            }
        }
        self.on
    }
}

/// X11: asks the window manager not to focus the bell when it reappears, which
/// would take the keyboard away from the app the user just switched to.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn keep_unfocused(frame: &eframe::Frame) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    use x11rb::wrapper::ConnectionExt as _;
    let window = match frame.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Xlib(h)) => h.window as u32,
        Ok(RawWindowHandle::Xcb(h)) => h.window.get(),
        _ => return,
    };
    // Best effort: without it the bell still comes back, but with the focus.
    let set = || -> Result<(), Box<dyn std::error::Error>> {
        let (conn, _) = x11rb::rust_connection::RustConnection::connect(None)?;
        let user_time = conn.intern_atom(false, b"_NET_WM_USER_TIME")?.reply()?.atom;
        // 0 means "not opened by the user". `check` waits until it's in effect.
        conn.change_property32(
            PropMode::REPLACE,
            window,
            user_time,
            AtomEnum::CARDINAL,
            &[0],
        )?
        .check()?;
        Ok(())
    };
    let _ = set();
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Shell::{
        QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowLongW,
        GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, IsZoomed, WS_CAPTION,
    };

    pub struct Detector;

    impl Detector {
        pub fn new() -> Self {
            Self
        }

        pub fn active(&mut self) -> bool {
            // SAFETY: plain Win32 queries; a window that has just closed makes
            // them fail, which reads as "not full screen".
            unsafe {
                let mut state = 0;
                if SHQueryUserNotificationState(&mut state) == 0
                    && state == QUNS_RUNNING_D3D_FULL_SCREEN
                {
                    return true;
                }
                let hwnd = GetForegroundWindow();
                !hwnd.is_null()
                    && IsWindowVisible(hwnd) != 0
                    && !is_shell_or_own(hwnd)
                    && !is_maximized(hwnd)
                    && covers_monitor(hwnd)
            }
        }
    }

    /// The desktop, Alt+Tab and Task View (all Explorer), the Start menu and
    /// search (`CoreWindow`) can cover the screen without being an app. Store
    /// apps aren't affected: their foreground window is an `ApplicationFrameWindow`.
    unsafe fn is_shell_or_own(hwnd: HWND) -> bool {
        unsafe {
            let mut buf = [0u16; 64];
            let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
            let class = String::from_utf16_lossy(&buf[..len]);
            let pid = process_of(hwnd);
            let shell = GetShellWindow();
            let in_shell_process = !shell.is_null() && pid == process_of(shell);
            pid == GetCurrentProcessId() || is_shell_ui(&class, in_shell_process)
        }
    }

    /// File Explorer's folder windows (`CabinetWClass`) usually live in the
    /// shell's process, but they are an app: F11 makes them full screen.
    fn is_shell_ui(class: &str, in_shell_process: bool) -> bool {
        class == "Windows.UI.Core.CoreWindow" || (in_shell_process && class != "CabinetWClass")
    }

    unsafe fn process_of(hwnd: HWND) -> u32 {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        pid
    }

    /// An ordinary maximized window also covers a monitor whose taskbar is
    /// hidden or absent. Full-screen windows drop their caption.
    unsafe fn is_maximized(hwnd: HWND) -> bool {
        unsafe {
            IsZoomed(hwnd) != 0 && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CAPTION == WS_CAPTION
        }
    }

    unsafe fn covers_monitor(hwnd: HWND) -> bool {
        unsafe {
            let mut w: RECT = std::mem::zeroed();
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
            !monitor.is_null()
                && GetWindowRect(hwnd, &mut w) != 0
                && GetMonitorInfoW(monitor, &mut info) != 0
                && covers(&w, &info.rcMonitor)
        }
    }

    fn covers(w: &RECT, m: &RECT) -> bool {
        w.left <= m.left && w.top <= m.top && w.right >= m.right && w.bottom >= m.bottom
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_window_must_cover_the_whole_monitor() {
            let r = |left, top, right, bottom| RECT {
                left,
                top,
                right,
                bottom,
            };
            let m = r(1920, 0, 3840, 1080);
            assert!(covers(&m, &m));
            assert!(covers(&r(1912, -8, 3848, 1088), &m));
            assert!(!covers(&r(1912, -8, 3848, 1040), &m)); // taskbar visible
            assert!(!covers(&r(0, 0, 1920, 1080), &m)); // another monitor
        }

        #[test]
        fn file_explorer_is_an_app_but_the_desktop_is_not() {
            assert!(!is_shell_ui("CabinetWClass", true));
            assert!(is_shell_ui("Progman", true));
            assert!(is_shell_ui("XamlExplorerHostIslandWindow", true));
            assert!(is_shell_ui("Windows.UI.Core.CoreWindow", false));
            assert!(!is_shell_ui("Chrome_WidgetWin_1", false));
        }

        #[test]
        fn detection_runs() {
            Detector::new().active();
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use core_foundation::base::{CFType, CFTypeRef, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::CFNumber;
    use core_foundation::string::{CFString, CFStringRef};
    use core_graphics::display::CGDisplay;
    use core_graphics::geometry::CGRect;
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowBounds, kCGWindowLayer,
        kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly, kCGWindowOwnerPID,
    };

    /// How long another app may take to answer.
    const AX_TIMEOUT_SECS: f32 = 0.25;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
        fn AXUIElementSetMessagingTimeout(element: CFTypeRef, seconds: f32) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: CFTypeRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> i32;
    }

    pub struct Detector;

    impl Detector {
        pub fn new() -> Self {
            Self
        }

        pub fn active(&mut self) -> bool {
            let Some((pid, bounds)) = front_window() else {
                return false;
            };
            if pid == std::process::id() as i32 {
                return false;
            }
            // The window's own answer is the reliable one: with the menu bar
            // and Dock hidden, a merely zoomed window fills the display too.
            says_full_screen(pid).unwrap_or_else(|| fills_a_display(&bounds))
        }
    }

    /// Owner and bounds of the frontmost ordinary window (layer 0, which
    /// leaves out the menu bar, the Dock and floating windows like the bell).
    fn front_window() -> Option<(i32, CGRect)> {
        let windows = copy_window_info(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        )?;
        windows.iter().find_map(|w| {
            // SAFETY: the list holds dictionaries with string keys, and the
            // keys are constants of the framework.
            let w: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(*w as CFDictionaryRef) };
            let number = |key: CFStringRef| {
                w.find(unsafe { CFString::wrap_under_get_rule(key) })?
                    .downcast::<CFNumber>()?
                    .to_i32()
            };
            if number(unsafe { kCGWindowLayer })? != 0 {
                return None;
            }
            let bounds = w
                .find(unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) })?
                .downcast::<CFDictionary>()?;
            Some((
                number(unsafe { kCGWindowOwnerPID })?,
                CGRect::from_dict_representation(&bounds)?,
            ))
        })
    }

    /// `None` if the window can't tell, or we may not ask.
    fn says_full_screen(pid: i32) -> Option<bool> {
        // SAFETY: the Create rule applies, so the wrapper releases it.
        let app = unsafe {
            let app = AXUIElementCreateApplication(pid);
            if app.is_null() {
                return None;
            }
            AXUIElementSetMessagingTimeout(app, AX_TIMEOUT_SECS);
            CFType::wrap_under_create_rule(app)
        };
        let window = attribute(&app, "AXFocusedWindow")?;
        // The timeout belongs to one element, so the window needs its own.
        // SAFETY: AXFocusedWindow is an AXUIElement.
        unsafe { AXUIElementSetMessagingTimeout(window.as_CFTypeRef(), AX_TIMEOUT_SECS) };
        attribute(&window, "AXFullScreen")?
            .downcast::<CFBoolean>()
            .map(bool::from)
    }

    fn attribute(element: &CFType, name: &str) -> Option<CFType> {
        let name = CFString::new(name);
        let mut value: CFTypeRef = std::ptr::null();
        // SAFETY: `element` is an AXUIElement, and on success `value` is ours to release.
        unsafe {
            let error = AXUIElementCopyAttributeValue(
                element.as_CFTypeRef(),
                name.as_concrete_TypeRef(),
                &mut value,
            );
            (error == 0 && !value.is_null()).then(|| CFType::wrap_under_create_rule(value))
        }
    }

    fn fills_a_display(w: &CGRect) -> bool {
        CGDisplay::active_displays()
            .unwrap_or_default()
            .into_iter()
            .any(|id| {
                let d = CGDisplay::new(id).bounds();
                w.origin.x == d.origin.x
                    && w.origin.y == d.origin.y
                    && w.size.width == d.size.width
                    && w.size.height == d.size.height
            })
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn detection_runs() {
            super::Detector::new().active();
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use x11rb::connection::Connection;
    use x11rb::errors::ReplyError;
    use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
    use x11rb::rust_connection::RustConnection;

    /// Connected on first use, and again after an error.
    pub struct Detector(Option<X11>);

    impl Detector {
        pub fn new() -> Self {
            Self(None)
        }

        pub fn active(&mut self) -> bool {
            if self.0.is_none() {
                self.0 = X11::connect();
            }
            match self.0.as_ref().map(X11::active) {
                Some(Ok(on)) => on,
                // The window closed just now: only this answer is lost.
                Some(Err(ReplyError::X11Error(_))) | None => false,
                Some(Err(ReplyError::ConnectionError(_))) => {
                    self.0 = None;
                    false
                }
            }
        }
    }

    struct X11 {
        conn: RustConnection,
        root: Window,
        active_window: Atom,
        state: Atom,
        fullscreen: Atom,
    }

    impl X11 {
        fn connect() -> Option<Self> {
            let (conn, screen) = RustConnection::connect(None).ok()?;
            let root = conn.setup().roots[screen].root;
            let atom = |name: &str| {
                let reply = conn.intern_atom(false, name.as_bytes()).ok()?.reply();
                Some(reply.ok()?.atom)
            };
            let active_window = atom("_NET_ACTIVE_WINDOW")?;
            let state = atom("_NET_WM_STATE")?;
            let fullscreen = atom("_NET_WM_STATE_FULLSCREEN")?;
            Some(Self {
                conn,
                root,
                active_window,
                state,
                fullscreen,
            })
        }

        fn active(&self) -> Result<bool, ReplyError> {
            let window = self
                .property(self.root, self.active_window, AtomEnum::WINDOW)?
                .first()
                .copied()
                .unwrap_or(0);
            Ok(window != 0
                && self
                    .property(window, self.state, AtomEnum::ATOM)?
                    .contains(&self.fullscreen))
        }

        fn property(
            &self,
            window: Window,
            property: Atom,
            kind: AtomEnum,
        ) -> Result<Vec<u32>, ReplyError> {
            let reply = self
                .conn
                .get_property(false, window, property, kind, 0, 64)?
                .reply()?;
            Ok(reply.value32().map(Iterator::collect).unwrap_or_default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_at_once_and_ends_after_a_moment() {
        let mut d = Debounced::default();
        assert!(!d.update(false));
        assert!(d.update(true));
        assert!(d.update(false)); // e.g. no active window for an instant
        assert!(d.update(true));
        assert!(d.update(false));
        assert!(!d.update(false));
        assert!(!d.update(false));
    }
}
