//! CLI client for the daemon socket, plus the waybar module.

use crate::config::Config;
use crate::daemon::{Mode, socket_path};
use crate::kde::{Kde, Phone};
use anyhow::{Context, Result};
use futures::{FutureExt, Stream, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::time::Instant;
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
/// One change comes as several signals.
const KDE_SETTLE: Duration = Duration::from_millis(300);
/// KDE Connect links up later than Bluetooth and drops briefly on a network change.
const KDE_GRACE: Duration = Duration::from_secs(30);

type KdeSession = (Kde, Box<dyn Stream<Item = ()> + Send + Unpin>);

async fn kde_session(session: &mut Option<KdeSession>) -> Result<&mut KdeSession> {
    if session.is_none() {
        let kde = Kde::connect().await?;
        let changes = Box::new(kde.phone_changes().await?);
        *session = Some((kde, changes));
    }
    Ok(session.as_mut().expect("set above"))
}

async fn wait_for_change(changes: &mut (impl Stream<Item = ()> + Unpin)) {
    match tokio::time::timeout(KDE_REFRESH, changes.next()).await {
        Ok(Some(())) => {
            tokio::time::sleep(KDE_SETTLE).await;
            while let Some(Some(())) = changes.next().now_or_never() {}
        }
        // Stream ended: the bus is gone, the next read fails and reconnects
        Ok(None) => tokio::time::sleep(KDE_RETRY).await,
        Err(_) => trace!("waybar: kde connect: fallback refresh"),
    }
}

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
            // Watched before reading, so a change during the read isn't missed
            let view = match kde_session(&mut session).await {
                Ok((kde, _)) => kde_view(kde, want.as_deref()).await,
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
                Some((_, changes)) => wait_for_change(changes).await,
                None => tokio::time::sleep(KDE_RETRY).await,
            }
        }
    });

    let mut last = Value::Null;
    let mut missing_since: Option<Instant> = None;
    let mut kde_down = false;
    loop {
        let daemon = daemon_rx.borrow_and_update().clone();
        let kde = kde_rx.borrow_and_update().clone();
        if kde_missing(daemon.as_ref(), &kde) {
            let since = *missing_since.get_or_insert_with(Instant::now);
            if !kde_down && since.elapsed() >= KDE_GRACE {
                kde_down = true;
                info!("waybar: phone on Bluetooth but KDE Connect not connected");
            }
        } else {
            missing_since = None;
            if std::mem::take(&mut kde_down) {
                info!("waybar: KDE Connect warning cleared");
            }
        }
        let out = format_waybar(daemon.as_ref(), &kde, kde_down);
        if out != last {
            if out["class"] != last["class"] {
                info!(class = %out["class"], "waybar: state shown");
            }
            println!("{out}");
            last = out;
        }
        tokio::select! {
            r = daemon_rx.changed() => r?,
            r = kde_rx.changed() => r?,
            _ = tokio::time::sleep_until(missing_since.unwrap_or_else(Instant::now) + KDE_GRACE),
                if missing_since.is_some() && !kde_down => {}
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

/// Phone in Bluetooth reach but without KDE Connect, while that should be up.
fn kde_missing(daemon: Option<&Value>, kde: &KdeView) -> bool {
    let expected = !matches!(
        daemon.and_then(mode_of),
        None | Some(Mode::Paused | Mode::Activating | Mode::Selftest)
    );
    let connected = match kde {
        KdeView::Unknown => return false,
        KdeView::Error(_) => false,
        KdeView::Phone(p) => p.reachable,
    };
    expected && !connected && daemon.is_some_and(|v| v["phone"]["connected"] == true)
}

/// `kde_down`: [`kde_missing`] for longer than [`KDE_GRACE`].
pub fn format_waybar(daemon: Option<&Value>, kde: &KdeView, kde_down: bool) -> Value {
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
    let problem = phone.and_then(|p| p["problem"].as_str());
    let ts_paused = daemon.is_some_and(|v| v["tailscale"]["phone_paused"] == true);
    let kde_hung = daemon.is_some_and(|v| v["kde_health"]["state"] == "hung");
    let wifi_error = daemon.and_then(|v| {
        let unsaved = v["hotspot_saved"] == false;
        v["wifi_error"]
            .as_str()
            .or(unsaved.then_some("the phone's hotspot isn't saved, connect to it once by hand"))
    });
    let warning = problem.is_some() || ts_paused || kde_down || kde_hung || wifi_error.is_some();
    if warning {
        text.push_str(" 󰀦");
    }
    let kde_no_providers = daemon.is_some_and(|v| v["kde_health"]["state"] == "no_providers");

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
    match problem {
        Some("not_paired") => {
            tip.push("phone not paired over Bluetooth: pair it in the Bluetooth menu".into())
        }
        Some("service_missing") => tip.push(
            "phone in reach but its workstation-connect service doesn't answer: \
             app running? Bluetooth permission?"
                .into(),
        ),
        Some(p) => tip.push(format!("bluetooth: {p}")),
        None => {}
    }
    if let Some(e) = wifi_error {
        tip.push(format!("auto hotspot can't work: {e}"));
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
    if kde_down {
        tip.push(
            "phone on Bluetooth but KDE Connect not connected: no notifications, clipboard or files"
                .into(),
        );
    }
    if ts_paused {
        tip.push(crate::tailscale::PAUSED_MSG.into());
    }
    if kde_hung {
        tip.push(format!(
            "kdeconnectd hung (not answering D-Bus): the daemon restarts it, \
             at most once per 10 min (systemctl --user restart {})",
            crate::kde::UNIT
        ));
    }
    if kde_no_providers {
        tip.push(
            "KDE Connect off: no link provider enabled while not paused; the daemon \
             re-enables lan + bluetooth (journalctl --user -u workstation-connect)"
                .into(),
        );
    }
    if let Some(e) = daemon.and_then(|v| v["kde_health"]["restart_error"].as_str()) {
        tip.push(format!("kdeconnectd restart failed: {e}"));
    }
    if let Some(b) = daemon.and_then(|v| v["kde_build"].as_str()) {
        tip.push(format!("kdeconnect build: {b}"));
    }
    if let Some(s) = daemon.and_then(|v| v["offline_secs"].as_u64()) {
        tip.push(format!("offline for {s}s"));
    }
    if let Some(e) = daemon.and_then(|v| v["error"].as_str()) {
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
    if warning {
        classes.push("warning");
    }
    if let Some(p) = problem {
        classes.push(match p {
            "not_paired" => "not-paired",
            _ => "service-missing",
        });
    }
    if wifi_error.is_some() {
        classes.push("wifi-error");
    }
    if ts_paused {
        classes.push("tailscale-paused");
    }
    if kde_down {
        classes.push("kde-disconnected");
    }
    if kde_hung {
        classes.push("kde-hung");
    }
    if kde_no_providers {
        classes.push("kde-no-providers");
    }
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
        let w = format_waybar(Some(&v), &KdeView::Unknown, false);
        assert_eq!(w["text"], "󰀂 󰂂 81%");
        assert_eq!(w["class"], "tethered");
    }

    #[test]
    fn flags_outdated() {
        let mut v = json!({"mode": "idle", "paused": false, "phone": {"connected": false, "state": null},
            "update": {"installed": "abc1234", "latest": "def5678"}});
        let w = format_waybar(Some(&v), &kde_phone(true), false);
        assert_eq!(w["text"], "󰄜 󰂉 55% 󰚰");
        assert_eq!(w["class"], json!(["idle", "outdated"]));
        assert!(w["tooltip"].as_str().unwrap().contains(
            "workstation-connect update: abc1234 → def5678 (workstation-connect update)"
        ));
        v["update"]["state"] = json!("updating");
        let w = format_waybar(Some(&v), &kde_phone(true), false);
        assert_eq!(w["text"], "󰄜 󰂉 55% 󰚰");
        assert_eq!(w["class"], json!(["idle", "outdated", "updating"]));
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("workstation-connect updating: abc1234 → def5678")
        );
        v["update"]["state"] = json!("failed");
        let w = format_waybar(Some(&v), &kde_phone(true), false);
        assert_eq!(w["class"], json!(["idle", "outdated", "update-failed"]));
        assert!(w["tooltip"].as_str().unwrap().contains("def5678 failed"));
        v["update"] = Value::Null;
        let w = format_waybar(Some(&v), &kde_phone(true), false);
        assert_eq!(w["text"], "󰄜 󰂉 55%");
        assert_eq!(w["class"], "idle");
        assert!(!w["tooltip"].as_str().unwrap().contains("update"));
    }

    #[test]
    fn flags_wifi_error() {
        let mut v = json!({"mode": "idle", "phone": {"connected": true}, "wifi_error": null});
        let ok = format_waybar(Some(&v), &KdeView::Unknown, false);
        assert_eq!(ok["class"], "idle");
        v["hotspot_saved"] = json!(false);
        let w = format_waybar(Some(&v), &KdeView::Unknown, false);
        assert!(w["tooltip"].as_str().unwrap().contains("isn't saved"));
        v["wifi_error"] = json!("iwd isn't running");
        let w = format_waybar(Some(&v), &KdeView::Unknown, false);
        assert_eq!(w["class"], json!(["idle", "warning", "wifi-error"]));
        assert!(w["text"].as_str().unwrap().contains("󰀦"));
        assert!(w["tooltip"].as_str().unwrap().contains("iwd isn't running"));
    }

    #[test]
    fn flags_kde_hung() {
        let mut v = json!({"mode": "idle", "paused": false,
            "phone": {"connected": false, "state": null},
            "kde_health": {"state": "hung", "last_restart": null, "restart_error": null}});
        let w = format_waybar(Some(&v), &KdeView::Error("timed out".into()), false);
        assert_eq!(w["text"], "󰥐 󰀦");
        assert_eq!(w["class"], json!(["nophone", "warning", "kde-hung"]));
        assert!(w["tooltip"].as_str().unwrap().contains("kdeconnectd hung"));
        v["kde_health"]["state"] = json!("ok");
        v["kde_health"]["restart_error"] = json!("systemctl: boom");
        let w = format_waybar(Some(&v), &kde_phone(true), false);
        assert_eq!(w["class"], "idle");
        assert_eq!(w["text"], "󰄜 󰂉 55%");
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("kdeconnectd restart failed: systemctl: boom")
        );
        // Daemons before the watchdog have no kde_health.
        v.as_object_mut().unwrap().remove("kde_health");
        assert_eq!(
            format_waybar(Some(&v), &kde_phone(true), false)["class"],
            "idle"
        );
    }

    #[test]
    fn flags_tailscale_paused() {
        let mut v = json!({"mode": "idle", "paused": false,
            "phone": {"connected": true, "state": {"battery": 55, "signal": 2, "shizuku": true}},
            "tailscale": {"laptop": "100.64.0.1", "phone": "100.64.0.2", "phone_paused": true}});
        let w = format_waybar(Some(&v), &kde_phone(false), false);
        assert_eq!(w["text"], "󰄜 󰁿 55% 󰀦");
        assert_eq!(w["class"], json!(["idle", "warning", "tailscale-paused"]));
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains(crate::tailscale::PAUSED_MSG)
        );
        v["tailscale"]["phone_paused"] = json!(false);
        let w = format_waybar(Some(&v), &kde_phone(false), false);
        assert_eq!(w["class"], "idle");
        assert!(!w["tooltip"].as_str().unwrap().contains("Tailscale"));
        // Daemons before v7 have no phone_paused.
        v["tailscale"]
            .as_object_mut()
            .unwrap()
            .remove("phone_paused");
        assert_eq!(
            format_waybar(Some(&v), &kde_phone(false), false)["class"],
            "idle"
        );
    }

    #[test]
    fn flags_kde_disconnected() {
        let v = json!({"mode": "idle", "paused": false,
            "phone": {"connected": true, "state": {"battery": 55, "signal": 2, "shizuku": true}}});
        let w = format_waybar(Some(&v), &kde_phone(false), true);
        assert_eq!(w["text"], "󰄜 󰁿 55% 󰀦");
        assert_eq!(w["class"], json!(["idle", "warning", "kde-disconnected"]));
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("KDE Connect not connected")
        );
    }

    #[test]
    fn kde_missing_only_when_expected() {
        let status = |mode: &str, bt: bool| json!({"mode": mode, "phone": {"connected": bt}});
        let idle = status("idle", true);
        assert!(kde_missing(Some(&idle), &kde_phone(false)));
        assert!(kde_missing(Some(&idle), &KdeView::Error("hung".into())));
        assert!(kde_missing(
            Some(&status("hotspot", true)),
            &kde_phone(false)
        ));
        assert!(!kde_missing(Some(&idle), &kde_phone(true)));
        assert!(!kde_missing(Some(&idle), &KdeView::Unknown));
        assert!(!kde_missing(
            Some(&status("idle", false)),
            &kde_phone(false)
        ));
        for mode in ["paused", "activating", "selftest"] {
            assert!(!kde_missing(Some(&status(mode, true)), &kde_phone(false)));
        }
        assert!(!kde_missing(None, &kde_phone(false)));
    }

    #[test]
    fn flags_kde_no_providers() {
        let v = json!({"mode": "idle", "paused": false,
            "phone": {"connected": false, "state": null},
            "kde_health": {"state": "no_providers", "last_restart": null, "restart_error": null}});
        let w = format_waybar(Some(&v), &kde_phone(false), false);
        assert_eq!(w["class"], json!(["nophone", "kde-no-providers"]));
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("no link provider enabled while not paused")
        );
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
    fn flags_service_missing() {
        let v = json!({"mode": "idle", "paused": false,
            "phone": {"connected": false, "state": null, "problem": "service_missing"}});
        let w = format_waybar(Some(&v), &kde_phone(true), false);
        assert_eq!(w["text"], "󰄜 󰂉 55% 󰀦");
        assert_eq!(w["class"], json!(["idle", "warning", "service-missing"]));
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("service doesn't answer")
        );
        let v = json!({"mode": "idle", "paused": false,
            "phone": {"connected": false, "state": null, "problem": "not_paired"}});
        let w = format_waybar(Some(&v), &kde_phone(true), false);
        assert_eq!(w["class"], json!(["idle", "warning", "not-paired"]));
        assert!(
            w["tooltip"]
                .as_str()
                .unwrap()
                .contains("pair it in the Bluetooth menu")
        );
    }

    #[test]
    fn falls_back_to_kde_connect() {
        let v =
            json!({"mode": "idle", "paused": false, "phone": {"connected": false, "state": null}});
        let w = format_waybar(Some(&v), &kde_phone(true), false);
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
        let w = format_waybar(None, &kde_phone(true), false);
        assert_eq!(w["class"], "down");
        assert_eq!(w["text"], "󰄜 󰂉 55%");
        assert_eq!(format_waybar(None, &kde_phone(false), false)["text"], "󰄜");
    }

    #[test]
    fn formats_no_phone() {
        let v =
            json!({"mode": "idle", "paused": false, "phone": {"connected": false, "state": null}});
        assert_eq!(
            format_waybar(Some(&v), &KdeView::Unknown, false)["class"],
            "nophone"
        );
        assert_eq!(
            format_waybar(Some(&v), &kde_phone(false), false)["class"],
            "nophone"
        );
    }
}
