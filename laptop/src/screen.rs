//! `workstation-connect screen`: the phone's screen in a window via scrcpy over Android wireless
//! debugging (on anyway for Shizuku; Android only keeps it on while the phone is on Wi-Fi).
//!
//! Finding the phone, first that works: a ready adb device (stale network entries dropped) →
//! mDNS (`adb mdns services`, same network) → last working ip:port (state file) → the phone's
//! Tailscale IP with the last known port (no shared LAN, e.g. eduroam).
//! None of them (or no adb): the Shizuku route (`screen_session.rs`), scrcpy through the app's
//! Shizuku helper over the daemon's Bluetooth link + TCP; needs no wireless debugging and no adb.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tracing::{debug, info, warn};

const ADB_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP reachability check before `adb connect` (whose own timeout is long and server-side).
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// adb's mDNS discovery needs a moment after the adb server starts.
const MDNS_TRIES: u32 = 4;
const MDNS_GAP: Duration = Duration::from_millis(750);
/// After `adb connect`: until the device state is `device`.
const READY_TIMEOUT: Duration = Duration::from_secs(4);
const DAEMON_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_SERVICE: &str = "_adb-tls-connect._tcp";
/// scrcpy stderr lines kept for the error message.
const STDERR_TAIL: usize = 12;

/// Human-readable failures: the message goes into the desktop notification as is.
#[derive(Debug)]
pub enum ScreenError {
    Missing {
        bin: &'static str,
        package: &'static str,
    },
    NotPaired {
        addr: String,
    },
    NotFound {
        tried: Vec<String>,
        mdns_note: Option<String>,
        /// Phone's Tailscale IP when it couldn't be tried: no port known (no mDNS, no screen.json).
        tailscale_no_port: Option<Ipv4Addr>,
    },
    Scrcpy {
        code: Option<i32>,
        tail: String,
    },
    /// Neither wireless debugging nor the Shizuku route reached the phone.
    NoRoute {
        adb: String,
        shizuku: String,
    },
}

impl fmt::Display for ScreenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScreenError::Missing { bin, package } => {
                write!(f, "{bin} is not installed (package {package})")
            }
            ScreenError::NotPaired { addr } => write!(
                f,
                "phone at {addr} refuses this laptop: not paired for wireless debugging. On the \
                 phone: Developer options → Wireless debugging → Pair device with pairing code, \
                 then run `adb pair <ip:port> <code>` here"
            ),
            ScreenError::NotFound {
                tried,
                mdns_note,
                tailscale_no_port,
            } => {
                write!(
                    f,
                    "phone not found: wireless debugging must be on and the phone on Wi-Fi \
                     (Android turns it off without Wi-Fi, also while the phone runs the hotspot)"
                )?;
                if let Some(n) = mdns_note {
                    write!(f, "; {n}")?;
                }
                if !tried.is_empty() {
                    write!(f, "; tried {}", tried.join(", "))?;
                }
                match (tailscale_no_port, tried.is_empty()) {
                    (Some(ip), _) => write!(
                        f,
                        "; phone is reachable via Tailscale ({ip}) but its wireless debugging port \
                         is unknown: connect once on the same Wi-Fi so it gets remembered"
                    ),
                    (None, true) => write!(
                        f,
                        "; no address to try (no mDNS answer, no last address, no Tailscale IP)"
                    ),
                    (None, false) => Ok(()),
                }
            }
            ScreenError::NoRoute { adb, shizuku } => write!(
                f,
                "phone screen unavailable. Via the app (Shizuku): {shizuku}. Via wireless \
                 debugging: {adb}"
            ),
            ScreenError::Scrcpy { code, tail } => {
                match code {
                    Some(2) => write!(f, "scrcpy: connection to the phone dropped (exit 2)")?,
                    Some(c) => write!(f, "scrcpy failed (exit {c})")?,
                    None => write!(f, "scrcpy killed by a signal")?,
                }
                if !tail.is_empty() {
                    write!(f, ": {tail}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ScreenError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub state: String,
}

impl Device {
    /// Wireless debugging entry (`ip:port` or adb's mDNS auto-connect name), not USB.
    fn is_network(&self) -> bool {
        self.serial.parse::<SocketAddr>().is_ok() || self.serial.contains(CONNECT_SERVICE)
    }
}

/// `adb devices`: "List of devices attached" then `<serial>\t<state>` lines.
pub fn parse_devices(out: &str) -> Vec<Device> {
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("List of devices") && !l.starts_with('*'))
        .filter_map(|l| {
            let (serial, state) = l
                .split_once('\t')
                .or_else(|| l.split_once(char::is_whitespace))?;
            Some(Device {
                serial: serial.trim().to_string(),
                state: state.trim().to_string(),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsService {
    /// Instance name, e.g. `adb-4A1B2C3D-xYz123`.
    pub name: String,
    pub addr: SocketAddr,
}

/// `adb mdns services` lines: `<name>\t_adb-tls-connect._tcp\t<ip:port>` (pairing services skipped).
pub fn parse_mdns(out: &str) -> Vec<MdnsService> {
    out.lines()
        .filter_map(|l| {
            let tokens: Vec<&str> = l.split_whitespace().collect();
            if !tokens
                .iter()
                .any(|t| t.trim_end_matches('.') == CONNECT_SERVICE)
            {
                return None;
            }
            let addr = tokens.last()?.parse().ok()?;
            Some(MdnsService {
                name: tokens.first()?.to_string(),
                addr,
            })
        })
        .collect()
}

/// `adb mdns check`: Some(note) when adb's mDNS backend is unusable.
pub fn mdns_unavailable(out: &str) -> Option<String> {
    out.to_lowercase()
        .contains("unavailable")
        .then(|| format!("adb's mDNS discovery is unavailable ({})", out.trim()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connect {
    Connected,
    NotPaired,
    Refused,
    Unreachable,
    Other(String),
}

/// `adb connect` output (stdout + stderr).
pub fn classify_connect(out: &str) -> Connect {
    let l = out.to_lowercase();
    if l.contains("failed to authenticate") || l.contains("unauthorized") {
        Connect::NotPaired
    } else if l.contains("connected to") && !l.contains("failed") && !l.contains("cannot") {
        Connect::Connected
    } else if l.contains("refused") {
        Connect::Refused
    } else if [
        "timed out",
        "no route to host",
        "network is unreachable",
        "host is down",
    ]
    .iter()
    .any(|s| l.contains(s))
    {
        Connect::Unreachable
    } else {
        Connect::Other(out.trim().to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Mdns,
    Remembered,
    Tailscale,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Mdns => "mDNS",
            Source::Remembered => "last address",
            Source::Tailscale => "Tailscale",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub addr: SocketAddr,
    pub source: Source,
    /// mDNS instance name (to remember).
    pub name: Option<String>,
}

/// Last working wireless debugging address (`screen.json` in the state dir).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remembered {
    pub addr: SocketAddr,
    #[serde(default)]
    pub mdns_name: Option<String>,
}

/// Try order: mDNS (the remembered phone first), last address, Tailscale IP with the freshest
/// known port (mDNS, else remembered). No duplicates.
pub fn candidates(
    mdns: &[MdnsService],
    remembered: Option<&Remembered>,
    tailscale: Option<Ipv4Addr>,
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut push = |c: Candidate| {
        if !out.iter().any(|o| o.addr == c.addr) {
            out.push(c);
        }
    };
    let wanted = remembered.and_then(|r| r.mdns_name.as_deref());
    let mut services: Vec<&MdnsService> = mdns.iter().collect();
    services.sort_by_key(|s| Some(s.name.as_str()) != wanted);
    for s in &services {
        push(Candidate {
            addr: s.addr,
            source: Source::Mdns,
            name: Some(s.name.clone()),
        });
    }
    if let Some(r) = remembered {
        push(Candidate {
            addr: r.addr,
            source: Source::Remembered,
            name: r.mdns_name.clone(),
        });
    }
    let port = services
        .first()
        .map(|s| s.addr.port())
        .or(remembered.map(|r| r.addr.port()));
    if let (Some(ip), Some(port)) = (tailscale, port) {
        push(Candidate {
            addr: SocketAddr::new(IpAddr::V4(ip), port),
            source: Source::Tailscale,
            name: remembered.and_then(|r| r.mdns_name.clone()),
        });
    }
    out
}

/// Last `n` non-empty lines, joined with " | " (fits a notification).
pub fn tail_lines(lines: &[String], n: usize) -> String {
    let start = lines.len().saturating_sub(n);
    lines[start..]
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

pub fn state_path() -> PathBuf {
    crate::config::state_dir().join("screen.json")
}

fn load_remembered() -> Option<Remembered> {
    let path = state_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            debug!("screen: {}: {e}: no last address", path.display());
            return None;
        }
    };
    serde_json::from_str(&text)
        .map_err(|e| warn!("screen: {}: unreadable ({e}), ignoring", path.display()))
        .ok()
}

fn remember(r: &Remembered) {
    let path = state_path();
    if load_remembered().as_ref() == Some(r) {
        return;
    }
    let res = std::fs::create_dir_all(crate::config::state_dir())
        .and_then(|()| std::fs::write(&path, serde_json::to_string(r).expect("plain struct")));
    match res {
        Ok(()) => {
            info!(addr = %r.addr, name = ?r.mdns_name, "screen: remembered the phone's address")
        }
        Err(e) => warn!("screen: write {}: {e}", path.display()),
    }
}

async fn adb(args: &[&str], timeout: Duration) -> Result<std::process::Output> {
    let t = Instant::now();
    let out = tokio::time::timeout(
        timeout,
        Command::new("adb").args(args).kill_on_drop(true).output(),
    )
    .await
    .with_context(|| {
        format!(
            "adb {}: no answer in {} s",
            args.join(" "),
            timeout.as_secs()
        )
    })?
    .with_context(|| format!("run adb {}", args.join(" ")))?;
    debug!(
        ?args,
        status = %out.status,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "adb"
    );
    Ok(out)
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

async fn devices() -> Result<Vec<Device>> {
    let out = adb(&["devices"], ADB_TIMEOUT).await?;
    if !out.status.success() {
        anyhow::bail!("adb devices failed ({}): {}", out.status, text(&out).trim());
    }
    Ok(parse_devices(&String::from_utf8_lossy(&out.stdout)))
}

async fn disconnect(serial: &str, why: &str) {
    info!(serial, why, "screen: adb disconnect");
    match adb(&["disconnect", serial], ADB_TIMEOUT).await {
        Ok(o) if o.status.success() => {}
        Ok(o) => warn!(serial, "screen: adb disconnect: {}", text(&o).trim()),
        Err(e) => warn!(serial, "screen: adb disconnect: {e:#}"),
    }
}

/// mDNS connect services, plus a note when adb's mDNS backend is off.
async fn mdns() -> (Vec<MdnsService>, Option<String>) {
    match adb(&["mdns", "check"], ADB_TIMEOUT).await {
        Ok(o) => {
            let out = text(&o);
            debug!("screen: adb mdns check: {}", out.trim());
            if let Some(note) = mdns_unavailable(&out) {
                warn!("screen: {note}");
                return (vec![], Some(note));
            }
        }
        Err(e) => warn!("screen: adb mdns check: {e:#}"),
    }
    let t = Instant::now();
    for attempt in 1..=MDNS_TRIES {
        match adb(&["mdns", "services"], ADB_TIMEOUT).await {
            Ok(o) => {
                let found = parse_mdns(&String::from_utf8_lossy(&o.stdout));
                if !found.is_empty() {
                    debug!(
                        attempt,
                        found = found.len(),
                        elapsed_ms = t.elapsed().as_millis() as u64,
                        "screen: mDNS found wireless debugging"
                    );
                    return (found, None);
                }
            }
            Err(e) => warn!("screen: adb mdns services: {e:#}"),
        }
        if attempt < MDNS_TRIES {
            tokio::time::sleep(MDNS_GAP).await;
        }
    }
    debug!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "screen: no wireless debugging service via mDNS"
    );
    (vec![], None)
}

/// Phone's Tailscale IPv4: the running daemon's status, else the daemon's state file.
async fn tailscale_ip() -> Option<Ipv4Addr> {
    match tokio::time::timeout(DAEMON_TIMEOUT, crate::ctl::request("status")).await {
        Ok(Ok(answer)) => match serde_json::from_str::<serde_json::Value>(&answer) {
            Ok(v) => {
                let ip = v["tailscale"]["phone"]
                    .as_str()
                    .and_then(|s| s.parse().ok());
                debug!(?ip, "screen: phone Tailscale IP from the daemon");
                return ip;
            }
            Err(e) => warn!("screen: daemon status unreadable: {e}"),
        },
        Ok(Err(e)) => debug!("screen: {e:#}: Tailscale IP from the state file"),
        Err(_) => warn!(
            "screen: daemon status took over {} s: Tailscale IP from the state file",
            DAEMON_TIMEOUT.as_secs()
        ),
    }
    crate::tailscale::load_managed()
}

enum Probe {
    Open,
    Refused,
    NoAnswer(String),
}

async fn probe(addr: SocketAddr) -> Probe {
    match tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(addr)).await {
        Ok(Ok(_)) => Probe::Open,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => Probe::Refused,
        Ok(Err(e)) => Probe::NoAnswer(e.to_string()),
        Err(_) => Probe::NoAnswer(format!("no answer in {} s", PROBE_TIMEOUT.as_secs())),
    }
}

/// After `adb connect`: waits until `serial` is `device`. Err(NotPaired) when unauthorized.
async fn wait_ready(serial: &str) -> Result<bool> {
    let t = Instant::now();
    let mut last = String::new();
    loop {
        let state = devices()
            .await?
            .into_iter()
            .find(|d| d.serial == serial)
            .map(|d| d.state)
            .unwrap_or_else(|| "missing".into());
        if state != last {
            debug!(serial, state, "screen: adb device state");
            last = state.clone();
        }
        match state.as_str() {
            "device" => return Ok(true),
            "unauthorized" => {
                disconnect(serial, "unauthorized").await;
                return Err(ScreenError::NotPaired {
                    addr: serial.to_string(),
                }
                .into());
            }
            _ if t.elapsed() > READY_TIMEOUT => {
                warn!(serial, state, "screen: adb device not ready after connect");
                disconnect(serial, "not ready").await;
                return Ok(false);
            }
            _ => tokio::time::sleep(Duration::from_millis(300)).await,
        }
    }
}

/// Serial of a ready adb device, connecting if needed.
async fn find_phone() -> Result<String> {
    let remembered = load_remembered();
    let devs = devices().await?;
    debug!(devices = ?devs, "screen: adb devices");
    let mut unauthorized = None;
    for d in devs
        .iter()
        .filter(|d| d.is_network() && d.state != "device")
    {
        if d.state == "unauthorized" {
            unauthorized = Some(d.serial.clone());
        }
        disconnect(&d.serial, &format!("stale ({})", d.state)).await;
    }
    let ready: Vec<&Device> = devs.iter().filter(|d| d.state == "device").collect();
    let pick = ready
        .iter()
        .find(|d| {
            remembered
                .as_ref()
                .is_some_and(|r| r.addr.to_string() == d.serial)
        })
        .or(ready.first());
    if let Some(d) = pick {
        info!(
            serial = d.serial,
            others = ready.len() - 1,
            "screen: using the existing adb device"
        );
        if d.serial.contains(CONNECT_SERVICE) {
            // adb's own mDNS auto-connect: learn its ip:port for the Tailscale fallback.
            let (services, _) = mdns().await;
            if let Some(s) = services.iter().find(|s| d.serial.starts_with(&s.name)) {
                remember(&Remembered {
                    addr: s.addr,
                    mdns_name: Some(s.name.clone()),
                });
            }
        } else if let Ok(addr) = d.serial.parse::<SocketAddr>() {
            remember(&Remembered {
                addr,
                mdns_name: remembered.as_ref().and_then(|r| r.mdns_name.clone()),
            });
        }
        return Ok(d.serial.clone());
    }

    let ((services, mdns_note), ts) = tokio::join!(mdns(), tailscale_ip());
    let list = candidates(&services, remembered.as_ref(), ts);
    // A Tailscale candidate needs a port from mDNS or screen.json (only written after a working
    // connection); without one the IP alone is useless.
    let tailscale_no_port = ts.filter(|_| !list.iter().any(|c| c.source == Source::Tailscale));
    if let Some(ip) = tailscale_no_port {
        debug!(%ip, "screen: phone's Tailscale IP known but no port remembered: can't try it");
    }
    info!(
        candidates = ?list.iter().map(|c| format!("{} ({})", c.addr, c.source.as_str())).collect::<Vec<_>>(),
        "screen: no adb device, connecting"
    );
    let mut tried = Vec::new();
    let mut not_paired = unauthorized;
    for c in &list {
        let addr = c.addr.to_string();
        let what = format!("{addr} ({})", c.source.as_str());
        match probe(c.addr).await {
            Probe::Open => {}
            Probe::Refused => {
                debug!(%addr, "screen: port closed (wireless debugging off, or its port changed)");
                tried.push(format!("{what}: port closed"));
                continue;
            }
            Probe::NoAnswer(e) => {
                debug!(%addr, "screen: unreachable: {e}");
                tried.push(format!("{what}: unreachable"));
                continue;
            }
        }
        let out = adb(&["connect", &addr], ADB_TIMEOUT).await?;
        let msg = text(&out);
        match classify_connect(&msg) {
            Connect::Connected => match wait_ready(&addr).await {
                Ok(true) => {
                    info!(%addr, source = c.source.as_str(), "screen: adb connected");
                    remember(&Remembered {
                        addr: c.addr,
                        mdns_name: c.name.clone(),
                    });
                    return Ok(addr);
                }
                Ok(false) => tried.push(format!("{what}: connected but not ready")),
                Err(e) if e.is::<ScreenError>() => {
                    warn!(%addr, "screen: adb unauthorized after connect");
                    not_paired = Some(addr);
                }
                Err(e) => return Err(e),
            },
            Connect::NotPaired => {
                warn!(%addr, "screen: adb connect: not paired: {}", msg.trim());
                disconnect(&addr, "not paired").await;
                not_paired = Some(addr);
            }
            Connect::Refused => tried.push(format!("{what}: refused")),
            Connect::Unreachable => tried.push(format!("{what}: unreachable")),
            Connect::Other(m) => {
                warn!(%addr, "screen: adb connect: {m}");
                tried.push(format!("{what}: {m}"));
            }
        }
    }
    if let Some(addr) = not_paired {
        return Err(ScreenError::NotPaired { addr }.into());
    }
    warn!(
        ?tried,
        mdns_note,
        ?tailscale_no_port,
        "screen: phone not found"
    );
    Err(ScreenError::NotFound {
        tried,
        mdns_note,
        tailscale_no_port,
    }
    .into())
}

pub async fn run() -> Result<()> {
    if !crate::actions::which("scrcpy") {
        return Err(ScreenError::Missing {
            bin: "scrcpy",
            package: "scrcpy",
        }
        .into());
    }
    let t = Instant::now();
    // Wireless debugging first (direct, no app involved); else the app's Shizuku helper.
    let adb_err = if crate::actions::which("adb") {
        match find_phone().await {
            Ok(serial) => {
                info!(
                    serial,
                    elapsed_ms = t.elapsed().as_millis() as u64,
                    "screen: starting scrcpy (wireless debugging)"
                );
                return scrcpy(vec!["--serial".into(), serial], vec![], t).await;
            }
            Err(e) => format!("{e:#}"),
        }
    } else {
        ScreenError::Missing {
            bin: "adb",
            package: "android-tools",
        }
        .to_string()
    };
    info!("screen: wireless debugging route failed ({adb_err}): trying the Shizuku route");
    let relay = match shizuku_relay().await {
        Ok(r) => r,
        Err(e) => {
            let err = ScreenError::NoRoute {
                adb: adb_err,
                shizuku: format!("{e:#}"),
            };
            warn!("screen: {err}");
            return Err(err.into());
        }
    };
    info!(
        port = relay.port,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "screen: starting scrcpy (Shizuku route)"
    );
    scrcpy(relay.scrcpy_args(), relay.env(), t).await
    // relay dropped here: tunnel, shim socket and adb link go away with scrcpy
}

async fn shizuku_relay() -> Result<crate::screen_session::Relay> {
    let info = crate::screen_session::request().await?;
    crate::screen_session::Relay::start(info).await
}

/// Runs scrcpy with the route's `args` + `env` until it closes.
async fn scrcpy(
    mut args: Vec<String>,
    env: Vec<(&'static str, std::ffi::OsString)>,
    t: Instant,
) -> Result<()> {
    // No --turn-screen-off: Rutger wants the phone screen to stay on (2026-12-06).
    args.push("--stay-awake".into());
    debug!(?args, "screen: scrcpy args");
    let mut child = Command::new("scrcpy")
        .args(&args)
        .envs(env)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start scrcpy")?;
    let stderr = child.stderr.take().expect("piped");
    let echo = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let collect = tokio::spawn(async move {
        let mut lines = Vec::new();
        let mut r = BufReader::new(stderr).lines();
        loop {
            match r.next_line().await {
                Ok(Some(l)) => {
                    if echo {
                        eprintln!("{l}");
                    }
                    debug!("scrcpy: {l}");
                    lines.push(l);
                    if lines.len() > 4 * STDERR_TAIL {
                        lines.drain(..lines.len() - STDERR_TAIL);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    warn!("screen: reading scrcpy stderr: {e}");
                    break;
                }
            }
        }
        lines
    });
    let status = child.wait().await.context("wait for scrcpy")?;
    let lines = collect.await.unwrap_or_else(|e| {
        warn!("screen: scrcpy stderr reader: {e}");
        Vec::new()
    });
    let secs = t.elapsed().as_secs();
    if status.success() {
        info!(secs, "screen: scrcpy closed");
        return Ok(());
    }
    let err = ScreenError::Scrcpy {
        code: status.code(),
        tail: tail_lines(&lines, STDERR_TAIL),
    };
    warn!(secs, %status, "screen: {err}");
    Err(err.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_devices() {
        let out = "* daemon not running; starting now at tcp:5037\n* daemon started successfully\n\
            List of devices attached\n\
            192.168.1.5:37123\toffline\n\
            adb-4A1B-xYz._adb-tls-connect._tcp\tdevice\n\
            4A1B2C3D\tunauthorized\n\
            ZZ\tno permissions (missing udev rules?)\n\n";
        let d = parse_devices(out);
        assert_eq!(d.len(), 4);
        assert_eq!(
            d[0],
            Device {
                serial: "192.168.1.5:37123".into(),
                state: "offline".into()
            }
        );
        assert!(d[0].is_network() && d[1].is_network() && !d[2].is_network());
        assert_eq!(d[1].state, "device");
        assert_eq!(d[3].state, "no permissions (missing udev rules?)");
        assert!(parse_devices("List of devices attached\n\n").is_empty());
    }

    #[test]
    fn parses_mdns() {
        let s = "List of discovered mdns services\n\
            adb-4A1B-xyz\t_adb-tls-pairing._tcp\t192.168.1.5:40001\n\
            adb-4A1B-xyz\t_adb-tls-connect._tcp\t192.168.1.5:37123\n\
            adb-9999-abc  _adb-tls-connect._tcp.  [fe80::1]:41000\n\
            broken\t_adb-tls-connect._tcp\tnot-an-addr\n";
        let m = parse_mdns(s);
        assert_eq!(
            m,
            vec![
                MdnsService {
                    name: "adb-4A1B-xyz".into(),
                    addr: "192.168.1.5:37123".parse().unwrap()
                },
                MdnsService {
                    name: "adb-9999-abc".into(),
                    addr: "[fe80::1]:41000".parse().unwrap()
                },
            ]
        );
        assert!(parse_mdns("List of discovered mdns services\n").is_empty());
        assert!(mdns_unavailable("ERROR: mdns daemon unavailable").is_some());
        assert!(mdns_unavailable("mdns daemon version [Openscreen discovery 0.0.0]").is_none());
    }

    #[test]
    fn classifies_connect() {
        assert_eq!(
            classify_connect("connected to 192.168.1.5:37123\n"),
            Connect::Connected
        );
        assert_eq!(
            classify_connect("already connected to 192.168.1.5:37123"),
            Connect::Connected
        );
        assert_eq!(
            classify_connect("failed to connect to '100.64.1.2:37123': Connection refused"),
            Connect::Refused
        );
        assert_eq!(
            classify_connect("failed to authenticate to 192.168.1.5:37123"),
            Connect::NotPaired
        );
        assert_eq!(
            classify_connect("failed to connect to 192.168.1.5:37123: unauthorized"),
            Connect::NotPaired
        );
        assert_eq!(
            classify_connect("cannot connect to 10.0.0.2:5555: Connection timed out"),
            Connect::Unreachable
        );
        assert_eq!(
            classify_connect("failed to connect to '10.0.0.2:5555': No route to host"),
            Connect::Unreachable
        );
        assert_eq!(
            classify_connect("something new"),
            Connect::Other("something new".into())
        );
    }

    #[test]
    fn candidate_order() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let svc = |n: &str, s: &str| MdnsService {
            name: n.into(),
            addr: a(s),
        };
        let ts: Ipv4Addr = "100.101.1.2".parse().unwrap();
        let rem = Remembered {
            addr: a("192.168.1.5:37123"),
            mdns_name: Some("adb-mine".into()),
        };
        // Nothing known: nothing to try.
        assert!(candidates(&[], None, Some(ts)).is_empty());
        // Away from the LAN: last address, then Tailscale with its port.
        let c = candidates(&[], Some(&rem), Some(ts));
        assert_eq!(
            c.iter().map(|c| (c.addr, c.source)).collect::<Vec<_>>(),
            vec![
                (a("192.168.1.5:37123"), Source::Remembered),
                (a("100.101.1.2:37123"), Source::Tailscale)
            ]
        );
        // mDNS: the remembered phone first, fresh port for Tailscale, no duplicate.
        let m = [
            svc("adb-other", "192.168.1.9:40000"),
            svc("adb-mine", "192.168.1.5:41111"),
        ];
        let c = candidates(&m, Some(&rem), Some(ts));
        assert_eq!(
            c.iter().map(|c| c.addr).collect::<Vec<_>>(),
            vec![
                a("192.168.1.5:41111"),
                a("192.168.1.9:40000"),
                a("192.168.1.5:37123"),
                a("100.101.1.2:41111")
            ]
        );
        assert_eq!(c[0].name.as_deref(), Some("adb-mine"));
        let same = Remembered {
            addr: a("192.168.1.5:41111"),
            mdns_name: None,
        };
        assert_eq!(candidates(&m[1..], Some(&same), None).len(), 1);
    }

    #[test]
    fn error_messages() {
        let e = ScreenError::NotFound {
            tried: vec!["100.101.1.2:37123 (Tailscale): port closed".into()],
            mdns_note: None,
            tailscale_no_port: None,
        };
        let s = e.to_string();
        assert!(s.starts_with("phone not found: wireless debugging must be on"));
        assert!(s.ends_with("tried 100.101.1.2:37123 (Tailscale): port closed"));
        assert!(
            ScreenError::NotFound {
                tried: vec![],
                mdns_note: None,
                tailscale_no_port: None,
            }
            .to_string()
            .contains("no address to try")
        );
        // Tailscale IP known, no port: said plainly, not "no Tailscale IP".
        let s = ScreenError::NotFound {
            tried: vec![],
            mdns_note: None,
            tailscale_no_port: Some(Ipv4Addr::new(100, 71, 72, 62)),
        }
        .to_string();
        assert!(s.contains(
            "reachable via Tailscale (100.71.72.62) but its wireless debugging port is unknown"
        ));
        assert!(!s.contains("no address to try"));
        let s = ScreenError::NoRoute {
            adb: "phone not found".into(),
            shizuku: "phone app v7 predates screen sessions (v8): update the app".into(),
        }
        .to_string();
        assert!(s.contains("Via the app (Shizuku): phone app v7 predates"), "{s}");
        assert!(s.ends_with("Via wireless debugging: phone not found"), "{s}");
        assert!(
            ScreenError::NotPaired {
                addr: "1.2.3.4:5".into()
            }
            .to_string()
            .contains("adb pair")
        );
        let lines: Vec<String> = [
            "INFO: x",
            "",
            "ERROR: Could not find any ADB device",
            "ERROR: Server connection failed",
        ]
        .map(Into::into)
        .to_vec();
        assert_eq!(
            tail_lines(&lines, 2),
            "ERROR: Could not find any ADB device | ERROR: Server connection failed"
        );
        let e = ScreenError::Scrcpy {
            code: Some(1),
            tail: tail_lines(&lines, 2),
        };
        assert_eq!(
            e.to_string(),
            "scrcpy failed (exit 1): ERROR: Could not find any ADB device | ERROR: Server connection failed"
        );
        assert!(
            ScreenError::Scrcpy {
                code: Some(2),
                tail: String::new()
            }
            .to_string()
            .contains("dropped")
        );
    }
}
