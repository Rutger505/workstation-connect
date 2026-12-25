//! `workstation-connect update-listen`: update checker with its own systemd user unit [`UNIT`]
//! (`unit.rs` installs it), same setup as fastui's. The daemon only shows what this reports over its
//! socket (`update_report`) and asks for a check with SIGUSR1 ([`poke`]).
//! Wakes: start, ntfy push/(re)connect (`push.rs`), SIGUSR1, every POLL. Failed checks before the
//! first success (boot without DNS): STARTUP_RETRY doubling to RETRY; later ones: RETRY.
//! Outdated: `workstation-connect update` as transient unit [`RUN_UNIT`] when running under systemd,
//! else as a child. Success: re-execs the installed binary (same pid).

use super::{
    COMMIT, Check, FAILED_BACKOFF, Failed, Update, UpdateState, VERSION, VERSION_LONG, installed_bin,
    push, release,
};
use anyhow::{Context, Result, bail};
use release::Release;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

pub const UNIT: &str = "workstation-connect-update";
/// Transient unit of an update started by the listener.
pub const RUN_UNIT: &str = "workstation-connect-update-run";
const POLL: Duration = Duration::from_secs(30 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);
const STARTUP_RETRY: Duration = Duration::from_secs(5);
const MAX_UPDATE: Duration = Duration::from_secs(15 * 60);
/// Waits are checked against the wall clock this often: tokio's timer stops during suspend.
const TICK: Duration = Duration::from_secs(60);
/// Passed on to the transient unit: the user manager's environment may lack these.
const PASS_ENV: [&str; 3] = ["PATH", "RUST_LOG", release::URL_ENV];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    UpToDate,
    /// The installed binary is another build than this process: re-exec.
    Updated,
    UpdateFailed,
    /// Outdated, but this commit failed less than FAILED_BACKOFF ago.
    Held,
    /// Outdated, `auto_update = false`.
    Available,
    CheckFailed,
}

/// When to check next.
#[derive(Debug, Default)]
struct Schedule {
    /// Failed checks in a row.
    fails: u32,
    ever_ok: bool,
}

impl Schedule {
    /// Wait after a check with `outcome`; `held` = time left before a failed commit may be retried.
    fn next(&mut self, outcome: Outcome, held: Option<Duration>) -> Duration {
        if outcome == Outcome::CheckFailed {
            self.fails += 1;
            if self.ever_ok {
                return RETRY;
            }
            return STARTUP_RETRY
                .saturating_mul(1 << (self.fails - 1).min(16))
                .min(RETRY);
        }
        self.fails = 0;
        self.ever_ok = true;
        held.map_or(POLL, |h| h.min(POLL))
    }
}

/// Sleeps `wait` (wall clock), cut short by a wake; true when woken.
async fn wait_next(wait: Duration, wake: &Notify) -> bool {
    let deadline = SystemTime::now() + wait;
    loop {
        let left = deadline
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        if left.is_zero() {
            return false;
        }
        tokio::select! {
            _ = tokio::time::sleep(left.min(TICK)) => {}
            _ = wake.notified() => return true,
        }
    }
}

/// Asks the listener to check now; it reports to the daemon when done.
pub async fn poke() -> Result<()> {
    let unit = format!("{UNIT}.service");
    let active = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", &unit])
        .status()
        .await
        .context("start systemctl")?;
    if !active.success() {
        bail!("{unit} isn't running");
    }
    let out = Command::new("systemctl")
        .args(["--user", "kill", "--kill-whom=main", "--signal=SIGUSR1"])
        .arg(&unit)
        .output()
        .await
        .context("start systemctl")?;
    if !out.status.success() {
        bail!(
            "systemctl --user kill {unit}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Runs until another build is installed, then becomes that one. Returns only for builds without a
/// known commit, or on an error.
pub async fn run(auto: bool) -> Result<()> {
    // First: SIGUSR1 kills a process without a handler.
    let mut pokes = signal(SignalKind::user_defined1()).context("SIGUSR1 handler")?;
    if COMMIT == "unknown" {
        info!("update check off: build commit unknown");
        return Ok(());
    }
    let bin = installed_bin()?;
    info!(running = VERSION_LONG, installed = %bin.display(), auto, "update listener started");
    let wake = Arc::new(Notify::new());
    push::spawn(wake.clone());
    let w = wake.clone();
    tokio::spawn(async move {
        while pokes.recv().await.is_some() {
            debug!("check requested by the daemon");
            w.notify_one();
        }
    });
    let mut listener = Listener {
        from_bin: super::current_exe() == bin,
        bin,
        auto,
        update: None,
    };
    let mut schedule = Schedule::default();
    let mut last: Option<Outcome> = None;
    loop {
        let (outcome, held, detail) = listener.check().await;
        if outcome == Outcome::Updated {
            info!("{detail}; re-executing {}", listener.bin.display());
            return Err(reexec(&listener.bin));
        }
        // Repeats at debug: the journal shows changes, not every poll.
        match (outcome, last == Some(outcome)) {
            (_, true) => debug!("{detail}"),
            (Outcome::CheckFailed, false) => warn!("{detail}"),
            (Outcome::UpdateFailed, false) => error!("{detail}"),
            (_, false) => info!("{detail}"),
        }
        last = Some(outcome);
        let wait = schedule.next(outcome, held);
        debug!(wait_secs = wait.as_secs(), "next update check");
        let woken = wait_next(wait, &wake).await;
        debug!(woken, "checking for updates");
    }
}

struct Listener {
    bin: PathBuf,
    /// This process runs from `bin`.
    from_bin: bool,
    auto: bool,
    /// Last known outdated state: a failed check keeps it.
    update: Option<Update>,
}

impl Listener {
    /// One check (+ update when outdated), reported to the daemon: outcome, time before a failed
    /// commit may be retried, log line.
    async fn check(&mut self) -> (Outcome, Option<Duration>, String) {
        let res = check_once(&self.bin).await;
        let check = Check::new(
            &res.as_ref()
                .map(|(r, _, outdated)| (r.clone(), *outdated))
                .map_err(|e| anyhow::anyhow!("{e:#}")),
            SystemTime::now(),
        );
        let (latest, installed, outdated) = match res {
            Ok(r) => r,
            Err(e) => {
                report(&check, self.update.as_ref()).await;
                return (
                    Outcome::CheckFailed,
                    None,
                    format!("update check failed: {e:#}"),
                );
            }
        };
        if !outdated {
            self.update = None;
            report(&check, None).await;
            if self.from_bin && installed.commit != COMMIT {
                let detail = format!("{} was installed by hand", installed.version);
                return (Outcome::Updated, None, detail);
            }
            let detail = format!("workstation-connect up to date ({})", installed.version);
            return (Outcome::UpToDate, None, detail);
        }
        let what = format!("{} → {}", installed.version, latest.version);
        let mut update = Update {
            installed: installed.version,
            latest: latest.version.clone(),
            state: UpdateState::Available,
        };
        let held = super::load_failed().and_then(|f| f.wait_for(&latest.commit, SystemTime::now()));
        if !self.auto {
            self.update = Some(update);
            report(&check, self.update.as_ref()).await;
            return (Outcome::Available, None, format!("update available: {what}"));
        }
        if let Some(wait) = held {
            update.state = UpdateState::Failed;
            self.update = Some(update);
            report(&check, self.update.as_ref()).await;
            let detail = format!(
                "update {what} failed recently: retry in {} min",
                wait.as_secs().div_ceil(60)
            );
            return (Outcome::Held, Some(wait), detail);
        }
        info!("update {what}: installing");
        update.state = UpdateState::Updating;
        report(&check, Some(&update)).await;
        let t = Instant::now();
        let res = self.update_to(&latest).await;
        let secs = t.elapsed().as_secs();
        match res {
            Ok(()) => {
                super::clear_failed();
                self.update = None;
                (Outcome::Updated, None, format!("updated {what} in {secs} s"))
            }
            Err(e) => {
                super::save_failed(&Failed {
                    target: latest.commit,
                    at: SystemTime::now(),
                });
                update.state = UpdateState::Failed;
                self.update = Some(update);
                report(&check, self.update.as_ref()).await;
                let detail = format!(
                    "update {what} failed after {secs} s: {e:#}; retry in {} min (a newer commit at once)",
                    FAILED_BACKOFF.as_secs() / 60
                );
                (Outcome::UpdateFailed, Some(FAILED_BACKOFF), detail)
            }
        }
    }

    async fn update_to(&self, latest: &Release) -> Result<()> {
        run_update(&self.bin).await?;
        // The update may have been a no-op or a newer one: verify what's installed.
        let (_, installed, outdated) = check_once(&self.bin).await?;
        if outdated {
            bail!(
                "installed build is {} after the update, expected {}",
                installed.version,
                latest.version
            );
        }
        Ok(())
    }
}

/// The latest release, the installed build and whether the release is newer.
async fn check_once(bin: &Path) -> Result<(Release, release::Build, bool)> {
    let bin = bin.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let latest = release::latest_blocking()?;
        let installed = release::build(&bin).unwrap_or_else(|e| {
            warn!("installed build unknown, counts as outdated: {e:#}");
            release::Build {
                version: "unknown".into(),
                commit: "unknown".into(),
            }
        });
        let outdated = latest.commit != installed.commit && latest.newer_than(&installed.version);
        Ok((latest, installed, outdated))
    })
    .await
    .context("release check task")?
}

/// Best effort: a daemon that isn't up asks for a check when it starts.
async fn report(check: &Check, update: Option<&Update>) {
    let req = serde_json::json!({"cmd": "update_report", "check": check, "update": update});
    match crate::ctl::request(&req.to_string()).await {
        Ok(_) => debug!(outcome = ?check.outcome, "reported to the daemon"),
        Err(e) => debug!("report to the daemon: {e:#}"),
    }
}

/// Runs `<bin> update` and waits for it. Under systemd (INVOCATION_ID set): transient unit, so it
/// has its own journal + cgroup; otherwise a child process.
async fn run_update(bin: &Path) -> Result<()> {
    let via_unit = std::env::var_os("INVOCATION_ID").is_some();
    let mut cmd = if via_unit {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--unit", RUN_UNIT])
            .args(["--collect", "--wait", "--quiet"])
            .arg("--description=workstation-connect auto-update");
        for var in PASS_ENV.iter().filter(|v| std::env::var_os(v).is_some()) {
            c.arg(format!("--setenv={var}"));
        }
        c.arg("--").arg(bin);
        c
    } else {
        Command::new(bin)
    };
    cmd.arg("update").stdin(Stdio::null()).kill_on_drop(true);
    debug!(via_unit, bin = %bin.display(), "starting the update");
    let Ok(status) = tokio::time::timeout(MAX_UPDATE, cmd.status()).await else {
        if via_unit {
            stop_run_unit().await;
        }
        bail!("still running after {} min: stopped", MAX_UPDATE.as_secs() / 60);
    };
    let status = status.context("start the update")?;
    if !status.success() {
        bail!("`workstation-connect update` {status} (journalctl --user -u {RUN_UNIT})");
    }
    Ok(())
}

async fn stop_run_unit() {
    match Command::new("systemctl")
        .args(["--user", "stop", RUN_UNIT])
        .status()
        .await
    {
        Ok(s) if s.success() => debug!("{RUN_UNIT} stopped"),
        Ok(s) => warn!("systemctl --user stop {RUN_UNIT}: {s}"),
        Err(e) => warn!("systemctl --user stop {RUN_UNIT}: {e}"),
    }
}

/// Replaces this process with the installed binary (same pid, so systemd keeps tracking it).
fn reexec(bin: &Path) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    // Ignored survives exec, a handler doesn't: a poke in between must not kill the new process.
    // SAFETY: plain signal disposition change.
    unsafe { libc::signal(libc::SIGUSR1, libc::SIG_IGN) };
    let err = std::process::Command::new(bin)
        .args(std::env::args_os().skip(1))
        .exec();
    anyhow::Error::new(err).context(format!("re-exec {} ({VERSION})", bin.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_failures_back_off_until_first_success() {
        let mut s = Schedule::default();
        let waits: Vec<u64> = (0..8)
            .map(|_| s.next(Outcome::CheckFailed, None).as_secs())
            .collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(s.next(Outcome::UpToDate, None), POLL);
        assert_eq!(s.next(Outcome::CheckFailed, None), RETRY);
    }

    #[test]
    fn held_commit_waits_its_backoff() {
        let mut s = Schedule::default();
        let left = Duration::from_secs(90);
        assert_eq!(s.next(Outcome::Held, Some(left)), left);
        assert_eq!(s.next(Outcome::Held, Some(POLL * 6)), POLL);
    }

    #[tokio::test]
    async fn wake_cuts_the_wait_short() {
        let n = Notify::new();
        n.notify_one();
        assert!(wait_next(Duration::from_secs(3600), &n).await);
        assert!(!wait_next(Duration::from_millis(5), &n).await);
    }
}
