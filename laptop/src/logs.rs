//! Log upload to a private S3 bucket (SeaweedFS on cdn.rutgerpronk.com, path-style, SigV4):
//! the daemon's journal since the last successful upload (+ the update units, kdeconnectd,
//! CLI actions and best effort the system's Bluetooth lines), so debugging needs no log collecting by hand.
//! Key: write-only, from ~/.config/workstation-connect/logs.env (never in the repo); missing
//! file = upload off.

use crate::sigv4::{self, Credentials};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tracing::{Instrument, debug, info, info_span, trace, warn};

const ENDPOINT_HOST: &str = "cdn.rutgerpronk.com";
const BUCKET: &str = "workstation-connect-logs";
const REGION: &str = "us-east-1";
/// Body cap: the newest lines win.
const MAX_BODY: usize = 1_000_000;
/// First upload without a cursor: this much journal.
const FIRST_SINCE: &str = "-1h";
/// Triggers within this window become one upload.
const DEBOUNCE: Duration = Duration::from_secs(5);
const PUT_TIMEOUT: Duration = Duration::from_secs(30);
/// Whole upload incl. journalctl.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const ACCESS_VAR: &str = "WORKSTATION_CONNECT_LOGS_ACCESS_KEY";
const SECRET_VAR: &str = "WORKSTATION_CONNECT_LOGS_SECRET_KEY";
/// TRANSITIONAL (Dec 2026): names in a logs.env from before the rename, see [`migrate_key_names`].
const OLD_ACCESS_VAR: &str = "WSCONNECT_LOGS_ACCESS_KEY";
const OLD_SECRET_VAR: &str = "WSCONNECT_LOGS_SECRET_KEY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Periodic,
    LinkOk,
    LinkFail,
    HotspotOk,
    HotspotFail,
    Update,
    Start,
    Selftest,
    /// kdeconnectd restarted (or tried): hung (watchdog), or the Bluetooth adapter came back.
    KdeRestart,
    /// A CLI/menu action (clip, send, browse, screen) failed.
    ActionFail,
}

impl Reason {
    pub const ALL: [Reason; 10] = [
        Reason::Periodic,
        Reason::LinkOk,
        Reason::LinkFail,
        Reason::HotspotOk,
        Reason::HotspotFail,
        Reason::Update,
        Reason::Start,
        Reason::Selftest,
        Reason::KdeRestart,
        Reason::ActionFail,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Periodic => "periodic",
            Reason::LinkOk => "link-ok",
            Reason::LinkFail => "link-fail",
            Reason::HotspotOk => "hotspot-ok",
            Reason::HotspotFail => "hotspot-fail",
            Reason::Update => "update",
            Reason::Start => "start",
            Reason::Selftest => "selftest",
            Reason::KdeRestart => "kde-restart",
            Reason::ActionFail => "action-fail",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }
}

pub fn env_path() -> PathBuf {
    crate::config::dir().join("logs.env")
}

fn cursor_path() -> PathBuf {
    crate::config::state_dir().join("upload.cursor")
}

/// Own cursor for the CLI action lines: a separate journalctl query (`-u` and `-t` would AND).
fn cli_cursor_path() -> PathBuf {
    crate::config::state_dir().join("upload-cli.cursor")
}

fn read_cursor(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            warn!("log upload: read {}: {e}: starting fresh", path.display());
            None
        }
    }
}

/// `KEY=value` lines (optional quotes, `export`, comments).
pub fn parse_env(text: &str) -> Option<Credentials> {
    let (mut access, mut secret) = (None, None);
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
        match k.trim() {
            ACCESS_VAR | OLD_ACCESS_VAR => access = Some(v),
            SECRET_VAR | OLD_SECRET_VAR => secret = Some(v),
            _ => {}
        }
    }
    Some(Credentials {
        access: access.filter(|s| !s.is_empty())?,
        secret: secret.filter(|s| !s.is_empty())?,
    })
}

/// Ok(None): no logs.env, upload off.
pub fn load_credentials() -> Result<Option<Credentials>> {
    let path = env_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    parse_env(&text)
        .map(Some)
        .with_context(|| format!("{}: needs {ACCESS_VAR}= and {SECRET_VAR}=", path.display()))
}

fn has_old_key_names(text: &str) -> bool {
    text.contains(OLD_ACCESS_VAR) || text.contains(OLD_SECRET_VAR)
}

/// TRANSITIONAL (Dec 2026): rewrites a logs.env with the pre-rename variable names, at daemon
/// start. Until it succeeds [`parse_env`] still reads the old names, so uploads keep working.
/// Remove with OLD_*_VAR once every laptop logged "log upload key: renamed".
pub fn migrate_key_names() {
    let path = env_path();
    match migrate_key_file(&path) {
        Ok(true) => info!(
            "log upload key: renamed the variables in {}",
            path.display()
        ),
        Ok(false) => debug!("log upload key: no old variable names"),
        Err(e) => warn!("log upload key: rename the variables: {e:#}"),
    }
}

/// Ok(false): nothing to rename.
fn migrate_key_file(path: &Path) -> Result<bool> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    if !has_old_key_names(&text) {
        return Ok(false);
    }
    let key =
        parse_env(&text).with_context(|| format!("{}: incomplete, left as is", path.display()))?;
    write_key_file(path, &key.access, &key.secret)?;
    Ok(true)
}

/// Mode 600, replaced atomically: a failed write never loses the key.
fn write_key_file(path: &Path, access: &str, secret: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let tmp = path.with_extension("env.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("open {}", tmp.display()))?;
    // mode() only applies to new files.
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    writeln!(f, "{ACCESS_VAR}={access}\n{SECRET_VAR}={secret}")?;
    std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
}

/// `workstation-connect logs-key`: writes logs.env (mode 600). The daemon reads it per upload.
pub fn write_key(access: &str, secret: &str) -> Result<()> {
    if [access, secret]
        .iter()
        .any(|s| s.is_empty() || s.contains(char::is_whitespace))
    {
        bail!("access and secret key must be non-empty, without spaces");
    }
    let path = env_path();
    std::fs::create_dir_all(crate::config::dir())?;
    write_key_file(&path, access, secret)?;
    // Never the keys themselves.
    info!("log upload key written to {}", path.display());
    println!(
        "wrote {} (mode 600); the daemon uses it from the next upload",
        path.display()
    );
    Ok(())
}

/// (year, month, day, hour, minute, second) in UTC.
pub fn utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        m,
        d,
        (rem / 3600) as u32,
        (rem / 60 % 60) as u32,
        (rem % 60) as u32,
    )
}

/// YYYYMMDDTHHMMSSZ
pub fn amz_date(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = utc(secs);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

fn iso(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = utc(secs);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC")
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .map_err(|e| debug!("hostname: {e}"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|e| {
            debug!("kernel release: {e}");
            "unknown".into()
        })
}

/// New journal lines worth a periodic upload: the uploader's own lines (debug level) don't
/// count, else every upload would cause the next one.
pub fn has_new_lines(journal: &str) -> bool {
    journal
        .lines()
        .any(|l| !l.trim().is_empty() && !l.contains(" workstation_connect::logs: "))
}

/// laptop/<hostname>/<YYYY-MM-DD>/<HHMMSS>-<reason>.log (UTC)
pub fn object_key(host: &str, reason: Reason, secs: u64) -> String {
    let host: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let (y, mo, d, h, mi, s) = utc(secs);
    format!(
        "laptop/{host}/{y:04}-{mo:02}-{d:02}/{h:02}{mi:02}{s:02}-{}.log",
        reason.as_str()
    )
}

/// Splits journalctl --show-cursor output into (entries, cursor of the last entry).
pub fn split_cursor(out: &str) -> (String, Option<String>) {
    let mut lines: Vec<&str> = out.lines().collect();
    let cursor = match lines.last().and_then(|l| l.strip_prefix("-- cursor: ")) {
        Some(c) => {
            let c = c.trim().to_string();
            lines.pop();
            Some(c)
        }
        None => None,
    };
    let mut body = lines.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    (body, cursor)
}

/// Keeps the newest `max` bytes, cut at a line start.
pub fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let start = text[start..].find('\n').map_or(start, |i| start + i + 1);
    format!("[… {} older bytes cut]\n{}", start, &text[start..])
}

async fn run(cmd: &mut Command) -> Result<(bool, String, String)> {
    let out = tokio::time::timeout(Duration::from_secs(20), cmd.kill_on_drop(true).output())
        .await
        .context("timeout")??;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// User journal of workstation-connect, the update and kdeconnect build units and kdeconnectd after
/// `cursor`. No priority filter on purpose: kdeconnectd's lifecycle lines (QT_LOGGING_RULES
/// drop-in from `setup`) are Qt debug messages, journal priority 7.
async fn user_journal(cursor: Option<&str>) -> Result<(String, Option<String>)> {
    journal_after(
        &[
            "-u",
            "workstation-connect",
            "-u",
            crate::update::listen::UNIT,
            "-u",
            crate::update::listen::RUN_UNIT,
            "-u",
            crate::kdebuild::BUILD_UNIT,
            "-u",
            "app-org.kde.kdeconnect.daemon@*",
        ],
        cursor,
    )
    .await
}

/// CLI action lines (logging.rs CLI_IDENTIFIER) after `cursor`.
async fn cli_journal(cursor: Option<&str>) -> Result<(String, Option<String>)> {
    journal_after(&["-t", crate::logging::CLI_IDENTIFIER], cursor).await
}

/// `journalctl --user <matches>` after `cursor` (none: the last hour), with the new cursor.
async fn journal_after(matches: &[&str], cursor: Option<&str>) -> Result<(String, Option<String>)> {
    let mut cmd = Command::new("journalctl");
    cmd.arg("--user").args(matches).args([
        "-o",
        "short-precise",
        "--no-pager",
        "-q",
        "--show-cursor",
    ]);
    match cursor {
        Some(c) => cmd.arg(format!("--after-cursor={c}")),
        None => cmd.arg(format!("--since={FIRST_SINCE}")),
    };
    let (ok, out, err) = run(&mut cmd).await.context("journalctl --user")?;
    if !ok {
        bail!("journalctl --user: {}", err.trim());
    }
    Ok(split_cursor(&out))
}

/// Best effort: system journal (bluetoothd + Bluetooth kernel lines) since `since`; empty when
/// not allowed (user not in systemd-journal/wheel).
async fn system_journal(since: &str) -> String {
    let mut out = String::new();
    let queries: [(&str, Vec<&str>); 2] = [
        ("bluetooth.service", vec!["-b", "-u", "bluetooth"]),
        (
            "kernel (bluetooth)",
            vec![
                "-k",
                "--grep",
                "bluetooth|hci|btusb|mt79|rfcomm|l2cap",
                "--case-sensitive=false",
            ],
        ),
    ];
    for (name, args) in queries {
        let mut cmd = Command::new("journalctl");
        cmd.args(&args)
            .args(["-o", "short-precise", "--no-pager", "-q"])
            .arg(format!("--since={since}"));
        match run(&mut cmd).await {
            Ok((_, lines, _)) if !lines.trim().is_empty() => {
                out.push_str(&format!("\n===== system journal: {name} =====\n{lines}"));
            }
            // No access (not in systemd-journal/wheel) or nothing new: expected, best effort.
            Ok((ok, _, err)) => trace!(ok, "system journal {name}: empty: {}", err.trim()),
            Err(e) => debug!("system journal {name}: {e:#}"),
        }
    }
    out
}

struct Payload {
    body: String,
    /// (file, cursor) to save after a successful PUT.
    cursors: Vec<(PathBuf, String)>,
    new_lines: bool,
}

async fn build(reasons: &[Reason], extra: Option<&str>, now: u64) -> Result<Payload> {
    let path = cursor_path();
    let saved = read_cursor(&path);
    let cli_saved = read_cursor(&cli_cursor_path());
    // Cursor file mtime = last successful upload: the system journal starts there.
    let since = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .filter(|_| saved.is_some())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(FIRST_SINCE.to_string(), |d| format!("@{}", d.as_secs()));
    let (user, cursor) = match user_journal(saved.as_deref()).await {
        Ok(j) => j,
        // A cursor journald no longer knows (rotated/vacuumed): start fresh.
        Err(e) if saved.is_some() => {
            warn!("log upload: {e:#}: reading the last hour instead");
            user_journal(None).await?
        }
        Err(e) => return Err(e),
    };
    // Best effort: a broken CLI query must not stop the daemon's upload.
    let (cli, cli_cursor) = match cli_journal(cli_saved.as_deref()).await {
        Ok(j) => j,
        Err(e) if cli_saved.is_some() => {
            warn!("log upload: CLI lines: {e:#}: reading the last hour instead");
            cli_journal(None).await.unwrap_or_else(|e| {
                warn!("log upload: CLI lines: {e:#}");
                (format!("(journalctl failed: {e:#})\n"), None)
            })
        }
        Err(e) => {
            warn!("log upload: CLI lines: {e:#}");
            (format!("(journalctl failed: {e:#})\n"), None)
        }
    };
    let new_lines = has_new_lines(&user) || has_new_lines(&cli);
    let system = system_journal(&since).await;
    debug!(
        cursor = saved.is_some(),
        user_bytes = user.len(),
        cli_bytes = cli.len(),
        system_bytes = system.len(),
        new_lines,
        "log upload: journal read"
    );
    let names: Vec<_> = reasons.iter().map(|r| r.as_str()).collect();
    let mut head = format!(
        "host: {}\nworkstation-connect: {}\nkernel: {}\nreason: {}\ntime: {}\njournal since: {}\n",
        hostname(),
        crate::update::VERSION_LONG,
        kernel(),
        names.join(", "),
        iso(now),
        if saved.is_some() {
            "last upload"
        } else {
            FIRST_SINCE
        },
    );
    if let Some(x) = extra {
        head.push('\n');
        head.push_str(x);
        if !x.ends_with('\n') {
            head.push('\n');
        }
    }
    let logs = format!(
        "\n===== user journal =====\n{user}\n===== CLI actions ({}) =====\n{cli}{system}",
        crate::logging::CLI_IDENTIFIER
    );
    let room = MAX_BODY.saturating_sub(head.len()).max(64 * 1024);
    let cursors = [(path, cursor), (cli_cursor_path(), cli_cursor)]
        .into_iter()
        .filter_map(|(p, c)| Some((p, c?)))
        .collect();
    Ok(Payload {
        body: head + &tail(&logs, room),
        cursors,
        new_lines,
    })
}

fn put_blocking(creds: &Credentials, key: &str, body: String) -> Result<()> {
    let uri = sigv4::encode_path(&format!("/{BUCKET}/{key}"));
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let date = amz_date(secs);
    let hash = sigv4::sha256_hex(body.as_bytes());
    let ctype = "text/plain; charset=utf-8";
    let auth = sigv4::authorization(
        creds,
        REGION,
        "s3",
        &date,
        &sigv4::Request {
            method: "PUT",
            uri: &uri,
            query: "",
            headers: &[
                ("content-type", ctype),
                ("host", ENDPOINT_HOST),
                ("x-amz-content-sha256", &hash),
                ("x-amz-date", &date),
            ],
            payload_sha256: &hash,
        },
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(PUT_TIMEOUT))
        .http_status_as_error(false)
        .user_agent(crate::update::USER_AGENT)
        .build()
        .into();
    let mut res = agent
        .put(&format!("https://{ENDPOINT_HOST}{uri}"))
        .header("Content-Type", ctype)
        .header("x-amz-content-sha256", &hash)
        .header("x-amz-date", &date)
        .header("Authorization", &auth)
        .send(body)
        .context("PUT")?;
    let status = res.status();
    if !status.is_success() {
        let text = res.body_mut().read_to_string().unwrap_or_else(|e| {
            debug!("log upload: error body unreadable: {e}");
            String::new()
        });
        bail!(
            "PUT {key}: HTTP {status}: {}",
            text.chars().take(300).collect::<String>()
        );
    }
    Ok(())
}

/// One upload. Ok(None): skipped (no logs.env, or periodic without new lines). The cursor only
/// moves after a successful PUT.
pub async fn upload(reasons: &[Reason], extra: Option<&str>) -> Result<Option<String>> {
    let Some(creds) = load_credentials()? else {
        return Ok(None);
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let p = build(reasons, extra, now).await?;
    if reasons == [Reason::Periodic] && !p.new_lines {
        debug!("log upload: nothing new");
        return Ok(None);
    }
    let reason = reasons.first().copied().unwrap_or(Reason::Periodic);
    let key = object_key(&hostname(), reason, now);
    let size = p.body.len();
    let k = key.clone();
    let t = std::time::Instant::now();
    tokio::task::spawn_blocking(move || put_blocking(&creds, &k, p.body))
        .await
        .context("upload task")??;
    let elapsed_ms = t.elapsed().as_millis() as u64;
    for (path, c) in p.cursors {
        let res = std::fs::create_dir_all(crate::config::state_dir())
            .and_then(|()| std::fs::write(&path, c));
        if let Err(e) = res {
            warn!("log upload: write {}: {e}", path.display());
        }
    }
    // debug, not info: an info line per upload would be "new lines" for the next periodic one.
    debug!(elapsed_ms, "log upload: {key} ({size} bytes)");
    Ok(Some(key))
}

enum Job {
    Trigger(Reason),
    /// Retry pending reasons only (network back).
    Retry,
    Now {
        reason: Reason,
        extra: Option<String>,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
}

/// Daemon side: debounced, one upload at a time, never blocks callers.
#[derive(Clone)]
pub struct Uploader {
    tx: mpsc::Sender<Job>,
}

impl Uploader {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(serve(rx).instrument(info_span!("log_upload")));
        Self { tx }
    }

    fn queue(&self, job: Job, what: &str) {
        match self.tx.try_send(job) {
            Ok(()) => debug!("log upload: {what} queued"),
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!("log upload: queue full, {what} dropped")
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                warn!("log upload: uploader gone, {what} dropped")
            }
        }
    }

    /// Upload soon (debounced), also when nothing new happened since the last one (except periodic).
    pub fn trigger(&self, reason: Reason) {
        self.queue(Job::Trigger(reason), reason.as_str());
    }

    /// Network back: retry uploads that failed (if any).
    pub fn retry(&self) {
        self.queue(Job::Retry, "retry");
    }

    /// Upload right away with `extra` after the header; returns the object key.
    pub async fn now(&self, reason: Reason, extra: Option<String>) -> Result<Option<String>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Job::Now {
                reason,
                extra,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("uploader gone"))?;
        rx.await?
    }
}

/// Merges a reason into the pending list: periodic only when alone, no duplicates.
pub fn merge(pending: &mut Vec<Reason>, r: Reason) {
    if r == Reason::Periodic && !pending.is_empty() {
        return;
    }
    pending.retain(|p| *p != Reason::Periodic);
    if !pending.contains(&r) {
        pending.push(r);
    }
}

async fn attempt(
    reasons: &[Reason],
    extra: Option<&str>,
    off_logged: &mut bool,
) -> Result<Option<String>> {
    match tokio::time::timeout(UPLOAD_TIMEOUT, upload(reasons, extra)).await {
        Err(_) => bail!("log upload: no result after {}s", UPLOAD_TIMEOUT.as_secs()),
        Ok(Ok(None)) if load_credentials().ok().flatten().is_none() => {
            if !*off_logged {
                info!("log upload off: no {}", env_path().display());
                *off_logged = true;
            }
            Ok(None)
        }
        Ok(r) => {
            *off_logged = false;
            r
        }
    }
}

async fn serve(mut rx: mpsc::Receiver<Job>) {
    // Reasons whose upload hasn't succeeded yet.
    let mut pending: Vec<Reason> = Vec::new();
    let mut off_logged = false;
    while let Some(job) = rx.recv().await {
        match job {
            Job::Now {
                reason,
                extra,
                reply,
            } => {
                let r = attempt(&[reason], extra.as_deref(), &mut off_logged).await;
                if let Err(e) = &r {
                    warn!("log upload ({}): {e:#}", reason.as_str());
                }
                if reply.send(r).is_err() {
                    debug!("log upload ({}): requester gone", reason.as_str());
                }
                continue;
            }
            Job::Retry if pending.is_empty() => {
                trace!("log upload: retry, nothing pending");
                continue;
            }
            Job::Retry => {}
            Job::Trigger(r) => merge(&mut pending, r),
        }
        // Collect the burst (connect outcome + mode change + …) into one upload.
        let deadline = tokio::time::Instant::now() + DEBOUNCE;
        let mut now_jobs = Vec::new();
        while let Ok(Some(job)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            match job {
                Job::Trigger(r) => merge(&mut pending, r),
                Job::Retry => {}
                j @ Job::Now { .. } => now_jobs.push(j),
            }
        }
        let names: Vec<_> = pending.iter().map(|r| r.as_str()).collect();
        debug!(reasons = %names.join(","), "log upload: debounce over, uploading");
        match attempt(&pending, None, &mut off_logged).await {
            Ok(_) => pending.clear(),
            Err(e) => {
                let names: Vec<_> = pending.iter().map(|r| r.as_str()).collect();
                warn!(
                    "log upload ({}): {e:#}; retrying at the next trigger",
                    names.join(", ")
                );
                pending.retain(|r| *r != Reason::Periodic);
            }
        }
        for job in now_jobs {
            if let Job::Now {
                reason,
                extra,
                reply,
            } = job
            {
                let r = attempt(&[reason], extra.as_deref(), &mut off_logged).await;
                if let Err(e) = &r {
                    warn!("log upload ({}): {e:#}", reason.as_str());
                }
                if reply.send(r).is_err() {
                    debug!("log upload ({}): requester gone", reason.as_str());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(utc(1_795_466_724), (2026, 11, 23, 20, 45, 24));
        assert_eq!(amz_date(1_369_353_600), "20130524T000000Z");
    }

    #[test]
    fn object_keys() {
        assert_eq!(
            object_key("my laptop", Reason::LinkFail, 1_795_466_724),
            "laptop/my_laptop/2026-11-23/204524-link-fail.log"
        );
        for r in Reason::ALL {
            assert_eq!(Reason::parse(r.as_str()), Some(r));
        }
    }

    #[test]
    fn parses_env() {
        let c = parse_env(
            "# key\nexport WORKSTATION_CONNECT_LOGS_ACCESS_KEY=\"ak\"\nWORKSTATION_CONNECT_LOGS_SECRET_KEY=s/k+\n",
        )
        .unwrap();
        assert_eq!((c.access.as_str(), c.secret.as_str()), ("ak", "s/k+"));
        assert_eq!(parse_env("WORKSTATION_CONNECT_LOGS_ACCESS_KEY=ak\n"), None);
        assert_eq!(
            parse_env(
                "WORKSTATION_CONNECT_LOGS_ACCESS_KEY=\nWORKSTATION_CONNECT_LOGS_SECRET_KEY=x"
            ),
            None
        );
    }

    #[test]
    fn renames_old_key_names() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("wsc-logs-key-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("logs.env");
        assert!(!migrate_key_file(&path).unwrap());

        std::fs::write(&path, "WSCONNECT_LOGS_ACCESS_KEY=ak\n").unwrap();
        assert!(migrate_key_file(&path).is_err());
        assert!(path.exists());

        std::fs::write(
            &path,
            "WSCONNECT_LOGS_ACCESS_KEY=ak\nWSCONNECT_LOGS_SECRET_KEY=s/k+\n",
        )
        .unwrap();
        assert!(migrate_key_file(&path).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!has_old_key_names(&text));
        let c = parse_env(&text).unwrap();
        assert_eq!((c.access.as_str(), c.secret.as_str()), ("ak", "s/k+"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!migrate_key_file(&path).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn splits_cursor() {
        let (body, c) = split_cursor("a\nb\n-- cursor: s=1;i=2\n");
        assert_eq!(body, "a\nb\n");
        assert_eq!(c.as_deref(), Some("s=1;i=2"));
        assert_eq!(split_cursor(""), (String::new(), None));
    }

    #[test]
    fn own_lines_are_not_new() {
        assert!(!has_new_lines(""));
        assert!(!has_new_lines(
            "Nov 23 20:45:24.1 host workstation-connect[1]: DEBUG log_upload: workstation_connect::logs: log upload: x\n"
        ));
        assert!(has_new_lines(
            "Nov 23 20:45:24.1 host workstation-connect[1]:  INFO workstation_connect::daemon: resumed\n"
        ));
    }

    #[test]
    fn tails_at_line_start() {
        assert_eq!(tail("abc\n", 10), "abc\n");
        let t = tail("line one\nline two\nline three\n", 15);
        assert!(t.ends_with("\nline three\n"), "{t}");
        assert!(!t.contains("two"), "{t}");
        assert!(t.starts_with("[… "), "{t}");
    }

    #[test]
    fn merges_reasons() {
        let mut p = vec![];
        merge(&mut p, Reason::Periodic);
        assert_eq!(p, [Reason::Periodic]);
        merge(&mut p, Reason::LinkOk);
        merge(&mut p, Reason::LinkOk);
        merge(&mut p, Reason::Periodic);
        assert_eq!(p, [Reason::LinkOk]);
        merge(&mut p, Reason::HotspotFail);
        assert_eq!(p, [Reason::LinkOk, Reason::HotspotFail]);
    }
}
