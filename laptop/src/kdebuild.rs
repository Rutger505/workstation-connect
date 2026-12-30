//! Our own kdeconnect build (`laptop/kdeconnect`, issue #3). The recipe (pin, patches, deps, build
//! script, unit template) is embedded in the binary, so a pin/patch change reaches the laptop with
//! the auto-update. It is written to ~/.cache/workstation-connect/kdeconnect/recipe and run from
//! there: the script's recipe hash covers the files in its own dir (not the unit template: a unit change
//! only makes `--check` report the files outdated, the no-op build rewrites them).
//! `build --check` = status. The daemon rebuilds automatically in a transient user unit
//! ([`BUILD_UNIT`], outside its cgroup: an auto-update restarts the daemon mid-build), at most once
//! per check reason per [`RETRY_AFTER`] when it fails.

use anyhow::{Context, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tracing::{debug, info, warn};

/// Transient user unit of the daemon's automatic rebuild.
pub const BUILD_UNIT: &str = "workstation-connect-kdeconnect-build";

/// (file name, content, mode). The build script hashes exactly these bytes.
const FILES: [(&str, &str, u32); 9] = [
    ("pin", include_str!("../kdeconnect/pin"), 0o644),
    (
        "bluetooth-no-discovery-while-linked.patch",
        include_str!("../kdeconnect/bluetooth-no-discovery-while-linked.patch"),
        0o644,
    ),
    (
        "mousepad-eis-modifiers.patch",
        include_str!("../kdeconnect/mousepad-eis-modifiers.patch"),
        0o644,
    ),
    (
        "clipboard-image-data.patch",
        include_str!("../kdeconnect/clipboard-image-data.patch"),
        0o644,
    ),
    (
        "device-link-teardown.patch",
        include_str!("../kdeconnect/device-link-teardown.patch"),
        0o644,
    ),
    (
        "payload-connection-failed.patch",
        include_str!("../kdeconnect/payload-connection-failed.patch"),
        0o644,
    ),
    ("deps", include_str!("../kdeconnect/deps"), 0o644),
    ("build", include_str!("../kdeconnect/build"), 0o755),
    (
        "kdeconnectd.service",
        include_str!("../kdeconnect/kdeconnectd.service"),
        0o644,
    ),
];
/// `build --check` (ldd over every ELF of the install).
const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(30);
/// Daemon: status check interval (wall clock, see TICK).
const EVERY: Duration = Duration::from_secs(60 * 60);
/// Wall-clock granularity: tokio timers stand still during suspend.
const TICK: Duration = Duration::from_secs(60);
/// A failed auto-rebuild is retried after this, or sooner when the check reason changes.
pub const RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
const BUILD_POLL: Duration = Duration::from_secs(10);
/// Nice 15 + idle IO on a laptop: slow. Stopped after this.
const MAX_BUILD: Duration = Duration::from_secs(3 * 60 * 60);
/// The script logs every line with this prefix (stderr).
const LOG_PREFIX: &str = "kdeconnect-build: ";
/// Runs the build ($3…) in the unit, output to the journal and `$1.log`; writes "<exit>\n<reason>"
/// to `$1` at the end (a daemon restarted mid-build still gets the outcome). Pipeline, not a
/// process substitution: bash waits for tee, so the log is complete before the unit ends. A file,
/// not `bash -c`: systemd expands `${…}` in ExecStart arguments.
const WRAPPER: (&str, &str) = (
    "run-logged",
    r#"#!/usr/bin/env bash
# Written by workstation-connect (kdebuild.rs); edits are overwritten.
set -o pipefail
r=$1 reason=$2
shift 2
"$@" 2>&1 | tee "$r.log"
rc=$?
printf '%s\n%s\n' "$rc" "$reason" >"$r.tmp" && mv "$r.tmp" "$r"
exit "$rc"
"#,
);

pub fn recipe_dir() -> PathBuf {
    crate::update::cache_dir().join("kdeconnect/recipe")
}

/// Install prefix of the build (same rule as the script).
pub fn prefix() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
        })
        .join("workstation-connect/kdeconnect")
}

/// Writes the embedded recipe + [`WRAPPER`] to [`recipe_dir`] (only files whose content or mode
/// differs); returns the build script's path. Rename, never rewrite in place: a running build
/// (bash reads its script as it goes) keeps its old inode.
pub fn materialise() -> Result<PathBuf> {
    let dir = recipe_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    for (name, content, mode) in FILES.into_iter().chain([(WRAPPER.0, WRAPPER.1, 0o755)]) {
        write_file(&dir, name, content, mode)?;
    }
    Ok(dir.join("build"))
}

fn write_file(dir: &Path, name: &str, content: &str, mode: u32) -> Result<()> {
    let path = dir.join(name);
    if std::fs::read(&path).is_ok_and(|have| have == content.as_bytes()) {
        let have = std::fs::metadata(&path)
            .with_context(|| format!("stat {}", path.display()))?
            .permissions()
            .mode()
            & 0o777;
        if have != mode {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .with_context(|| format!("chmod {}", path.display()))?;
            info!(path = %path.display(), "kdeconnect recipe: mode fixed");
        }
        return Ok(());
    }
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, content).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("rename to {}", path.display()))?;
    info!(path = %path.display(), "kdeconnect recipe: written");
    Ok(())
}

/// Our kdeconnect build vs. the embedded recipe (`build --check`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildStatus {
    /// Built from this recipe, libraries resolve. Text: the script's message (with version).
    Current(String),
    NeedsRebuild(String),
    NotBuilt(String),
    /// The check itself failed.
    Unknown(String),
}

impl BuildStatus {
    /// Why a (re)build is due; None when current or unknown.
    pub fn rebuild_reason(&self) -> Option<&str> {
        match self {
            Self::NeedsRebuild(r) | Self::NotBuilt(r) => Some(r),
            Self::Current(_) | Self::Unknown(_) => None,
        }
    }
}

/// Last line the script logged (prefix stripped).
fn last_log_line(text: &str) -> Option<&str> {
    text.lines()
        .rev()
        .find_map(|l| l.trim_end().strip_prefix(LOG_PREFIX))
}

/// `build --check` exit code (None: killed by a signal) + stderr → status.
pub fn parse_check(code: Option<i32>, stderr: &str) -> BuildStatus {
    let line = last_log_line(stderr).unwrap_or("no message").to_string();
    match code {
        Some(0) => BuildStatus::Current(line),
        Some(1) => BuildStatus::NeedsRebuild(line),
        Some(2) => BuildStatus::NotBuilt(line),
        Some(c) => BuildStatus::Unknown(format!("build --check exit {c}: {line}")),
        None => BuildStatus::Unknown(format!("build --check killed by a signal: {line}")),
    }
}

/// Runs the embedded `build --check` (never prompts).
pub async fn check() -> BuildStatus {
    let build = match materialise() {
        Ok(b) => b,
        Err(e) => return BuildStatus::Unknown(format!("kdeconnect recipe: {e:#}")),
    };
    let t = Instant::now();
    let out = tokio::time::timeout(
        CHECK_TIMEOUT,
        Command::new(&build)
            .arg("--check")
            .env("NONINTERACTIVE", "1")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let status = match out {
        Ok(Ok(o)) => parse_check(o.status.code(), &String::from_utf8_lossy(&o.stderr)),
        Ok(Err(e)) => BuildStatus::Unknown(format!("{}: {e}", build.display())),
        Err(_) => BuildStatus::Unknown(format!(
            "build --check: no result in {} s",
            CHECK_TIMEOUT.as_secs()
        )),
    };
    debug!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        ?status,
        "kdeconnect build check"
    );
    status
}

/// Version of Arch's `kdeconnect` package if still installed (our build replaces it).
pub async fn arch_package() -> Result<Option<String>> {
    let out = tokio::time::timeout(
        SUBPROCESS_TIMEOUT,
        Command::new("pacman")
            .args(["-Q", "kdeconnect"])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("pacman -Q kdeconnect: timed out")?
    .context("pacman -Q kdeconnect")?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .nth(1)
            .map_or_else(|| "?".to_string(), str::to_string)
            .into()),
        // pacman -Q: 1 = no such package.
        Some(1) => Ok(None),
        _ => bail!(
            "pacman -Q kdeconnect: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Is the automatic rebuild running? Errors count as no (warned).
async fn build_running() -> bool {
    match crate::kde::systemctl(&["is-active", "--quiet", BUILD_UNIT]).await {
        Ok((active, _)) => active,
        Err(e) => {
            warn!("kdeconnect: {e:#}");
            false
        }
    }
}

// ---- CLI ----

/// `workstation-connect kdeconnect build`: the script in the foreground (tty, prompts; FORCE etc.
/// from the environment as is).
pub async fn cli_build() -> Result<()> {
    if build_running().await {
        bail!(
            "an automatic rebuild is running: journalctl --user -fu {BUILD_UNIT} \
             (or systemctl --user stop {BUILD_UNIT} first)"
        );
    }
    let build = materialise()?;
    info!(script = %build.display(), "kdeconnect build: running");
    let status = Command::new(&build)
        .status()
        .await
        .with_context(|| format!("run {}", build.display()))?;
    if !status.success() {
        bail!("{} failed: {status}", build.display());
    }
    info!("kdeconnect build: done");
    Ok(())
}

/// `workstation-connect kdeconnect check`: prints the status; exit 0 current, 1 needs rebuild,
/// 2 not built (like `build --check`).
pub async fn cli_check() -> Result<()> {
    let status = check().await;
    let running = build_running().await;
    let code = match &status {
        BuildStatus::Current(m) => {
            println!("current: {m}");
            0
        }
        BuildStatus::NeedsRebuild(r) => {
            println!("needs rebuild: {r}");
            1
        }
        BuildStatus::NotBuilt(r) => {
            println!("not built: {r}");
            2
        }
        BuildStatus::Unknown(e) => bail!("kdeconnect build status unknown: {e}"),
    };
    if running {
        println!("automatic rebuild running: journalctl --user -fu {BUILD_UNIT}");
    } else if code != 0 {
        println!("build: workstation-connect kdeconnect build");
    }
    match arch_package().await {
        Ok(Some(v)) => println!(
            "Arch kdeconnect {v} still installed: workstation-connect kdeconnect build removes it"
        ),
        Ok(None) => {}
        Err(e) => warn!("{e:#}"),
    }
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

// ---- daemon: automatic rebuild ----

/// A failed auto-rebuild, kept in ~/.local/state/workstation-connect/kdeconnect-build.failed
/// ("<unix secs>\n<check reason>\n<error>") so a daemon restart doesn't retry it.
#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
    pub at: SystemTime,
    /// Check reason that triggered the build.
    pub reason: String,
    pub error: String,
}

impl Failed {
    pub fn parse(text: &str) -> Option<Self> {
        let mut it = text.lines();
        let secs: u64 = it.next()?.trim().parse().ok()?;
        let reason = it.next()?.to_string();
        let error = it.next().unwrap_or_default().to_string();
        Some(Self {
            at: UNIX_EPOCH + Duration::from_secs(secs),
            reason,
            error,
        })
    }

    fn format(&self) -> String {
        let secs = self.at.duration_since(UNIX_EPOCH).unwrap_or_default();
        let line = |t: &str| t.replace('\n', " ");
        format!(
            "{}\n{}\n{}\n",
            secs.as_secs(),
            line(&self.reason),
            line(&self.error)
        )
    }
}

/// Auto-rebuild for `reason` now? Not when the last one failed for the same check reason less
/// than RETRY_AFTER ago.
pub fn may_retry(reason: &str, failed: Option<&Failed>, now: SystemTime) -> bool {
    !failed.is_some_and(|f| {
        f.reason == reason && now.duration_since(f.at).is_ok_and(|age| age < RETRY_AFTER)
    })
}

/// What to tell after a failed build with this exit code.
pub fn failure_hint(code: i32) -> String {
    match code {
        3 => "needs sudo: run `workstation-connect kdeconnect build` in a terminal".into(),
        _ => format!("journalctl --user -u {BUILD_UNIT}"),
    }
}

/// Outcome written by [`WRAPPER`]: "<exit>\n<reason>".
pub fn parse_result(text: &str) -> Option<(i32, String)> {
    let mut it = text.lines();
    let code = it.next()?.trim().parse().ok()?;
    Some((code, it.next().unwrap_or_default().to_string()))
}

fn failed_path() -> PathBuf {
    crate::config::state_dir().join("kdeconnect-build.failed")
}

fn result_path() -> PathBuf {
    crate::config::state_dir().join("kdeconnect-build.result")
}

fn log_path() -> PathBuf {
    crate::config::state_dir().join("kdeconnect-build.result.log")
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
        Some(f) => {
            debug!(reason = %f.reason, error = %f.error, "kdeconnect: last failed auto-rebuild loaded")
        }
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

fn remove(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => debug!(path = %path.display(), "removed"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("remove {}: {e}", path.display()),
    }
}

/// Starts the build script as transient user unit; returns once queued.
async fn start_build(reason: &str) -> Result<()> {
    let build = materialise()?;
    let wrapper = recipe_dir().join(WRAPPER.0);
    std::fs::create_dir_all(crate::config::state_dir()).context("create state dir")?;
    remove(&result_path());
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--unit", BUILD_UNIT, "--collect", "--quiet"])
        .args(["-p", "Nice=15", "-p", "IOSchedulingClass=idle"])
        .arg("--description=workstation-connect kdeconnect rebuild")
        .arg("--setenv=NONINTERACTIVE=1");
    // The script's paths must match the daemon's check; the user manager may lack these.
    for var in ["PATH", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME"] {
        if std::env::var_os(var).is_some() {
            cmd.arg(format!("--setenv={var}"));
        }
    }
    let out = tokio::time::timeout(
        SUBPROCESS_TIMEOUT,
        cmd.arg("--")
            .arg(&wrapper)
            .arg(result_path())
            .arg(reason)
            .arg(&build)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("systemd-run: timed out")?
    .context("start systemd-run")?;
    if !out.status.success() {
        bail!(
            "systemd-run: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    debug!("{BUILD_UNIT} started");
    Ok(())
}

/// Waits for the build unit to end; stops it after MAX_BUILD (returns false then).
async fn wait_build() -> bool {
    let start = Instant::now();
    while build_running().await {
        if start.elapsed() > MAX_BUILD {
            warn!(
                "kdeconnect: automatic rebuild still running after {} h: stopping {BUILD_UNIT}",
                MAX_BUILD.as_secs() / 3600
            );
            match crate::kde::systemctl(&["stop", BUILD_UNIT]).await {
                Ok((true, _)) => {}
                Ok((false, out)) => warn!("systemctl --user stop {BUILD_UNIT}: {out}"),
                Err(e) => warn!("kdeconnect: {e:#}"),
            }
            return false;
        }
        tokio::time::sleep(BUILD_POLL).await;
    }
    debug!(
        elapsed_s = start.elapsed().as_secs(),
        "kdeconnect: build unit ended"
    );
    true
}

/// Takes a finished build's outcome (exit code, check reason, last script line) and removes it.
fn take_result() -> Option<(i32, String, String)> {
    let path = result_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!("read {}: {e}", path.display());
            return None;
        }
    };
    remove(&path);
    let Some((code, reason)) = parse_result(&text) else {
        warn!("{}: unreadable, ignored", path.display());
        return None;
    };
    let line = match std::fs::read_to_string(log_path()) {
        Ok(log) => last_log_line(&log).unwrap_or("no message").to_string(),
        Err(e) => format!("{}: {e}", log_path().display()),
    };
    Some((code, reason, line))
}

/// Status line while a rebuild runs; any other line is a problem.
pub const REBUILDING: &str = "rebuilding";

/// Daemon task: checks at start and every hour; NeedsRebuild/NotBuilt → automatic rebuild in
/// [`BUILD_UNIT`]. `show`: short problem line for the status (None = nothing to show).
pub async fn watch(show: impl Fn(Option<String>)) {
    let mut failed = load_failed();
    let mut last: Option<BuildStatus> = None;
    let mut next_check = SystemTime::now();
    loop {
        if SystemTime::now() < next_check {
            tokio::time::sleep(TICK).await;
            continue;
        }
        // Started by us, or by the daemon instance before a restart (auto-update).
        let mut waited = None;
        if build_running().await {
            info!("kdeconnect: automatic rebuild running ({BUILD_UNIT}), waiting for it");
            show(Some(REBUILDING.into()));
            waited = Some(wait_build().await);
        }
        let reason_now = || {
            last.as_ref()
                .and_then(BuildStatus::rebuild_reason)
                .unwrap_or_default()
                .to_string()
        };
        let outcome = take_result().or_else(|| match waited {
            // Ended under our eyes without an outcome: counts as failed, else a build that keeps
            // getting killed (OOM, stop) restarts every check.
            Some(false) => Some((
                -1,
                reason_now(),
                format!(
                    "still running after {} h, stopped",
                    MAX_BUILD.as_secs() / 3600
                ),
            )),
            Some(true) => Some((
                -1,
                reason_now(),
                "ended without a result (stopped or killed)".to_string(),
            )),
            None => None,
        });
        if let Some((code, reason, line)) = outcome {
            if code == 0 {
                info!(reason = %reason, "kdeconnect: automatic rebuild done: {line}");
                failed = None;
                remove(&failed_path());
            } else {
                warn!(
                    exit = code,
                    reason = %reason,
                    "kdeconnect: automatic rebuild failed: {line}; {}",
                    failure_hint(code)
                );
                let f = Failed {
                    at: SystemTime::now(),
                    reason,
                    error: format!("exit {code}: {line}"),
                };
                save_failed(&f);
                failed = Some(f);
            }
        }
        let now = SystemTime::now();
        next_check = now + EVERY;
        let status = check().await;
        let changed = last.as_ref() != Some(&status);
        match &status {
            BuildStatus::Current(m) => {
                if changed {
                    info!("kdeconnect: {m}");
                } else {
                    debug!("kdeconnect: {m}");
                }
                if failed.take().is_some() {
                    remove(&failed_path());
                }
                show(None);
            }
            BuildStatus::Unknown(e) => {
                if changed {
                    warn!("kdeconnect build status unknown: {e}");
                }
                show(None);
            }
            BuildStatus::NeedsRebuild(r) | BuildStatus::NotBuilt(r) => {
                if changed {
                    warn!(
                        "kdeconnect is not our current build: {r}; {}",
                        crate::kde::PATCH_HINT
                    );
                }
                if may_retry(r, failed.as_ref(), now) {
                    match start_build(r).await {
                        Ok(()) => {
                            info!(reason = %r, "kdeconnect: automatic rebuild started ({BUILD_UNIT})");
                            last = Some(status);
                            // Next round waits for it right away.
                            next_check = SystemTime::now();
                            continue;
                        }
                        Err(e) => {
                            warn!("kdeconnect: automatic rebuild not started: {e:#}");
                            let f = Failed {
                                at: now,
                                reason: r.clone(),
                                error: format!("{e:#}"),
                            };
                            save_failed(&f);
                            failed = Some(f);
                        }
                    }
                } else {
                    debug!(reason = %r, "kdeconnect: rebuild skipped, failed for this reason < 24 h ago");
                }
                let err = failed.as_ref().map_or("?", |f| f.error.as_str());
                show(Some(format!("needs rebuild, auto-rebuild failed: {err}")));
            }
        }
        last = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_check() {
        let err = "kdeconnect-build: wrote x\nkdeconnect-build: qt6-base changed: built against 6.9, now 6.10\n";
        assert_eq!(
            parse_check(Some(1), err),
            BuildStatus::NeedsRebuild("qt6-base changed: built against 6.9, now 6.10".into())
        );
        assert_eq!(
            parse_check(Some(0), "kdeconnect-build: kdeconnect 26.08.3 current\n"),
            BuildStatus::Current("kdeconnect 26.08.3 current".into())
        );
        assert!(matches!(
            parse_check(Some(2), "kdeconnect-build: not built (/x)"),
            BuildStatus::NotBuilt(r) if r == "not built (/x)"
        ));
        assert!(
            matches!(parse_check(Some(127), "sh: nope"), BuildStatus::Unknown(e) if e.contains("127"))
        );
        assert!(matches!(parse_check(None, ""), BuildStatus::Unknown(_)));
        assert_eq!(
            parse_check(Some(1), "").rebuild_reason(),
            Some("no message")
        );
        assert_eq!(parse_check(Some(0), "").rebuild_reason(), None);
    }

    #[test]
    fn retry_only_on_new_reason_or_after_a_day() {
        let at = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let f = Failed {
            at,
            reason: "qt6-base changed".into(),
            error: "exit 1: cmake".into(),
        };
        assert!(may_retry("qt6-base changed", None, at));
        assert!(!may_retry(
            "qt6-base changed",
            Some(&f),
            at + Duration::from_secs(3600)
        ));
        assert!(may_retry(
            "recipe changed",
            Some(&f),
            at + Duration::from_secs(60)
        ));
        assert!(may_retry("qt6-base changed", Some(&f), at + RETRY_AFTER));
        // Clock went backwards: no backoff forever.
        assert!(may_retry(
            "qt6-base changed",
            Some(&f),
            at - Duration::from_secs(1)
        ));
    }

    #[test]
    fn failed_roundtrip() {
        let f = Failed {
            at: UNIX_EPOCH + Duration::from_secs(42),
            reason: "not built (/p)".into(),
            error: "exit 3: sudo needed".into(),
        };
        assert_eq!(Failed::parse(&f.format()), Some(f.clone()));
        assert_eq!(Failed::parse("garbage"), None);
        // Multi-line errors (systemd-run stderr) stay one line.
        let multi = Failed {
            error: "a\nb".into(),
            ..f
        };
        assert_eq!(Failed::parse(&multi.format()).unwrap().error, "a b");
    }

    #[test]
    fn parses_result() {
        assert_eq!(
            parse_result("3\nqt changed\n"),
            Some((3, "qt changed".into()))
        );
        assert_eq!(parse_result("0\n"), Some((0, String::new())));
        assert_eq!(parse_result(""), None);
        assert!(failure_hint(3).contains("kdeconnect build"));
        assert!(failure_hint(1).contains(BUILD_UNIT));
    }

    #[test]
    fn embeds_whole_recipe() {
        let build = FILES.iter().find(|(n, _, _)| *n == "build").unwrap().1;
        assert!(build.starts_with("#!/usr/bin/env bash"));
        // The script's recipe() hashes exactly these files, by name in its own dir.
        for (n, _, _) in FILES {
            assert!(build.contains(n), "{n}");
        }
        // …and every patch the script applies is embedded (else it's missing in the recipe dir).
        for p in build.split("$here/").skip(1) {
            let name = p.split('"').next().unwrap();
            if name.ends_with(".patch") {
                assert!(FILES.iter().any(|(n, _, _)| *n == name), "{name}");
            }
        }
    }

    #[test]
    fn wrapper_records_exit_and_log() {
        let dir = std::env::temp_dir().join(format!("wsc-kdebuild-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_file(&dir, WRAPPER.0, WRAPPER.1, 0o755).unwrap();
        let r = dir.join("result");
        let st = std::process::Command::new(dir.join(WRAPPER.0))
            .arg(&r)
            .arg("qt6-base changed")
            .args([
                "sh",
                "-c",
                "echo 'kdeconnect-build: error: sudo needed' >&2; exit 3",
            ])
            .status()
            .unwrap();
        assert_eq!(st.code(), Some(3));
        let res = std::fs::read_to_string(&r).unwrap();
        assert_eq!(parse_result(&res), Some((3, "qt6-base changed".into())));
        let log = std::fs::read_to_string(dir.join("result.log")).unwrap();
        assert_eq!(last_log_line(&log), Some("error: sudo needed"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
