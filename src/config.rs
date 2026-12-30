use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_PORT: u16 = 47_321;

/// How the widget decides that *the user* (not an agent) moved the mouse.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Detection {
    /// Only physical mouse input counts (Windows). Software-injected input,
    /// e.g. an agent's own computer-use tool, is ignored, and synthetic
    /// clicks on the bell are rejected.
    Hardware,
    /// Any cursor movement not made by this server's own mouse_* tools counts.
    Movement,
}

/// Colour theme of the settings window.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follow the operating system.
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Local port of the HTTP / MCP endpoint (restart required).
    pub port: u16,
    /// Seconds the cursor must stay still while the bell rings before access
    /// is granted automatically. 0 disables auto-granting.
    pub auto_grant_idle_secs: u64,
    /// Length of a lease in seconds (agents may renew).
    pub lease_secs: u64,
    /// Cursor movement (in pixels) that counts as "the user moved the mouse".
    pub move_threshold_px: i32,
    /// Grant requests without asking ("auto-fire"); agents still take turns
    /// and moving the mouse still takes control back. Deliberately not saved:
    /// every start begins with auto-fire off.
    #[serde(skip)]
    pub auto_fire: bool,
    /// Show the agent/task speech bubble.
    pub show_bubble: bool,
    pub detection: Detection,
    /// Hardware mode: cursor jumps that produce no input event at all
    /// (`SetCursorPos`, or input the hook can't see, e.g. over elevated
    /// windows) are attributed to the user. Safer; turn off if your agent's
    /// tools move the cursor with `SetCursorPos` (e.g. pyautogui).
    pub unexplained_moves_are_user: bool,
    /// Hardware mode: physical key presses also take control back.
    pub keyboard_takes_back: bool,
    pub theme: Theme,
    /// Fade the bell to a plain outline when nothing has happened for a while.
    pub simplify_when_idle: bool,
    /// Seconds without activity or hovering before the bell is simplified.
    pub simplify_after_secs: u64,
    /// While the user is in a full-screen app, hide the bell and decline requests.
    pub hide_in_fullscreen: bool,
    /// Look for a new version once a day (installing is always a click).
    pub auto_update: bool,
    /// Last window position (physical pixels; points on macOS), restored on start.
    pub window_pos: Option<[f32; 2]>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            auto_grant_idle_secs: 30,
            lease_secs: 60,
            move_threshold_px: 8,
            auto_fire: false,
            show_bubble: true,
            detection: Detection::Hardware,
            unexplained_moves_are_user: true,
            keyboard_takes_back: true,
            theme: Theme::System,
            simplify_when_idle: true,
            simplify_after_secs: 30,
            hide_in_fullscreen: true,
            auto_update: true,
            window_pos: None,
        }
    }
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("dev", "deskbell", "deskbell")
            .map(|d| d.config_dir().join("config.json"))
    }

    /// The saved settings, and what was wrong with them (empty if nothing).
    pub fn load() -> (Self, Vec<String>) {
        let Some(path) = Self::path() else {
            return (Self::default(), Vec::new());
        };
        match std::fs::read(&path) {
            Ok(bytes) => Self::parse(&bytes),
            Err(e) if e.kind() == ErrorKind::NotFound => (Self::default(), Vec::new()),
            Err(e) => Self::unreadable(&e.to_string()),
        }
    }

    /// Nothing in the file can be used. The user may have switched
    /// auto-allowing off, so it isn't switched on without them.
    fn unreadable(why: &str) -> (Self, Vec<String>) {
        let config = Self {
            auto_grant_idle_secs: 0,
            ..Self::default()
        };
        let problem = format!(
            "The settings could not be read ({why}). The defaults are used, with automatic \
             allowing off."
        );
        (config, vec![problem])
    }

    /// Reads each setting on its own, so that an invalid one doesn't reset the others.
    fn parse(bytes: &[u8]) -> (Self, Vec<String>) {
        // Some Windows editors start the file with a byte order mark.
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        let saved: Map<String, Value> = match serde_json::from_slice(bytes) {
            Ok(saved) => saved,
            Err(e) => return Self::unreadable(&e.to_string()),
        };
        let mut config = Self::default();
        let mut problems = Vec::new();
        let mut good = Map::new();
        for (key, value) in saved {
            good.insert(key.clone(), value.clone());
            match serde_json::from_value(Value::Object(good.clone())) {
                Ok(c) => config = c,
                Err(_) => {
                    good.remove(&key);
                    let instead = if key == "auto_grant_idle_secs" {
                        good.insert(key.clone(), 0.into());
                        config.auto_grant_idle_secs = 0;
                        "automatic allowing is off"
                    } else {
                        "the default is used"
                    };
                    problems.push(format!("{key}: {value} is not valid, so {instead}."));
                }
            }
        }
        (config, problems)
    }

    /// Keeps a copy of a settings file that had problems, since the next save
    /// replaces it. Returns where the copy is.
    pub fn back_up() -> Option<PathBuf> {
        let path = Self::path()?;
        let copy = path.with_file_name("config.invalid.json");
        std::fs::copy(path, &copy).ok()?;
        Some(copy)
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::path() else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_atomically(&path, serde_json::to_string_pretty(self)?.as_bytes())
    }

    pub fn broker_settings(&self) -> crate::broker::Settings {
        crate::broker::Settings {
            idle_grant: (self.auto_grant_idle_secs > 0)
                .then(|| Duration::from_secs(self.auto_grant_idle_secs)),
            lease: Duration::from_secs(self.lease_secs.max(5)),
            move_threshold: self.move_threshold_px.max(1),
            auto_fire: self.auto_fire,
        }
    }
}

/// Replaces `path` in one step, so a crash or a full disk can't leave half a file.
fn write_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    // Write through a symlink (e.g. into a dotfiles folder) instead of replacing it.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let temporary = path.with_extension("json.tmp");
    let written = std::fs::File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invalid_setting_leaves_the_others_alone() {
        let (config, problems) = Config::parse(
            br#"{"port": 5000, "theme": "purple", "auto_grant_idle_secs": 0, "from_the_future": 1}"#,
        );
        let expected = Config {
            port: 5000,
            auto_grant_idle_secs: 0,
            ..Config::default()
        };
        assert_eq!(config, expected);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("theme: \"purple\""));
    }

    #[test]
    fn auto_allowing_stays_off_when_its_setting_is_invalid() {
        for file in [
            &br#"{"auto_grant_idle_secs": -1, "port": 5000}"#[..],
            br#"{"auto_grant_idle_secs": 0, "por"#,
            b"[]",
            b"",
        ] {
            let (config, problems) = Config::parse(file);
            assert_eq!(config.auto_grant_idle_secs, 0);
            assert_eq!(problems.len(), 1);
        }
    }

    #[test]
    fn saved_settings_load_without_problems() {
        let config = Config {
            theme: Theme::Dark,
            window_pos: Some([1.0, 2.0]),
            ..Config::default()
        };
        let mut file = b"\xef\xbb\xbf".to_vec();
        file.extend(serde_json::to_vec(&config).unwrap());
        assert_eq!(Config::parse(&file), (config, vec![]));
        assert_eq!(Config::parse(b"{}"), (Config::default(), vec![]));
    }

    #[test]
    fn writing_replaces_the_file_and_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("deskbell-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        write_atomically(&path, b"first, longer").unwrap();
        write_atomically(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
