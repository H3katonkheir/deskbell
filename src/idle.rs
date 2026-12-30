//! How long ago the last input of any kind was, according to the system. Used
//! where typing can't be observed directly, so that a user who types without
//! touching the mouse isn't taken for being away. Software-generated input
//! counts too, which errs on the side of waiting.

#[cfg(windows)]
mod platform {
    use std::time::Duration;
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    pub struct Clock;

    impl Clock {
        pub fn new() -> Self {
            Self
        }

        /// `None` if the system can't tell.
        pub fn idle(&mut self) -> Option<Duration> {
            let mut info = LASTINPUTINFO {
                cbSize: size_of::<LASTINPUTINFO>() as u32,
                dwTime: 0,
            };
            // SAFETY: `info` is valid and its size is set.
            unsafe {
                (GetLastInputInfo(&mut info) != 0).then(|| {
                    // Both are milliseconds that wrap around after 49 days.
                    Duration::from_millis(GetTickCount().wrapping_sub(info.dwTime).into())
                })
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::time::Duration;

    const COMBINED_SESSION_STATE: i32 = 0;
    const HID_SYSTEM_STATE: i32 = 1;
    const ANY_INPUT_EVENT: u32 = !0;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }

    pub struct Clock;

    impl Clock {
        pub fn new() -> Self {
            Self
        }

        /// `None` if the system can't tell.
        pub fn idle(&mut self) -> Option<Duration> {
            // SAFETY: a plain query. The session state also has input that
            // doesn't come from local hardware, e.g. screen sharing.
            let secs = [COMBINED_SESSION_STATE, HID_SYSTEM_STATE]
                .map(|s| unsafe { CGEventSourceSecondsSinceLastEventType(s, ANY_INPUT_EVENT) });
            Duration::try_from_secs_f64(secs[0].min(secs[1])).ok()
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use std::time::Duration;
    use x11rb::connection::Connection;
    use x11rb::protocol::screensaver::ConnectionExt;
    use x11rb::rust_connection::RustConnection;

    /// How many calls to wait before connecting again after a failure.
    const RETRY_AFTER: u32 = 50;

    pub struct Clock {
        x11: Option<(RustConnection, u32)>,
        wait: u32,
    }

    impl Clock {
        pub fn new() -> Self {
            Self { x11: None, wait: 0 }
        }

        /// `None` if the system can't tell.
        pub fn idle(&mut self) -> Option<Duration> {
            if self.x11.is_none() {
                if self.wait > 0 {
                    self.wait -= 1;
                    return None;
                }
                self.x11 = RustConnection::connect(None).ok().map(|(conn, screen)| {
                    let root = conn.setup().roots[screen].root;
                    (conn, root)
                });
            }
            let idle = self.x11.as_ref().and_then(|(conn, root)| {
                let info = conn.screensaver_query_info(*root).ok()?.reply().ok()?;
                Some(Duration::from_millis(info.ms_since_user_input.into()))
            });
            if idle.is_none() {
                self.x11 = None;
                self.wait = RETRY_AFTER;
            }
            idle
        }
    }
}

pub use platform::Clock;

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    #[test]
    fn the_system_reports_an_idle_time() {
        assert!(super::Clock::new().idle().is_some());
    }
}
