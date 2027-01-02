//! CLI client for the daemon socket, plus the waybar module.

use std::io::Write;
use crate::config::Config;
use crate::daemon::{Mode, socket_path};
use crate::kde::{Kde, Phone, Watched};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tracing::{debug, info, trace, warn};

pub async fn request(cmd: &str) -> Result<String> {
    let t = std::time::Instant::now();
    // JSON requests may carry a whole report: log only their size.
    let what = if cmd.starts_with('{') { "json" } else { cmd };
    let mut s = UnixStream::connect(socket_path())
        .await
        .context("daemon not running (systemctl --user status workstation-connect)")?;
    s.write_all(format!("{cmd}\n").as_bytes()).await?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).await?;
    debug!(
        cmd = what,
        len = cmd.len(),
        answer_len = line.len(),
        elapsed_ms = t.elapsed().as_millis() as u64,
        "daemon request"
    );
    Ok(line.trim().to_string())
}

/// What the waybar module knows about KDE Connect.
#[derive(Debug, Clone, PartialEq)]
pub enum KdeView {
    Unknown,
    Error(String),
    Phone(Phone),
}

async fn kde_view(k: &Kde, want: Option<&str>) -> KdeView {
    let id = match k.find_phone(want).await {
        Ok(id) => id,
        Err(e) => return KdeView::Error(e.to_string()),
    };
    match k.phone(&id).await {
        Ok(p) => KdeView::Phone(p),
        Err(e) => KdeView::Error(e.to_string()),
    }
}

/// An update replaces the binary and restarts the daemon, which ends our watch. The bar keeps this
/// process (waybar never restarts a streaming module), so exec the new binary in place: same pid +
/// stdout, no bar/shell restart needed. Failure (binary gone, not replaced) is warned once.
fn reexec_if_updated(failed: &mut bool) {
    use std::os::unix::process::CommandExt;
    let Some(exe) = crate::update::replaced_exe() else {
        return;
    };
    if *failed {
        return;
    }
    info!(exe = %exe.display(), old = crate::update::COMMIT, "waybar: binary updated, re-executing");
    let e = std::process::Command::new(&exe).arg("waybar").exec();
    warn!(exe = %exe.display(), "waybar: re-exec after update failed, keeping old binary: {e}");
    *failed = true;
}

const KDE_RETRY: Duration = Duration::from_secs(5);
/// Fallback for a change kdeconnectd sent no signal for.
const KDE_REFRESH: Duration = Duration::from_secs(120);
/// Streams waybar JSON (return-type json) forever: daemon status (Bluetooth link/hotspot) merged with
/// KDE Connect (read again on its D-Bus signals). Survives daemon and kdeconnectd restarts.
pub async fn waybar() -> Result<()> {
    let (daemon_tx, mut daemon_rx) = watch::channel::<Option<Value>>(None);
    tokio::spawn(async move {
        let mut reexec_failed = false;
        loop {
            match UnixStream::connect(socket_path()).await {
                Ok(mut s) => match s.write_all(b"watch\n").await {
                    Ok(()) => {
                        debug!("waybar: watching the daemon");
                        let mut lines = BufReader::new(s).lines();
                        loop {
                            match lines.next_line().await {
                                Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
                                    Ok(v) => {
                                        trace!("waybar: daemon status");
                                        daemon_tx.send_replace(Some(v));
                                    }
                                    Err(e) => warn!("waybar: bad status line from daemon: {e}"),
                                },
                                Ok(None) => {
                                    debug!("waybar: daemon closed the watch");
                                    break;
                                }
                                Err(e) => {
                                    debug!("waybar: daemon watch: {e}");
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => debug!("waybar: watch request: {e}"),
                },
                // Daemon not running: the module says so; retried every 5 s.
                Err(e) => trace!("waybar: daemon socket: {e}"),
            }
            daemon_tx.send_replace(None);
            reexec_if_updated(&mut reexec_failed);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    let (kde_tx, mut kde_rx) = watch::channel(KdeView::Unknown);
    tokio::spawn(async move {
        let want = match Config::load() {
            Ok(c) => c.kdeconnect_device,
            Err(e) => {
                warn!("waybar: {e:#}: KDE Connect device from defaults");
                None
            }
        };
        let mut session = None;
        loop {
            let view = match Watched::get(&mut session).await {
                Ok(w) => kde_view(&w.kde, want.as_deref()).await,
                Err(e) => KdeView::Error(e.to_string()),
            };
            if matches!(view, KdeView::Error(_)) {
                session = None; // reconnect next time (bus or kdeconnectd restarted)
            }
            kde_tx.send_if_modified(|old| {
                if *old != view {
                    if let KdeView::Error(e) = &view {
                        debug!("waybar: kde connect: {e}");
                    }
                    *old = view;
                    true
                } else {
                    false
                }
            });
            match &mut session {
                Some(w) => w.changed(KDE_REFRESH).await,
                None => tokio::time::sleep(KDE_RETRY).await,
            }
        }
    });

    let mut last = Value::Null;
    loop {
        let daemon = daemon_rx.borrow_and_update().clone();
        let kde = kde_rx.borrow_and_update().clone();
        let out = format_waybar(daemon.as_ref(), &kde);
        if out != last {
            if out["class"] != last["class"] {
                info!(class = %out["class"], "waybar: state shown");
            }
            match writeln!(std::io::stdout(), "{out}") {
                Ok(()) => last = out,
                // The bar restarted or quit; it starts its own new one.
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                    debug!("waybar: bar gone, stopping");
                    return Ok(());
                }
                Err(e) => return Err(e).context("waybar: write to the bar"),
            }
        }
        tokio::select! {
            r = daemon_rx.changed() => r?,
            r = kde_rx.changed() => r?,
        }
    }
}

fn mode_of(v: &Value) -> Option<Mode> {
    serde_json::from_value(v.get("mode")?.clone()).ok()
}

/// Nerd Font battery icons, one per 10 %.
const BATTERY: [&str; 10] = ["󰁺", "󰁻", "󰁼", "󰁽", "󰁾", "󰁿", "󰂀", "󰂁", "󰂂", "󰁹"];
const BATTERY_CHARGING: [&str; 10] = ["󰢜", "󰂆", "󰂇", "󰂈", "󰢝", "󰂉", "󰢞", "󰂊", "󰂋", "󰂅"];

/// Icon for a battery %, picked like waybar does: `percent / 10`, 100 % clamps to the last.
fn battery_icon(percent: i64, charging: bool) -> &'static str {
    let icons = if charging {
        &BATTERY_CHARGING
    } else {
        &BATTERY
    };
    icons[(percent / 10).clamp(0, 9) as usize]
}

pub fn format_waybar(daemon: Option<&Value>, kde: &KdeView) -> Value {
    let mode = daemon.and_then(mode_of);
    let phone = daemon.map(|v| &v["phone"]);
    let bt = phone
        .and_then(|p| p["connected"].as_bool())
        .unwrap_or(false);
    let state = phone.map(|p| &p["state"]);
    let kp = match kde {
        KdeView::Phone(p) if p.reachable => Some(p),
        _ => None,
    };

    // Bluetooth state is freshest when connected; KDE Connect covers the rest of the time.
    let battery = state
        .filter(|_| bt)
        .and_then(|s| s["battery"].as_u64())
        .map(|b| b as i64)
        .or_else(|| kp.and_then(|p| p.battery).map(i64::from));

    let icon = match mode {
        None => "󰄜",
        Some(Mode::Hotspot) => "󰀂",
        Some(Mode::Activating | Mode::Selftest) => "󰑓",
        Some(Mode::Offline | Mode::Cooldown) => "󰖪",
        Some(Mode::Paused) => "󰏤",
        Some(Mode::Idle) if kp.is_some() || bt => "󰄜",
        Some(Mode::Idle) => "󰥐",
    };
    let mut text = icon.to_string();
    if let Some(b) = battery {
        // Only KDE Connect reports charging; the Bluetooth state frame has no flag for it.
        let charging = kp.is_some_and(|p| p.charging);
        text.push_str(&format!(" {} {b}%", battery_icon(b, charging)));
    }
    let update = daemon
        .map(|v| &v["update"])
        .filter(|u| u.is_object())
        .map(|u| {
            let f = |k: &str| u[k].as_str().unwrap_or("?").to_string();
            // Older daemons have no state: available.
            (f("installed"), f("latest"), f("state"))
        });
    if update.is_some() {
        text.push_str(" 󰚰");
    }
    let faults = crate::faults::of(daemon);
    if !faults.is_empty() {
        text.push_str(" 󰀦");
    }

    let mut tip = Vec::new();
    match mode {
        Some(m) => tip.push(format!(
            "mode: {}",
            serde_json::to_string(&m)
                .unwrap_or_default()
                .trim_matches('"')
        )),
        None => tip.push("workstation-connect daemon not running (auto hotspot off)".into()),
    }
    if daemon.is_some() {
        tip.push(if bt {
            "bluetooth: phone in reach".into()
        } else {
            "bluetooth: phone not in reach".into()
        });
    }
    for f in faults.iter().filter(|f| f.key != crate::faults::UPDATE) {
        tip.push(format!("{}: {}", f.title, f.body));
    }
    if bt && state.is_some_and(|s| s["shizuku"] == false) {
        tip.push("Shizuku not running on phone".into());
    }
    match kde {
        KdeView::Phone(p) if p.reachable => {
            let mut l = format!("KDE Connect: {} connected", p.name);
            if p.charging {
                l.push_str(", charging");
            }
            if let Some(n) = &p.network {
                l.push_str(&format!(", {n}"));
            }
            tip.push(l);
        }
        KdeView::Phone(p) => tip.push(format!("KDE Connect: {} not reachable", p.name)),
        KdeView::Error(e) => tip.push(format!("KDE Connect: {e}")),
        KdeView::Unknown => {}
    }
    // Not everything here is a fault (rebuilding, phone away); what a fault says isn't repeated.
    let unsaid = |s: &&str| !faults.iter().any(|f| f.body.contains(*s));
    if let Some(e) = daemon
        .and_then(|v| v["kde_health"]["restart_error"].as_str())
        .filter(unsaid)
    {
        tip.push(format!("kdeconnectd restart failed: {e}"));
    }
    if let Some(b) = daemon.and_then(|v| v["kde_build"].as_str()).filter(unsaid) {
        tip.push(format!("kdeconnect build: {b}"));
    }
    if let Some(s) = daemon.and_then(|v| v["offline_secs"].as_u64()) {
        tip.push(format!("offline for {s}s"));
    }
    if let Some(e) = daemon.and_then(|v| v["error"].as_str()).filter(unsaid) {
        tip.push(format!("error: {e}"));
    }
    if let Some((installed, latest, state)) = &update {
        tip.push(match state.as_str() {
            "updating" => format!(
                "workstation-connect updating: {installed} → {latest} (journalctl --user -u {})",
                crate::update::listen::RUN_UNIT
            ),
            "failed" => format!(
                "workstation-connect update {installed} → {latest} failed, auto retry within {} min \
                 (journalctl --user -u {}; menu: Update workstation-connect)",
                crate::update::FAILED_BACKOFF.as_secs() / 60,
                crate::update::listen::RUN_UNIT
            ),
            _ => format!("workstation-connect update: {installed} → {latest} (workstation-connect update)"),
        });
    }

    let class = match mode {
        None => "down",
        Some(Mode::Hotspot) => "tethered",
        Some(Mode::Activating | Mode::Selftest) => "activating",
        Some(Mode::Offline | Mode::Cooldown) => "offline",
        Some(Mode::Paused) => "paused",
        Some(Mode::Idle) if !bt && kp.is_none() => "nophone",
        Some(Mode::Idle) => "idle",
    };
    // Plain string unless flagged, so existing CSS keeps matching.
    let mut classes = vec![class];
    if let Some((_, _, state)) = &update {
        classes.push("outdated");
        match state.as_str() {
            "updating" => classes.push("updating"),
            "failed" => classes.push("update-failed"),
            _ => {}
        }
    }
    // The bar colours this one: sign and colour can't disagree.
    if !faults.is_empty() {
        classes.push("warning");
    }
    classes.extend(faults.iter().filter_map(|f| f.class.as_deref()));
    let class = match classes[..] {
        [c] => json!(c),
        _ => json!(classes),
    };
    json!({"text": text, "tooltip": tip.join("\n"), "class": class})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_hotspot() {
        let v = json!({"mode": "hotspot", "paused": false, "offline_secs": null, "error": null,
            "phone": {"connected": true, "state": {"shizuku": true, "hotspot": true,
            "wanted": true, "error": false, "battery": 81, "signal": 3}}});
        let w = format_waybar(Some(&v), &KdeView::Unknown);
        assert_eq!(w["text"], "󰀂 󰂂 81%");
        assert_eq!(w["class"], "tethered");
    }

    #[test]
    fn flags_outdated() {
        let mut v = json!({"mode": "idle", "paused": false, "phone": {"connected": false, "state": null},
            "update": {"installed": "abc1234", "latest": "def5678"}});
        let w = format_waybar(Some(&v), &kde_phone(true));
        assert_eq!(w["text"], "󰄜 󰂉 55% 󰚰");
        assert_eq!(w["class"], json!(["idle", "outdated"]));
        assert!(w["tooltip"].as_str().unwrap().contains(
            "workstation-connect update: abc1234 → def5678 (workstation-connect update)"
        ));
        v["update"]["state"] = json!("updating");
        let w = format_waybar(Some(&v), &kde_phone(true));
        assert_eq!(w["text"], "󰄜 󰂉 55% 󰚰");
        assert_eq!(w["class"], json!(["idle", "outdated", "updating"]));
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("workstation-connect updating: abc1234 → def5678")
        );
        v["update"]["state"] = json!("failed");
        let w = format_waybar(Some(&v), &kde_phone(true));
        assert_eq!(w["class"], json!(["idle", "outdated", "update-failed"]));
        assert!(w["tooltip"].as_str().unwrap().contains("def5678 failed"));
        v["update"] = Value::Null;
        let w = format_waybar(Some(&v), &kde_phone(true));
        assert_eq!(w["text"], "󰄜 󰂉 55%");
        assert_eq!(w["class"], "idle");
        assert!(!w["tooltip"].as_str().unwrap().contains("update"));
    }

    fn fault(key: &str, class: Option<&str>, body: &str) -> Value {
        json!({"key": key, "class": class, "title": "Title", "body": body})
    }

    #[test]
    fn every_fault_warns() {
        let mut v = json!({"mode": "idle", "phone": {"connected": true}, "faults": []});
        assert_eq!(format_waybar(Some(&v), &KdeView::Unknown)["class"], "idle");
        v["error"] = json!("phone gave no hotspot");
        v["faults"] = json!([
            fault("error", None, "phone gave no hotspot"),
            fault("kde-hung", Some("kde-hung"), "restarting it"),
        ]);
        let w = format_waybar(Some(&v), &KdeView::Unknown);
        assert_eq!(w["class"], json!(["idle", "warning", "kde-hung"]));
        assert_eq!(w["text"], "󰄜 󰀦");
        let tip = w["tooltip"].as_str().unwrap();
        assert!(tip.contains("Title: restarting it"), "{tip}");
        assert_eq!(tip.matches("phone gave no hotspot").count(), 1, "{tip}");
        // Daemon from before the list, until it's restarted.
        v.as_object_mut().unwrap().remove("faults");
        assert_eq!(format_waybar(Some(&v), &KdeView::Unknown)["class"], "idle");
    }

    #[test]
    fn what_is_no_fault_stays_in_the_tooltip() {
        let v = json!({"mode": "offline", "phone": {"connected": false}, "faults": [],
            "error": "phone not in reach", "kde_build": "rebuilding"});
        let w = format_waybar(Some(&v), &KdeView::Unknown);
        assert_eq!(w["class"], "offline");
        let tip = w["tooltip"].as_str().unwrap();
        assert!(tip.contains("error: phone not in reach"), "{tip}");
        assert!(tip.contains("kdeconnect build: rebuilding"), "{tip}");
    }

    fn kde_phone(reachable: bool) -> KdeView {
        KdeView::Phone(Phone {
            id: "x".into(),
            name: "Pixel 9".into(),
            reachable,
            battery: Some(55),
            charging: true,
            network: Some("5G".into()),
            signal: Some(2),
        })
    }

    #[test]
    fn falls_back_to_kde_connect() {
        let v =
            json!({"mode": "idle", "paused": false, "phone": {"connected": false, "state": null}});
        let w = format_waybar(Some(&v), &kde_phone(true));
        assert_eq!(w["text"], "󰄜 󰂉 55%");
        assert_eq!(w["class"], "idle");
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("Pixel 9 connected, charging, 5G")
        );
    }

    #[test]
    fn battery_icon_like_waybar() {
        assert_eq!(battery_icon(0, false), "󰁺");
        assert_eq!(battery_icon(9, false), "󰁺");
        assert_eq!(battery_icon(55, false), "󰁿");
        assert_eq!(battery_icon(99, false), "󰁹");
        assert_eq!(battery_icon(100, false), "󰁹");
        assert_eq!(battery_icon(100, true), "󰂅");
        assert_eq!(battery_icon(55, true), "󰂉");
        assert_eq!(battery_icon(45, true), "󰢝");
    }

    #[test]
    fn daemon_down_still_shows_kde() {
        let w = format_waybar(None, &kde_phone(true));
        assert_eq!(w["class"], "down");
        assert_eq!(w["text"], "󰄜 󰂉 55%");
        assert_eq!(format_waybar(None, &kde_phone(false))["text"], "󰄜");
    }

    #[test]
    fn formats_no_phone() {
        let v =
            json!({"mode": "idle", "paused": false, "phone": {"connected": false, "state": null}});
        assert_eq!(
            format_waybar(Some(&v), &KdeView::Unknown)["class"],
            "nophone"
        );
        assert_eq!(
            format_waybar(Some(&v), &kde_phone(false))["class"],
            "nophone"
        );
    }
}
