//! Outdated-install check + auto-update (daemon) and `workstation-connect update` (CLI).
//! Installed = commit embedded by build.rs; latest = GitHub main. Only laptop/ changes count.
//! Check: `git ls-remote` for main's sha (no API quota), GitHub compare API only for a sha not
//! seen before (60 requests/h unauthenticated, shared per IP).
//! Trigger: push notices via ntfy (`push.rs`), network reconnects, requests; slow poll as fallback.
//! Auto-update: `workstation-connect update` in its own transient unit (`systemd-run --user`), outside the
//! daemon's cgroup: the update restarts the daemon unit, which would kill a child of it.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::Notify;
use tracing::{debug, error, info, trace, warn};

pub mod push;

pub const COMMIT: &str = env!("WSCONNECT_COMMIT");
/// User-facing version "v<n>" (see build.rs), "unknown" without git history.
pub const VERSION: &str = env!("WSCONNECT_VERSION");
/// For diagnostics (selftest, log uploads): "v<n> (<short commit>)".
pub const VERSION_LONG: &str = concat!(
    env!("WSCONNECT_VERSION"),
    " (",
    env!("WSCONNECT_COMMIT_SHORT"),
    ")"
);
pub const USER_AGENT: &str = concat!("workstation-connect/", env!("WSCONNECT_VERSION"));

/// TRANSITIONAL (Nov 2026, versioning): updaters before v1 run this binary's `--version` right
/// after installing it and require "(<short commit>)" in it, else the update fails and the daemon
/// isn't restarted. So `--version` keeps the commit when the parent is `workstation-connect update`
/// (or the pre-rename `wsconnect update`). Remove once every laptop runs >= v1.
pub fn called_by_updater() -> bool {
    let ppid = std::os::unix::process::parent_id();
    let Ok(cmdline) = std::fs::read(format!("/proc/{ppid}/cmdline")) else {
        return false;
    };
    let mut args = cmdline.split(|&b| b == 0);
    let exe = args.next().unwrap_or_default();
    let name = exe.rsplit(|&b| b == b'/').next().unwrap_or_default();
    matches!(name, b"workstation-connect" | b"wsconnect") && args.next() == Some(b"update")
}

const REPO: &str = "Rutger505/workstation-connect";
const GIT_URL: &str = "https://github.com/Rutger505/workstation-connect";
/// Fallback poll: pushes arrive via ntfy (`push.rs`).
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
const MAX_UPDATE: Duration = Duration::from_secs(60 * 60);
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
    /// GitHub main's short commit; None when the check failed.
    pub latest: Option<String>,
    /// Why the check failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    UpToDate,
    /// GitHub main has `laptop/` changes the install lacks (details in `update`).
    Outdated,
    /// Network, rate limit, …: `update` keeps the previous result.
    Failed,
}

impl Check {
    fn new(res: &Result<(String, bool)>, at: SystemTime) -> Self {
        let at = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        match res {
            Ok((latest, outdated)) => Self {
                at,
                outcome: if *outdated {
                    CheckOutcome::Outdated
                } else {
                    CheckOutcome::UpToDate
                },
                latest: Some(short(latest)),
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

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Decides from a GitHub compare `{installed}...{latest}` response. `ahead` = main has commits
/// the install lacks; `diverged` = also local-only commits (dev build). README-only: not outdated.
pub fn outdated(compare: &Value) -> bool {
    let newer = matches!(compare["status"].as_str(), Some("ahead" | "diverged"));
    let laptop = compare["files"].as_array().is_some_and(|f| {
        f.iter()
            .filter_map(|f| f["filename"].as_str())
            .any(|n| n.starts_with("laptop/"))
    });
    newer && laptop
}

fn get(agent: &ureq::Agent, url: &str, accept: &str) -> Result<String> {
    agent
        .get(url)
        .header("Accept", accept)
        .header("X-GitHub-Api-Version", "2022-11-28")
        .call()
        .with_context(|| format!("GET {url}"))?
        .body_mut()
        .read_to_string()
        .with_context(|| format!("read {url}"))
}

/// main's sha from `git ls-remote <url> refs/heads/main` output.
pub fn parse_ls_remote(out: &str) -> Option<String> {
    out.lines().find_map(|l| {
        let (sha, name) = l.split_once('\t')?;
        (name.trim() == "refs/heads/main"
            && sha.len() == 40
            && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
    })
}

/// main's sha via the git protocol: no GitHub API quota.
async fn latest_main() -> Result<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new("git")
            .args(["ls-remote", GIT_URL, "refs/heads/main"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("git ls-remote: no answer in 30 s")?
    .context("run git")?;
    if !out.status.success() {
        bail!(
            "git ls-remote: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_ls_remote(&String::from_utf8_lossy(&out.stdout)).context("git ls-remote: no main")
}

/// GitHub compare API: does `latest` have laptop/ changes the install lacks? Err: unknown
/// (network, rate limit, commit not on GitHub).
fn compare_blocking(installed: &str, latest: &str) -> Result<bool> {
    debug!(installed, latest, "GitHub compare API");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .user_agent(USER_AGENT)
        .build()
        .into();
    let compare: Value = serde_json::from_str(&get(
        &agent,
        &format!("https://api.github.com/repos/{REPO}/compare/{installed}...{latest}"),
        "application/vnd.github+json",
    )?)?;
    debug!(
        status = compare["status"].as_str().unwrap_or("?"),
        files = compare["files"].as_array().map_or(0, Vec::len),
        "GitHub compare answer"
    );
    Ok(outdated(&compare))
}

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

/// Path of the new binary when `cargo install` replaced the running one (/proc reports
/// "<path> (deleted)"), else None.
pub fn replaced_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.to_str()?.strip_suffix(" (deleted)").map(PathBuf::from)
}

/// The running binary; after `cargo install` replaced it, /proc reports "<path> (deleted)".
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
    // The user manager's environment may lack the toolchain the daemon was started with.
    for var in ["PATH", "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"] {
        if std::env::var_os(var).is_some() {
            cmd.arg(format!("--setenv={var}"));
        }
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
    /// Push to main or (re)connect of the ntfy stream.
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

/// main's sha and whether it's outdated. `checked` caches the last compare API answer.
async fn check_once(checked: &mut Option<(String, bool)>) -> Result<(String, bool)> {
    let latest = latest_main().await?;
    if latest == COMMIT {
        return Ok((latest, false));
    }
    if let Some((sha, out)) = checked.as_ref()
        && *sha == latest
    {
        debug!(latest = %short(&latest), outdated = *out, "main unchanged since the last compare");
        return Ok((latest, *out));
    }
    let l = latest.clone();
    let out = tokio::task::spawn_blocking(move || compare_blocking(COMMIT, &l))
        .await
        .context("compare task")??;
    *checked = Some((latest.clone(), out));
    Ok((latest, out))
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
    // Last sha the compare API was asked about, and its answer.
    let mut checked: Option<(String, bool)> = None;
    let mut failed = load_failed();
    // Failed checks in a row, and whether any check succeeded since start.
    let mut fails: u32 = 0;
    let mut ever_ok = false;
    loop {
        debug!(requests = waiting.len(), "checking for updates");
        let t = std::time::Instant::now();
        let res = check_once(&mut checked).await;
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
                    latest: short(&latest),
                    state: UpdateState::Available,
                };
                let install = if !auto {
                    info!("update available: {} → {}", u.installed, u.latest);
                    false
                } else if !may_install(&latest, failed.as_ref(), SystemTime::now()) {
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
                // Before installing: the install can take minutes, the asker wants the state.
                answer(&mut waiting, &mut requests);
                if install {
                    let res = match start_unit().await {
                        Ok(()) => wait_unit().await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = res {
                        warn!("auto-update to {} failed: {e:#}", u.latest);
                        let f = Failed {
                            target: latest.clone(),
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

/// `workstation-connect update`: reinstall from main, restart the daemon if it runs.
pub async fn run(pause: bool) -> Result<()> {
    info!(installed = VERSION, "update: installing GitHub main");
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

/// Persistent clone + build dir under ~/.cache/workstation-connect. `cargo install --git` with a kept
/// target dir reused the old workstation-connect build after a new commit (git sources aren't fingerprinted
/// by content), so update builds a local clone with `--path`: mtime fingerprints catch every change.
/// Safe to delete (next update is a full build again).
pub(crate) fn cache_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        })
        .join("workstation-connect")
}

async fn run_ok(cmd: &mut Command, what: &str) -> Result<()> {
    let t = std::time::Instant::now();
    info!("update: {what}");
    let status = cmd
        .status()
        .await
        .with_context(|| format!("start {what}"))?;
    if !status.success() {
        bail!("{what}: {status}");
    }
    debug!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "update: {what} done"
    );
    Ok(())
}

async fn git_out(src: &std::path::Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(src)
        .args(args)
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Held for the whole install: an auto-update and one from the menu must not build at once.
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

async fn install() -> Result<()> {
    let cache = cache_dir();
    let _lock = lock(&cache)?;
    let src = cache.join("src");
    if !src.join(".git").exists() {
        if src.exists() {
            std::fs::remove_dir_all(&src).with_context(|| format!("remove {}", src.display()))?;
        }
        std::fs::create_dir_all(&cache)?;
        run_ok(
            Command::new("git")
                .args(["clone", "--quiet", GIT_URL])
                .arg(&src),
            "git clone",
        )
        .await?;
    } else {
        run_ok(
            Command::new("git")
                .arg("-C")
                .arg(&src)
                .args(["fetch", "--quiet", "origin", "main"]),
            "git fetch",
        )
        .await?;
        run_ok(
            Command::new("git").arg("-C").arg(&src).args([
                "checkout",
                "--quiet",
                "--force",
                "-B",
                "main",
                "FETCH_HEAD",
            ]),
            "git checkout",
        )
        .await?;
    }
    let head = git_out(&src, &["rev-parse", "HEAD"]).await?;
    run_ok(
        Command::new("cargo")
            .args(["install", "--force", "--locked", "--path"])
            .arg(src.join("laptop"))
            .arg("--target-dir")
            .arg(cache.join("target")),
        "cargo install",
    )
    .await?;
    // Guard against a stale build ever again: the installed binary must report the fetched commit.
    // Runs the binary just installed (always has --build-commit), never the one running this.
    let commit = Command::new("workstation-connect")
        .arg("--build-commit")
        .output()
        .await
        .context("run workstation-connect")?;
    let commit = String::from_utf8_lossy(&commit.stdout).trim().to_string();
    if commit != head {
        bail!(
            "installed build `{commit}`, expected commit {head} (PATH has another workstation-connect, or stale build: delete {})",
            cache.display()
        );
    }
    // Prints "… v<n> (<short>)": we're the parent (see called_by_updater).
    let version = Command::new("workstation-connect")
        .arg("--version")
        .output()
        .await
        .context("run workstation-connect")?;
    let version = String::from_utf8_lossy(&version.stdout).trim().to_string();
    println!("installed {version}");
    // TRANSITIONAL: "wsconnect" = pre-rename unit, in case its migration hasn't happened
    // (remove with src/bin/wsconnect.rs).
    for unit in ["workstation-connect", "wsconnect"] {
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
            break;
        }
    }
    println!("workstation-connect updated");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_fast_until_first_success() {
        let secs = |n, ok| retry_after(n, ok).as_secs();
        assert_eq!([1, 2, 3, 4].map(|n| secs(n, false)), [5, 10, 20, 40]);
        assert_eq!(secs(7, false), 300);
        assert_eq!(secs(100, false), 300);
        assert_eq!(secs(1, true), 300);
    }

    fn cmp(status: &str, files: &[&str]) -> Value {
        let files: Vec<_> = files.iter().map(|f| json!({"filename": f})).collect();
        json!({"status": status, "files": files})
    }

    #[test]
    fn outdated_only_for_newer_laptop_changes() {
        assert!(outdated(&cmp("ahead", &["README.md", "laptop/src/ctl.rs"])));
        assert!(outdated(&cmp("diverged", &["laptop/Cargo.lock"])));
        assert!(!outdated(&cmp("ahead", &["README.md", "android/x.kt"])));
        assert!(!outdated(&cmp("behind", &["laptop/src/ctl.rs"])));
        assert!(!outdated(&cmp("identical", &[])));
        assert!(!outdated(&json!({"message": "Not Found"})));
    }

    #[test]
    fn parses_ls_remote() {
        let sha = "0123456789abcdef0123456789ABCDEF01234567";
        assert_eq!(
            parse_ls_remote(&format!("{sha}\trefs/heads/main\n")),
            Some(sha.to_ascii_lowercase())
        );
        assert_eq!(parse_ls_remote(&format!("{sha}\trefs/heads/mainx\n")), None);
        assert_eq!(parse_ls_remote("abc\trefs/heads/main"), None);
        assert_eq!(parse_ls_remote(""), None);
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
        let sha = "0123456789abcdef0123456789abcdef01234567".to_string();
        let c = Check::new(&Ok((sha.clone(), false)), at);
        assert_eq!((c.at, c.outcome), (42, CheckOutcome::UpToDate));
        assert_eq!(c.latest.as_deref(), Some("0123456"));
        assert_eq!(
            Check::new(&Ok((sha, true)), at).outcome,
            CheckOutcome::Outdated
        );
        let c = Check::new(&Err(anyhow::anyhow!("no network")), at);
        assert_eq!(c.outcome, CheckOutcome::Failed);
        assert_eq!((c.latest, c.error.as_deref()), (None, Some("no network")));
        let v = serde_json::to_value(Check::new(&Ok(("a".into(), false)), at)).unwrap();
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
