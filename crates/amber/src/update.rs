//! `amber update`: replace an installed release with the newest one and start its
//! daemon again.

use crate::daemon::{self, Origin};
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

const CURRENT: &str = concat!("v", env!("CARGO_PKG_VERSION"));

type Result<T> = std::result::Result<T, String>;

/// The new release is unpacked and tried next to the installed one, and the daemon is
/// down only while the two change places. If the new daemon does not start, the old
/// release and its daemon come back. Returns what to tell the user.
pub fn update(force: bool) -> Result<String> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).map_err(|e| e.to_string())?;
    let home = exe.parent().unwrap_or(Path::new("/"));
    // Only a release carries its installer.
    let installer = home.join("install.sh");
    if !home.ends_with("lib/amber") || !installer.exists() {
        return Err(format!("{} was not installed from a release", exe.display()));
    }
    let tag = match std::env::var("AMBER_RELEASE") {
        Ok(tag) if tag != "latest" => tag,
        _ => latest()?,
    };
    if tag == CURRENT {
        return Ok(format!("amber {CURRENT} is the latest release"));
    }
    daemon_to_stop(force)?;

    let stage = home.with_file_name(".amber-update");
    let failed = |e: io::Error| format!("cannot write next to {}: {e}", home.display());
    fs::create_dir_all(&stage).map_err(failed)?;
    let lock = fs::File::open(&stage).map_err(failed)?;
    lock.try_lock().map_err(|_| "another update is running".to_string())?;
    let done = replace(home, &stage, &installer, &tag, force);
    let _ = fs::remove_dir_all(&stage);
    done?;
    Ok(format!(
        "amber {CURRENT} -> {tag}\n\
         Templates still work, with the guest kernel they were built with: \
         run 'amber template' again to renew one."
    ))
}

fn replace(home: &Path, stage: &Path, installer: &Path, tag: &str, force: bool) -> Result<()> {
    // An update that was cut short can have left something.
    let (prefix, old) = (stage.join("new"), stage.join("old"));
    for dir in [&prefix, &old] {
        let _ = fs::remove_dir_all(dir);
    }
    eprintln!("amber: downloading {tag}");
    let out = Command::new("sh")
        .arg(installer)
        .env("PREFIX", &prefix)
        .env("AMBER_RELEASE", tag)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run the installer: {e}"))?;
    if !out.status.success() {
        return Err(format!("{}\n{tag} was not installed", String::from_utf8_lossy(&out.stderr).trim_end()));
    }
    let new = prefix.join("lib/amber");
    let runs = Command::new(new.join("amber")).arg("--version").stdin(Stdio::null()).output();
    if !runs.is_ok_and(|o| o.status.success()) {
        return Err(format!("{tag} does not run on this machine, so it was not installed"));
    }

    let origin = daemon_to_stop(force)?;
    let restart = || origin.as_ref().is_none_or(|o| start(home, o));
    daemon::shutdown().map_err(|e| format!("cannot stop the daemon: {e}"))?;
    if let Err(e) = swap(&new, home, &old) {
        restart();
        return Err(format!("cannot replace {}: {e}", home.display()));
    }
    if restart() {
        return Ok(());
    }
    let _ = daemon::shutdown();
    swap(&old, home, &new)
        .map_err(|e| format!("the daemon of {tag} did not start, and {CURRENT} cannot be put back: {e}"))?;
    let state = if restart() { "" } else { ", but its daemon did not start: run 'amber up'" };
    Err(format!("the daemon of {tag} did not start; {CURRENT} is back{state}"))
}

/// Move `home` to `aside` and `from` to `home`, or leave `home` where it was.
fn swap(from: &Path, home: &Path, aside: &Path) -> io::Result<()> {
    fs::rename(home, aside)?;
    fs::rename(from, home).inspect_err(|_| {
        let _ = fs::rename(aside, home);
    })
}

/// Start the daemon as it was started before: it reads `amber.toml` from its directory
/// and hands its environment to every machine.
fn start(home: &Path, origin: &Origin) -> bool {
    Command::new(home.join("amber"))
        .arg("up")
        .current_dir(&origin.dir)
        .env_clear()
        .envs(origin.env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// How to start the running daemon again, if there is one. An error if stopping it
/// would end a machine, unless `force`.
fn daemon_to_stop(force: bool) -> Result<Option<Origin>> {
    if !daemon::running() {
        return Ok(None);
    }
    let ask = || {
        daemon::origin()
            .map_err(|e| format!("cannot restart the running daemon ({e}); run 'amber down' first"))
    };
    let mut origin = ask()?;
    // The machine of a command that has just returned is listed a little longer.
    for _ in 0..10 {
        if force || origin.vms.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        origin = ask()?;
    }
    if force || origin.vms.is_empty() {
        return Ok(Some(origin));
    }
    let vms: Vec<_> = origin.vms.iter().map(|v| format!("  {}  {}", v.id, v.reference)).collect();
    Err(format!(
        "the update would end these machines; stop them, or use 'amber update --force':\n{}",
        vms.join("\n")
    ))
}

/// The tag of the newest release: where GitHub sends the address of the latest one.
fn latest() -> Result<String> {
    let repo = std::env::var("AMBER_REPO").unwrap_or_else(|_| "lupodevelop/amber".into());
    let url = format!("https://github.com/{repo}/releases/latest");
    let out = Command::new("curl")
        .args(["-fsSI", "--max-time", "10", "-o", "/dev/null", "-w", "%{redirect_url}", &url])
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let to = String::from_utf8_lossy(&out.stdout);
    match to.rsplit_once("/tag/") {
        Some((_, tag)) if out.status.success() => Ok(tag.to_string()),
        _ => Err(format!("no release found at {url}")),
    }
}
