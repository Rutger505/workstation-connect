//! Outdated-install check + auto-update (daemon) and `workstation-connect update` (CLI).
//! Installed = version embedded by build.rs; latest = the latest GitHub release (`release.rs`), built
//! by CI for every push to main that touches laptop/.
//! Trigger: release notices via ntfy (`push.rs`), network reconnects, requests; slow poll as fallback.
//! Auto-update: `workstation-connect update` in its own transient unit (`systemd-run --user`), outside the
//! daemon's cgroup: the update restarts the daemon unit, which would kill a child of it.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::Notify;
use tracing::{debug, error, info, trace, warn};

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

/// Fallback poll: release notices arrive via ntfy (`push.rs`).
const EVERY: Duration = Duration::from_secs(30 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);
/// Until the first check succeeds (boot: network/DNS not up yet) retries start here and double
/// up to RETRY, so an update right after start isn't 5 min late.
const STARTUP_RETRY: Duration = Duration::from_secs(5);
/// A failed auto-update of a commit isn't retried for that commit within this time.
pub const FAILED_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// Transient unit running the auto-update.
pub const UNIT: &str = "workstation-connect-update";
/// Poll interval while the update unit runs; give up (stop it) after MAX_UPDATE.
const UPDATE_POLL: Duration = Duration::from_secs(5);
const MAX_UPDATE: Duration = Duration::from_secs(15 * 60);
/// Wake-up granularity: monotonic sleeps stop during suspend, wall clock doesn't.
const TICK: Duration = Duration::from_secs(60);

/// Settle time after a (re)connect before checking: DNS/route and NM's own connectivity check.
const AFTER_RECONNECT: Duration = Duration::from_secs(10);

/// Set in the daemon status only when outdated.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Update {
    pub installed: String,
    pub latest: String,
    pub state: UpdateState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    /// Waiting for a manual `workstation-connect update` (auto_update = false).
    Available,
    /// Auto-update running (unit workstation-connect-update).
    Updating,
    /// Auto-update of `latest` failed; retried after FAILED_BACKOFF (or a newer commit).
    Failed,
}

/// Outcome of the last finished update check, in the daemon status as `update_check` (None
/// before the first check, and for builds without a known commit).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    /// Unix seconds when the check finished.
    pub at: u64,
    pub outcome: CheckOutcome,
    /// Latest release's version (`v<n>`); None when the check failed.
    pub latest: Option<String>,
    /// Why the check failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    UpToDate,
    /// A newer release exists (details in `update`).
    Outdated,
    /// Network, no release yet, …: `update` keeps the previous result.
    Failed,
}

impl Check {
    fn new(res: &Result<(Release, bool)>, at: SystemTime) -> Self {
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

/// Asks the watch loop to check now; fires once that check's result is in the status (before
/// an auto-update starts). Dropped unanswered when the loop is gone.
pub type CheckRequest = tokio::sync::oneshot::Sender<()>;

/// A failed auto-update, kept in ~/.local/state/workstation-connect/update.failed ("<sha> <unix secs>")
/// so a daemon restart doesn't retry it right away.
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

/// Auto-install `target` now? Not when its last try failed less than FAILED_BACKOFF ago.
pub fn may_install(target: &str, failed: Option<&Failed>, now: SystemTime) -> bool {
    !failed.is_some_and(|f| {
        f.target == target
            && now
                .duration_since(f.at)
                .is_ok_and(|age| age < FAILED_BACKOFF)
    })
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

async fn unit_active() -> bool {
    match Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", UNIT])
        .status()
        .await
    {
        Ok(s) => {
            trace!(active = s.success(), "{UNIT} state");
            s.success()
        }
        Err(e) => {
            warn!("systemctl --user is-active {UNIT}: {e}");
            false
        }
    }
}

/// Starts `workstation-connect update` as transient user unit; returns once queued.
async fn start_unit() -> Result<()> {
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--unit", UNIT, "--collect", "--quiet"])
        .arg("--description=workstation-connect auto-update");
    // `update` finds the install on PATH, which the user manager's environment may lack.
    if std::env::var_os("PATH").is_some() {
        cmd.arg("--setenv=PATH");
    }
    let out = cmd
        .arg("--")
        .arg(current_exe())
        .arg("update")
        .output()
        .await
        .context("start systemd-run")?;
    if !out.status.success() {
        bail!(
            "systemd-run: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    debug!("{UNIT} started");
    Ok(())
}

/// Waits for the update unit to end. A successful update restarts the daemon, so returning at
/// all means it failed. Gives up (stops the unit) after MAX_UPDATE.
async fn wait_unit() -> Result<()> {
    let start = std::time::Instant::now();
    while unit_active().await {
        if start.elapsed() > MAX_UPDATE {
            match Command::new("systemctl")
                .args(["--user", "stop", UNIT])
                .status()
                .await
            {
                Ok(s) if s.success() => {}
                Ok(s) => warn!("systemctl --user stop {UNIT}: {s}"),
                Err(e) => warn!("systemctl --user stop {UNIT}: {e}"),
            }
            bail!(
                "still running after {} min: stopped",
                MAX_UPDATE.as_secs() / 60
            );
        }
        tokio::time::sleep(UPDATE_POLL).await;
    }
    bail!("ended without restarting the daemon (journalctl --user -u {UNIT})")
}

/// Why the watch loop checks now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    Timer,
    Reconnected,
    Requested,
    /// Release published or (re)connect of the ntfy stream.
    Pushed,
}

/// Sleeps `wait` (wall clock, see TICK), cut short by a network (re)connect (after a settle
/// time), a push notice or a check request (at once). Requests land in `waiting`.
async fn wait_next(
    wait: Duration,
    reconnected: &Notify,
    pushed: &Notify,
    requests: &mut tokio::sync::mpsc::Receiver<CheckRequest>,
    waiting: &mut Vec<CheckRequest>,
) -> Wake {
    let next = SystemTime::now() + wait;
    // recv() on a closed channel returns None at once: stop polling it then.
    let mut open = true;
    while SystemTime::now() < next {
        tokio::select! {
            _ = tokio::time::sleep(TICK.min(wait)) => {}
            r = requests.recv(), if open => match r {
                Some(tx) => {
                    waiting.push(tx);
                    return Wake::Requested;
                }
                None => {
                    debug!("check request channel closed: timer and reconnects only");
                    open = false;
                }
            },
            _ = pushed.notified() => return Wake::Pushed,
            _ = reconnected.notified() => {
                // Connect events come in bursts (primary + connectivity): settle, then drop
                // the stored permit so the burst gives one check. A request ends the settle.
                tokio::select! {
                    _ = tokio::time::sleep(AFTER_RECONNECT) => {}
                    Some(tx) = requests.recv(), if open => waiting.push(tx),
                }
                let _ = tokio::time::timeout(Duration::ZERO, reconnected.notified()).await;
                return Wake::Reconnected;
            }
        }
    }
    Wake::Timer
}

/// Wait after the `fails`-th failed check in a row: STARTUP_RETRY doubling up to RETRY until a
/// check has succeeded since start, RETRY after that.
fn retry_after(fails: u32, ever_ok: bool) -> Duration {
    if ever_ok {
        return RETRY;
    }
    STARTUP_RETRY
        .saturating_mul(1 << fails.saturating_sub(1).min(16))
        .min(RETRY)
}

/// Answers every pending check request, including those that came in during the check.
fn answer(
    waiting: &mut Vec<CheckRequest>,
    requests: &mut tokio::sync::mpsc::Receiver<CheckRequest>,
) {
    while let Ok(tx) = requests.try_recv() {
        waiting.push(tx);
    }
    if !waiting.is_empty() {
        debug!(requests = waiting.len(), "answering check requests");
    }
    for tx in waiting.drain(..) {
        // Err: the asking client gave up (menu timeout); nothing to do.
        if tx.send(()).is_err() {
            trace!("check requester gone");
        }
    }
}

/// The latest release and whether it's newer than this build.
async fn check_once() -> Result<(Release, bool)> {
    let latest = tokio::task::spawn_blocking(release::latest_blocking)
        .await
        .context("release check task")??;
    let newer = latest.commit != COMMIT && latest.newer_than(VERSION);
    Ok((latest, newer))
}

/// Daemon task: reports the outdated state on every successful check (None: up to date) and
/// every check's outcome. Errors keep the old outdated state. Never runs for builds without a
/// known commit. Checks every EVERY, after a network (re)connect (`reconnected`, short settle),
/// on a push notice (`pushed`, see push.rs; one during a check gives one more check after it)
/// and on request (`requests`, answered once the result is reported). `auto`: install right
/// away in unit workstation-connect-update; `on_failed` runs after a failed auto-update.
pub async fn watch(
    auto: bool,
    report: impl Fn(Option<Update>),
    report_check: impl Fn(Check),
    on_failed: impl Fn(),
    reconnected: &Notify,
    pushed: &Notify,
    mut requests: tokio::sync::mpsc::Receiver<CheckRequest>,
) {
    if COMMIT == "unknown" {
        info!("update check off: build commit unknown");
        return;
    }
    let mut waiting = Vec::new();
    if unit_active().await {
        info!("auto-update already running ({UNIT}): waiting for it");
        report(Some(Update {
            installed: VERSION.into(),
            latest: "?".into(),
            state: UpdateState::Updating,
        }));
        if let Err(e) = wait_unit().await {
            warn!("auto-update: {e:#}");
            on_failed();
        }
        report(None);
    } else {
        debug!("first update check: right away");
    }
    let mut failed = load_failed();
    // Failed checks in a row, and whether any check succeeded since start.
    let mut fails: u32 = 0;
    let mut ever_ok = false;
    loop {
        debug!(requests = waiting.len(), "checking for updates");
        let t = std::time::Instant::now();
        let res = check_once().await;
        debug!(
            elapsed_ms = t.elapsed().as_millis() as u64,
            ok = res.is_ok(),
            "update check done"
        );
        report_check(Check::new(&res, SystemTime::now()));
        if res.is_ok() {
            if !ever_ok {
                info!(failed_before = fails, "first update check since start succeeded");
            }
            ever_ok = true;
            fails = 0;
        }
        let wait = match res {
            Ok((_, false)) => {
                debug!("workstation-connect up to date ({VERSION_LONG})");
                report(None);
                answer(&mut waiting, &mut requests);
                EVERY
            }
            Ok((latest, true)) => {
                let mut u = Update {
                    installed: VERSION.into(),
                    latest: latest.version.clone(),
                    state: UpdateState::Available,
                };
                let install = if !auto {
                    info!("update available: {} → {}", u.installed, u.latest);
                    false
                } else if !may_install(&latest.commit, failed.as_ref(), SystemTime::now()) {
                    info!(
                        "update {} → {}: failed before, retrying after {} min or a newer commit",
                        u.installed,
                        u.latest,
                        FAILED_BACKOFF.as_secs() / 60
                    );
                    u.state = UpdateState::Failed;
                    false
                } else {
                    info!("auto-update: {} → {}, installing", u.installed, u.latest);
                    u.state = UpdateState::Updating;
                    true
                };
                report(Some(u.clone()));
                // Before installing: the install can take a while, the asker wants the state.
                answer(&mut waiting, &mut requests);
                if install {
                    let res = match start_unit().await {
                        Ok(()) => wait_unit().await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = res {
                        warn!("auto-update to {} failed: {e:#}", u.latest);
                        let f = Failed {
                            target: latest.commit.clone(),
                            at: SystemTime::now(),
                        };
                        save_failed(&f);
                        failed = Some(f);
                        u.state = UpdateState::Failed;
                        on_failed();
                        report(Some(u));
                    }
                }
                EVERY
            }
            Err(e) => {
                fails += 1;
                let wait = retry_after(fails, ever_ok);
                warn!(
                    fails,
                    "update check: {e:#}; retrying in {} s",
                    wait.as_secs()
                );
                answer(&mut waiting, &mut requests);
                wait
            }
        };
        trace!(wait_secs = wait.as_secs(), "next update check");
        let wake = wait_next(wait, reconnected, pushed, &mut requests, &mut waiting).await;
        match wake {
            Wake::Timer => trace!("update check: interval"),
            Wake::Reconnected => debug!("network (re)connected: checking for updates"),
            Wake::Requested => debug!("update check requested"),
            Wake::Pushed => debug!("push notice: checking for updates"),
        }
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
    match release::build_commit(&bin) {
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
    fn retry_fast_until_first_success() {
        let secs = |n, ok| retry_after(n, ok).as_secs();
        assert_eq!([1, 2, 3, 4].map(|n| secs(n, false)), [5, 10, 20, 40]);
        assert_eq!(secs(7, false), 300);
        assert_eq!(secs(100, false), 300);
        assert_eq!(secs(1, true), 300);
    }

    #[test]
    fn failed_commit_waits_backoff() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let f = Failed {
            target: "aaa".into(),
            at: now - Duration::from_secs(10 * 60),
        };
        assert!(!may_install("aaa", Some(&f), now));
        assert!(
            may_install("bbb", Some(&f), now),
            "newer commit: try at once"
        );
        assert!(may_install("aaa", Some(&f), now + FAILED_BACKOFF));
        assert!(may_install("aaa", None, now));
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

    #[tokio::test]
    async fn request_wakes_and_gets_answered() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let notify = Notify::new();
        let mut waiting = Vec::new();
        let (a, a_rx) = tokio::sync::oneshot::channel();
        tx.send(a).await.unwrap();
        let wake = wait_next(
            Duration::from_secs(3600),
            &notify,
            &notify,
            &mut rx,
            &mut waiting,
        )
        .await;
        assert_eq!(wake, Wake::Requested);
        // One more arrives during the check: answered too.
        let (b, b_rx) = tokio::sync::oneshot::channel();
        tx.send(b).await.unwrap();
        answer(&mut waiting, &mut rx);
        assert!(waiting.is_empty());
        a_rx.await.unwrap();
        b_rx.await.unwrap();
        // Closed channel: no busy loop, the timer still ends the wait.
        drop(tx);
        let wake = wait_next(
            Duration::from_millis(20),
            &notify,
            &notify,
            &mut rx,
            &mut waiting,
        )
        .await;
        assert_eq!(wake, Wake::Timer);
    }

    #[test]
    fn version_has_commit() {
        assert!(VERSION == "unknown" || VERSION.starts_with('v'));
        let short = COMMIT.get(..7).unwrap_or(COMMIT);
        assert_eq!(VERSION_LONG, format!("{VERSION} ({short})"));
        assert!(COMMIT == "unknown" || COMMIT.len() == 40);
    }
}
