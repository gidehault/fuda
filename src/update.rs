//! Fuda is a fork of Kanzo and has no releases: it never checks for or installs one. A board
//! still restarts when its program is replaced on disk, as by `cargo install`.

#[cfg(unix)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(not(unix))]
use std::time::Duration;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

pub const NO_RELEASES: &str = "Fuda is a fork of Kanzo and has no releases: update it by pulling \
     https://github.com/gidehault/fuda and running `cargo install --path .`";

#[cfg(not(unix))]
const SERVICE_STOP: Duration = Duration::from_secs(10);

/// Always None: there are no releases to check, so nothing goes over the network.
pub fn latest(_now: bool) -> Option<String> {
    None
}

pub fn newer(version: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> { v.split(['.', '-', '+']).take(3).map(|p| p.parse().unwrap_or(0)).collect() };
    parts(version) > parts(CURRENT)
}

/// Always None: nothing but a rebuild from source updates Fuda.
pub fn updated_by() -> Option<&'static str> {
    None
}

/// The program itself: without Homebrew, no other path follows an update.
#[cfg(unix)]
pub fn lasting(exe: PathBuf) -> PathBuf {
    exe
}

pub fn install() -> Result<PathBuf, String> {
    Err(NO_RELEASES.into())
}

pub fn remove_old_exes(exe: &Path) {
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name()) else { return };
    let prefix = format!("{}.", name.to_string_lossy());
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if file.starts_with(&prefix) && file.ends_with(".old") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
fn restart_args(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let mut args: Vec<OsString> = args.collect();
    // First, since it isn't an option of a subcommand like `network on`.
    if !args.iter().any(|a| a == "--no-open") {
        args.insert(0, "--no-open".into());
    }
    args
}

/// Same process, so the port, the data folder and a running service stay.
#[cfg(unix)]
pub fn restart(exe: &Path) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    Command::new(exe).args(restart_args(std::env::args_os().skip(1))).exec()
}

#[cfg(not(unix))]
pub fn restart(_exe: &Path) -> std::io::Error {
    if let Err(e) = crate::service::restart() {
        return std::io::Error::other(e.to_string());
    }
    std::thread::sleep(SERVICE_STOP);
    std::io::Error::other("the service did not restart")
}

/// On Windows only the service's board can restart: a running program can't replace itself there.
pub fn can_restart(home: &Path) -> bool {
    cfg!(unix) || crate::service::is_task_board(home)
}

/// The program file this process started from. `cargo install` or a package manager
/// replaces it with a new file, and a running process keeps the old one, so
/// each long-running process watches for that and runs the new program in its place.
#[cfg(unix)]
#[derive(Clone)]
pub struct Exe {
    path: PathBuf,
    stamp: (u64, std::time::SystemTime),
}

#[cfg(unix)]
impl Exe {
    pub fn current() -> Option<Exe> {
        let path = lasting(std::env::current_exe().ok()?);
        let stamp = stamp(&path)?;
        Some(Exe { path, stamp })
    }

    /// One `stat`, cheap enough to check on every message.
    pub fn changed(&self) -> bool {
        stamp(&self.path).is_some_and(|s| s != self.stamp)
    }

    /// The new program, once it runs: a file still being written doesn't, and the next check tries again.
    pub fn replacement(&self) -> Option<&Path> {
        let runs = Command::new(&self.path)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        (self.changed() && runs).then_some(&self.path)
    }
}

#[cfg(unix)]
fn stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.ino(), meta.modified().ok()?))
}

/// Runs the new program as this process, with the same arguments.
#[cfg(unix)]
pub fn exec(exe: &Path, env: Option<(&str, &std::ffi::OsStr)>) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(exe);
    cmd.args(std::env::args_os().skip(1));
    if let Some((key, value)) = env {
        cmd.env(key, value);
    }
    cmd.exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("99.0.0"));
        assert!(!newer(CURRENT));
        assert!(!newer("0.0.1"));
        assert!(!newer("not a version"));
    }

    #[test]
    fn removes_only_old_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let keep = ["kanzo.exe", "kanzo.exe.bak", "other.exe.old", "kanzo.old"];
        for f in keep.iter().chain(&["kanzo.exe.0.2.1.old", "kanzo.exe.0.3.0.old"]) {
            std::fs::write(tmp.path().join(f), "").unwrap();
        }
        remove_old_exes(&tmp.path().join("kanzo.exe"));
        let mut left: Vec<_> =
            std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["kanzo.exe", "kanzo.exe.bak", "kanzo.old", "other.exe.old"]);
    }

    #[test]
    fn offers_no_update_and_refuses_to_install() {
        assert_eq!(latest(true), None);
        assert_eq!(install().unwrap_err(), NO_RELEASES);
    }

    #[test]
    #[cfg(unix)]
    fn restarts_without_opening_a_tab() {
        let args = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(restart_args(args(&["--port", "4300"]).into_iter()), args(&["--no-open", "--port", "4300"]));
        assert_eq!(restart_args(args(&["network", "on"]).into_iter()), args(&["--no-open", "network", "on"]));
        assert_eq!(restart_args(args(&["--no-open"]).into_iter()), args(&["--no-open"]));
    }
}
