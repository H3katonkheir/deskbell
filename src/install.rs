//! Installing to a fixed, per-user location (no admin rights, no installer).
//!
//! MCP client configs store the full path of the binary, so a copy that lives
//! in Downloads breaks every agent setup once it's moved or re-downloaded. This
//! copies it to a stable home that self-update can still write to:
//!
//! * Windows: `%LOCALAPPDATA%\Programs\deskbell\deskbell.exe`, plus a Start menu shortcut.
//! * macOS / Linux: `~/.local/bin/deskbell` (plus an app-launcher entry on Linux).

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::autostart::{self, plain};

const BINARY: &str = if cfg!(windows) {
    "deskbell.exe"
} else {
    "deskbell"
};

pub fn install_path() -> Option<PathBuf> {
    let dirs = directories::BaseDirs::new()?;
    Some(if cfg!(windows) {
        dirs.data_local_dir()
            .join("Programs")
            .join("deskbell")
            .join(BINARY)
    } else {
        dirs.home_dir().join(".local").join("bin").join(BINARY)
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Running from the install location.
    Installed(PathBuf),
    /// Running from somewhere else; `target` is where it would go.
    Elsewhere {
        current: PathBuf,
        target: PathBuf,
    },
    /// A cargo build: installing a dev build by accident helps nobody.
    DevBuild,
    Unknown,
}

pub fn status() -> Status {
    let (Ok(current), Some(target)) = (std::env::current_exe(), install_path()) else {
        return Status::Unknown;
    };
    if same_file(&current, &target) {
        Status::Installed(target)
    } else if crate::update::is_dev_build(&current) {
        Status::DevBuild
    } else {
        Status::Elsewhere { current, target }
    }
}

/// Copies the running binary to the install location and adds a launcher.
/// Returns where it was installed.
pub fn install() -> Result<PathBuf, String> {
    let current = std::env::current_exe().map_err(|e| format!("Can't locate deskbell: {e}"))?;
    let target = install_path().ok_or("Can't find the home folder")?;
    if same_file(&current, &target) {
        return Ok(target);
    }
    let dir = target.parent().ok_or("Bad install path")?;
    fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;

    // Copy next to the target first, then swap it in.
    let staged = target.with_extension("installing");
    fs::copy(&current, &staged).map_err(|e| format!("Could not copy deskbell: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    if let Err(e) = replace(&staged, &target) {
        let _ = fs::remove_file(&staged);
        return Err(format!("Could not install: {e}"));
    }

    add_launcher(&target)?;
    autostart::retarget(&target)?;
    Ok(target)
}

fn stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Puts the binary `staged` in the place of `target` (same folder), which may
/// be running. If that fails, `target` is still what it was.
pub fn replace(staged: &Path, target: &Path) -> Result<(), String> {
    // Windows can rename a running exe but not replace it, so it's moved aside
    // (and deleted on the next start, once nothing runs it). Elsewhere the
    // rename replaces it, and processes running it keep their copy.
    let old = if cfg!(windows) && target.exists() {
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".old-{}", stamp()));
        let old = target.with_file_name(name);
        fs::rename(target, &old)
            .map_err(|e| format!("could not move the existing copy aside: {e}"))?;
        Some(old)
    } else {
        None
    };
    fs::rename(staged, target).map_err(|e| {
        if let Some(old) = old
            && let Err(undo) = fs::rename(&old, target)
        {
            return format!("{e}; the previous copy is now {} ({undo})", plain(&old));
        }
        e.to_string()
    })
}

/// Whether `name` is a file that installing or updating `binary` can leave
/// next to it. On macOS and Linux that folder holds other programs too.
fn is_leftover(name: &str, binary: &str) -> bool {
    if Path::new(binary).with_extension("installing") == Path::new(name) {
        return true;
    }
    match name.strip_prefix(binary) {
        Some(".update" | ".update.part") => true,
        Some(rest) => rest
            .strip_prefix(".old-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// Removes a binary that may be running.
fn remove_binary(path: &Path) -> std::io::Result<()> {
    let removed = fs::remove_file(path);
    // Windows can't delete a running exe (such as this one, when the installed
    // copy uninstalls itself), but it can move it out of the way.
    if cfg!(windows) && removed.is_err() {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let name = format!("deskbell-uninstalled-{}-{name}", stamp());
        return fs::rename(path, std::env::temp_dir().join(name));
    }
    removed
}

/// Removes the installed binary and what installs and updates left next to it.
fn remove_binaries(target: &Path) -> Vec<String> {
    let (Some(dir), Some(binary)) = (target.parent(), target.file_name()) else {
        return Vec::new();
    };
    let binary = binary.to_string_lossy();
    // The binary itself doesn't depend on being able to list the folder.
    let mut files = vec![target.to_path_buf()];
    let mut notes = Vec::new();
    let leftovers = fs::read_dir(dir).and_then(|entries| {
        entries
            .map(|entry| entry.map(|e| e.path()))
            .filter(|path| match path {
                Ok(path) => path
                    .file_name()
                    .is_some_and(|n| is_leftover(&n.to_string_lossy(), &binary)),
                Err(_) => true,
            })
            .collect::<std::io::Result<Vec<_>>>()
    });
    match leftovers {
        Ok(leftovers) => files.extend(leftovers),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => notes.push(format!(
            "Could not look for leftover files in {}: {e}",
            plain(dir)
        )),
    }
    for file in files {
        if let Err(e) = remove_binary(&file)
            && e.kind() != ErrorKind::NotFound
        {
            notes.push(format!(
                "Could not remove {} ({e}); close deskbell and agents using it, then delete it",
                plain(&file)
            ));
        }
    }
    notes
}

/// Starts the installed bell, which waits for this one to let go of the port.
pub fn relaunch(target: &Path) -> Result<(), String> {
    std::process::Command::new(target)
        .env(crate::update::RESTART_ENV, "1")
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Installed, but could not start it: {e}"))
}

/// Removes the login entry, launchers and the installed binary. Returns notes
/// for anything left behind.
pub fn uninstall() -> Vec<String> {
    let mut notes = Vec::new();
    if let Err(e) = autostart::disable() {
        notes.push(e);
    }
    if let Some(launcher) = launcher_path()
        && launcher.exists()
        && let Err(e) = fs::remove_file(&launcher)
    {
        notes.push(format!("Could not remove {}: {e}", launcher.display()));
    }
    if let Some(target) = install_path() {
        notes.extend(remove_binaries(&target));
        // On Windows the folder is ours alone; remove it once empty.
        if cfg!(windows)
            && let Some(dir) = target.parent()
        {
            let _ = fs::remove_dir(dir);
        }
    }
    notes
}

/// Start menu shortcut (Windows) or app-launcher entry (Linux).
fn launcher_path() -> Option<PathBuf> {
    let dirs = directories::BaseDirs::new()?;
    if cfg!(windows) {
        Some(
            dirs.config_dir()
                .join(r"Microsoft\Windows\Start Menu\Programs\Deskbell.lnk"),
        )
    } else if cfg!(target_os = "macos") {
        None
    } else {
        Some(dirs.data_dir().join("applications/deskbell.desktop"))
    }
}

fn add_launcher(target: &Path) -> Result<(), String> {
    let Some(path) = launcher_path() else {
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let quote = |p: &Path| plain(p).replace('\'', "''");
        let script = format!(
            "$s = (New-Object -ComObject WScript.Shell).CreateShortcut('{}'); \
             $s.TargetPath = '{}'; $s.WorkingDirectory = '{}'; \
             $s.Description = 'Deskbell'; $s.Save()",
            quote(&path),
            quote(target),
            quote(target.parent().unwrap_or(target)),
        );
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("Could not create the Start menu shortcut: {e}"))?;
        if !status.success() {
            return Err("Could not create the Start menu shortcut".into());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Deskbell\nComment=A desk bell AI agents ring to ask for your mouse and keyboard\nExec={}\nTerminal=false\nCategories=Utility;\n",
            autostart::desktop_exec(target)
        );
        fs::write(&path, entry).map_err(|e| format!("Could not write {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new, empty folder.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deskbell-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn replace_swaps_in_the_new_binary() {
        let dir = folder("replace");
        let (staged, target) = (dir.join("staged"), dir.join(BINARY));
        fs::write(&staged, "1").unwrap();
        replace(&staged, &target).unwrap();
        fs::write(&staged, "2").unwrap();
        replace(&staged, &target).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "2");
        assert!(!staged.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_replace_keeps_the_previous_binary() {
        let dir = folder("rollback");
        let target = dir.join(BINARY);
        fs::write(&target, "previous").unwrap();
        assert!(replace(&dir.join("missing"), &target).is_err());
        assert_eq!(names(&dir), [BINARY]);
        assert_eq!(fs::read_to_string(&target).unwrap(), "previous");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uninstalling_removes_leftovers_but_not_other_programs() {
        let dir = folder("leftovers");
        for suffix in ["", ".old-1767135862000", ".update", ".update.part"] {
            fs::write(dir.join(format!("{BINARY}{suffix}")), "").unwrap();
        }
        fs::write(dir.join("deskbell.installing"), "").unwrap();
        let others = ["deskbell-tool", "deskbell.old-notes", "other"];
        for other in others {
            fs::write(dir.join(other), "").unwrap();
        }
        assert!(remove_binaries(&dir.join(BINARY)).is_empty());
        assert_eq!(names(&dir), others);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Not a test: what the copy started by the next test runs.
    #[test]
    #[ignore]
    fn keep_running() {
        std::thread::sleep(std::time::Duration::from_secs(20));
    }

    #[test]
    fn a_running_binary_can_be_uninstalled() {
        let dir = folder("running");
        let target = dir.join(BINARY);
        fs::copy(std::env::current_exe().unwrap(), &target).unwrap();
        let mut running = std::process::Command::new(&target)
            .args(["--ignored", "--exact", "install::tests::keep_running"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let notes = remove_binaries(&target);
        let left = names(&dir);
        running.kill().unwrap();
        running.wait().unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert!(left.is_empty(), "{left:?}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
