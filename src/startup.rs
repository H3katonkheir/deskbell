//! Telling the user why deskbell can't start. The widget usually has no
//! console, so a message on stderr alone would go unseen.

use std::time::Duration;

/// Set when `deskbell mcp` starts the bell: the agent gets the error, and two
/// agents starting the bell at the same moment is not worth a dialog.
pub const QUIET_ENV: &str = "DESKBELL_QUIET_START";

/// Reports `message` and exits.
pub fn fail(message: &str) -> ! {
    eprintln!("deskbell: {message}");
    if std::env::var_os(QUIET_ENV).is_none() {
        show(message);
    }
    std::process::exit(1);
}

#[cfg(windows)]
fn show(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
    let (text, title) = (wide(message), wide("Deskbell"));
    // SAFETY: both strings end in a NUL and outlive the call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

#[cfg(not(windows))]
fn show(message: &str) {
    use std::io::IsTerminal;
    if std::io::stderr().is_terminal() {
        return;
    }
    // The message is passed as an argument, never as part of a script.
    let mut command = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("osascript");
        c.args(["-e", "on run argv", "-e"])
            .arg("display alert \"Deskbell\" message (item 1 of argv)")
            .args(["-e", "end run", "--", message]);
        c
    } else {
        let mut c = std::process::Command::new("notify-send");
        c.args(["--app-name=Deskbell", "--", "Deskbell", message]);
        c
    };
    let _ = command.status();
}

/// Why the port can't be used, in words that say what to do about it.
pub fn port_problem(port: u16, error: &str) -> String {
    if bell_answers(port) {
        return "Deskbell is already running. Look for the bell on your desktop; its hover menu \
                has the settings."
            .to_owned();
    }
    let file = crate::config::Config::path()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!(
        "Deskbell can't start because it can't use port {port} ({error}). Another program is \
         probably using it. Close that program, or choose another port in {file}"
    )
}

fn bell_answers(port: u16) -> bool {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(2)))
        .build()
        .into();
    agent
        .get(format!("http://127.0.0.1:{port}/status"))
        .call()
        .ok()
        .and_then(|mut r| r.body_mut().read_to_string().ok())
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .is_some_and(|status| status.get("auto_grant_in_secs").is_some())
}

/// A library the window needs that isn't there. winit loads it while creating
/// the window and panics without it.
#[cfg(target_os = "linux")]
pub fn missing_library() -> Option<&'static str> {
    let x11 = std::env::var_os("DISPLAY").is_some();
    (x11 && xkbcommon_dl::x11::xkbcommon_x11_option().is_none()).then_some(
        "The library libxkbcommon-x11 is missing. Install it and start deskbell again. The \
         package is libxkbcommon-x11-0 on Debian and Ubuntu, and libxkbcommon-x11 on Fedora \
         and Arch.",
    )
}
