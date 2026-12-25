//! `workstation-connect update` (CLI) and what the update listener and the daemon share.
//! Installed = version embedded by build.rs; latest = the latest GitHub release (`release.rs`), built
//! by CI for every push to main that touches laptop/.
//! Checking and auto-updating is its own systemd user unit (`listen.rs`), outside the daemon: the
//! update restarts the daemon.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tracing::{debug, error, info, warn};

pub mod listen;
pub mod push;
pub mod release;

use release::Release;

pub const COMMIT: &str = env!("WORKSTATION_CONNECT_COMMIT");
/// User-facing version "v<n>" (see build.rs), "unknown" without git history.
pub const VERSION: &str = env!("WORKSTATION_CONNECT_VERSION");
/// For diagnostics (selftest, log uploads): "v<n> (<short commit>)".
pub const VERSION_LONG: &str = concat!(
    env!("WORKSTATION_CONNECT_VERSION"),
    " (",
    env!("WORKSTATION_CONNECT_COMMIT_SHORT"),
    ")"
);
pub const USER_AGENT: &str = concat!("workstation-connect/", env!("WORKSTATION_CONNECT_VERSION"));

/// TRANSITIONAL (Nov 2026, versioning): updaters before v1 run this binary's `--version` right
/// after installing it and require "(<short commit>)" in it, else the update fails and the daemon
/// isn't restarted. So `--version` keeps the commit when the parent is `workstation-connect update`.
/// Remove once every laptop runs >= v1.
pub fn called_by_updater() -> bool {
    let ppid = std::os::unix::process::parent_id();
    let Ok(cmdline) = std::fs::read(format!("/proc/{ppid}/cmdline")) else {
        return false;
    };
    let mut args = cmdline.split(|&b| b == 0);
    let exe = args.next().unwrap_or_default();
    let name = exe.rsplit(|&b| b == b'/').next().unwrap_or_default();
    name == b"workstation-connect" && args.next() == Some(b"update")
}

/// A failed auto-update of a commit isn't retried for that commit within this time.
pub const FAILED_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// Set in the daemon status only when outdated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Update {
    pub installed: String,
    pub latest: String,
    pub state: UpdateState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    /// Waiting for a manual `workstation-connect update` (auto_update = false).
    Available,
    /// Auto-update running (unit workstation-connect-update-run).
    Updating,
    /// Auto-update of `latest` failed; retried after FAILED_BACKOFF (or a newer commit).
    Failed,
}

/// Outcome of the last finished update check, in the daemon status as `update_check` (None
/// before the first check, and for builds without a known commit).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    /// Unix seconds when the check finished.
    pub at: u64,
    pub outcome: CheckOutcome,
    /// Latest release's version (`v<n>`); None when the check failed.
    pub latest: Option<String>,
    /// Why the check failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    UpToDate,
    /// A newer release exists (details in `update`).
    Outdated,
    /// Network, no release yet, …: `update` keeps the previous result.
    Failed,
}

impl Check {
    pub fn new(res: &Result<(Release, bool)>, at: SystemTime) -> Self {
        let at = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        match res {
            Ok((latest, outdated)) => Self {
                at,
                outcome: if *outdated {
                    CheckOutcome::Outdated
                } else {
                    CheckOutcome::UpToDate
                },
                latest: Some(latest.version.clone()),
                error: None,
            },
            Err(e) => Self {
                at,
                outcome: CheckOutcome::Failed,
                latest: None,
                error: Some(format!("{e:#}")),
            },
        }
    }
}

/// A failed auto-update, kept in ~/.local/state/workstation-connect/update.failed ("<sha> <unix secs>")
/// so a listener restart doesn't retry it right away.
#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
    pub target: String,
    pub at: SystemTime,
}

impl Failed {
    pub fn parse(text: &str) -> Option<Self> {
        let mut it = text.split_whitespace();
        let target = it.next()?.to_string();
        let secs: u64 = it.next()?.parse().ok()?;
        Some(Self {
            target,
            at: UNIX_EPOCH + Duration::from_secs(secs),
        })
    }

    fn format(&self) -> String {
        let secs = self.at.duration_since(UNIX_EPOCH).unwrap_or_default();
        format!("{} {}\n", self.target, secs.as_secs())
    }

    /// Time left before `target` may be tried again; None: may install now.
    fn wait_for(&self, target: &str, now: SystemTime) -> Option<Duration> {
        if self.target != target {
            return None;
        }
        // Clock went back: treat as just failed.
        let age = now.duration_since(self.at).unwrap_or_default();
        FAILED_BACKOFF.checked_sub(age).filter(|d| !d.is_zero())
    }
}

fn failed_path() -> PathBuf {
    crate::config::state_dir().join("update.failed")
}

fn load_failed() -> Option<Failed> {
    let path = failed_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!("read {}: {e}", path.display());
            return None;
        }
    };
    let f = Failed::parse(&text);
    match &f {
        Some(f) => debug!(target_sha = %f.target, "last failed auto-update loaded"),
        None => warn!("{}: unreadable, ignored", path.display()),
    }
    f
}

fn save_failed(f: &Failed) {
    let path = failed_path();
    let res = std::fs::create_dir_all(crate::config::state_dir())
        .and_then(|()| std::fs::write(&path, f.format()));
    if let Err(e) = res {
        warn!("write {}: {e}", path.display());
    }
}

fn clear_failed() {
    let path = failed_path();
    match std::fs::remove_file(&path) {
        Ok(()) => debug!("failed-update state cleared"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("remove {}: {e}", path.display()),
    }
}

/// Path of the new binary when an update replaced the running one (/proc reports
/// "<path> (deleted)"), else None.
pub fn replaced_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.to_str()?.strip_suffix(" (deleted)").map(PathBuf::from)
}

/// The running binary; after an update replaced it, /proc reports "<path> (deleted)".
fn current_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|e| {
        debug!("current exe unknown ({e}): workstation-connect from PATH");
        "workstation-connect".into()
    });
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => s.into(),
        None => exe,
    }
}

/// `workstation-connect update`: install the latest release, restart the daemon if it runs.
pub async fn run(pause: bool) -> Result<()> {
    info!(installed = VERSION, "update: installing the latest release");
    let t = std::time::Instant::now();
    let r = install().await;
    match &r {
        Ok(()) => info!(elapsed_secs = t.elapsed().as_secs(), "update done"),
        Err(e) => error!(elapsed_secs = t.elapsed().as_secs(), "update failed: {e:#}"),
    }
    if pause {
        // Started from the menu in a fresh terminal: keep it open to read the result.
        println!("\nPress Enter to close");
        let mut s = String::new();
        if let Err(e) = std::io::stdin().read_line(&mut s) {
            debug!("stdin: {e}");
        }
    }
    r
}

/// ~/.cache/workstation-connect: update lock, kdeconnect sources and recipe.
pub(crate) fn cache_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        })
        .join("workstation-connect")
}

/// Held for the whole install: an auto-update and one from the menu must not run at once.
fn lock(cache: &std::path::Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    std::fs::create_dir_all(cache)?;
    let path = cache.join("update.lock");
    let f = std::fs::File::create(&path).with_context(|| format!("open {}", path.display()))?;
    // SAFETY: plain flock on an fd we own; released when the file closes.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!(
            "another workstation-connect update is running ({})",
            path.display()
        );
    }
    Ok(f)
}

/// The installed binary: the one on PATH, like the user unit's `env workstation-connect`.
fn installed_bin() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").context("PATH not set")?;
    std::env::split_paths(&path)
        .map(|d| d.join("workstation-connect"))
        .find(|f| f.is_file())
        .context("workstation-connect isn't on PATH: install it first (README)")
}

/// TRANSITIONAL (Dec 2026): updates used to compile here; drops that clone + build dir (GBs).
/// Remove once every laptop installs releases.
fn remove_build_leftovers(cache: &std::path::Path) {
    for dir in ["src", "target"].map(|d| cache.join(d)) {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => info!(dir = %dir.display(), "leftovers of compiled updates removed"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("remove {}: {e}", dir.display()),
        }
    }
}

/// Downloads the latest release over the installed binary; None: already installed.
fn install_release() -> Result<Option<Release>> {
    let bin = installed_bin()?;
    let release = release::latest_blocking()?;
    match release::build(&bin).map(|b| b.commit) {
        Ok(c) if c == release.commit => {
            info!(version = %release.version, "update: already installed");
            println!("already up to date: {}", release.version);
            return Ok(None);
        }
        Ok(c) => debug!(installed = %c, latest = %release.commit, "update: other build installed"),
        Err(e) => warn!("installed build unknown, replacing it: {e:#}"),
    }
    println!("downloading {}", release.version);
    release::install_blocking(&release, &bin)?;
    println!("installed {} ({})", release.version, bin.display());
    Ok(Some(release))
}

async fn install() -> Result<()> {
    let cache = cache_dir();
    let _lock = lock(&cache)?;
    tokio::task::spawn_blocking(install_release)
        .await
        .context("install task")??;
    remove_build_leftovers(&cache);
    let unit = "workstation-connect";
    let active = match Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", unit])
        .status()
        .await
    {
        Ok(s) => s.success(),
        Err(e) => {
            warn!("systemctl --user is-active {unit}: {e}: not restarting it");
            false
        }
    };
    debug!(unit, active, "update: daemon state");
    if active {
        let status = Command::new("systemctl")
            .args(["--user", "restart", unit])
            .status()
            .await
            .context("start systemctl")?;
        if !status.success() {
            bail!("systemctl --user restart {unit}: {status}");
        }
        println!("daemon restarted");
    }
    println!("workstation-connect updated");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_commit_waits_backoff() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let f = Failed {
            target: "aaa".into(),
            at: now - Duration::from_secs(10 * 60),
        };
        let left = FAILED_BACKOFF - Duration::from_secs(10 * 60);
        assert_eq!(f.wait_for("aaa", now), Some(left));
        assert_eq!(f.wait_for("bbb", now), None, "newer commit: try at once");
        assert_eq!(f.wait_for("aaa", now + FAILED_BACKOFF), None);
        assert_eq!(Failed::parse(&f.format()), Some(f));
        assert_eq!(Failed::parse("garbage"), None);
    }

    #[test]
    fn check_outcome() {
        let at = UNIX_EPOCH + Duration::from_secs(42);
        let release = Release {
            version: "v12".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            url: String::new(),
            sha256: String::new(),
            size: 0,
        };
        let c = Check::new(&Ok((release.clone(), false)), at);
        assert_eq!((c.at, c.outcome), (42, CheckOutcome::UpToDate));
        assert_eq!(c.latest.as_deref(), Some("v12"));
        assert_eq!(
            Check::new(&Ok((release.clone(), true)), at).outcome,
            CheckOutcome::Outdated
        );
        let c = Check::new(&Err(anyhow::anyhow!("no network")), at);
        assert_eq!(c.outcome, CheckOutcome::Failed);
        assert_eq!((c.latest, c.error.as_deref()), (None, Some("no network")));
        let v = serde_json::to_value(Check::new(&Ok((release, false)), at)).unwrap();
        assert_eq!(v["outcome"], "up_to_date");
    }

    #[test]
    fn version_has_commit() {
        assert!(VERSION == "unknown" || VERSION.starts_with('v'));
        let short = COMMIT.get(..7).unwrap_or(COMMIT);
        assert_eq!(VERSION_LONG, format!("{VERSION} ({short})"));
        assert!(COMMIT == "unknown" || COMMIT.len() == 40);
    }
}
