//! Desktop notifications for faults in the daemon's status, repeated for as long as a fault lasts.

use crate::daemon::{KdeState, Mode, PHONE_AWAY, Status};
use crate::phone::Problem;
use crate::update::UpdateState;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, info, warn};

const REPEAT: Duration = Duration::from_secs(15 * 60);
const TICK: Duration = Duration::from_secs(10);
/// Longer than the server's default: these are for noticing, not a reply to a click.
const SHOW_FOR: Duration = Duration::from_secs(30);
/// Links come up one after another after a resume or network change.
const LINK_GRACE: Duration = Duration::from_secs(2 * 60);
/// The watchdog needs two probes (2 min apart) and a restart to fix it by itself.
const WATCHDOG_GRACE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq)]
struct Fault {
    /// Repeats and grace are counted per key, the body may change.
    key: &'static str,
    grace: Duration,
    title: &'static str,
    body: String,
}

/// Only what Rutger can act on: a phone out of reach, Wi-Fi switched off or a paused daemon is no fault.
fn faults(s: &Status) -> Vec<Fault> {
    let mut out = Vec::new();
    let mut add = |key, grace, title, body: String| {
        out.push(Fault {
            key,
            grace,
            title,
            body,
        })
    };
    if s.mode == Mode::Selftest {
        return out;
    }
    let offline = matches!(s.mode, Mode::Offline | Mode::Activating | Mode::Cooldown);
    if let Some(u) = &s.update
        && u.state == UpdateState::Failed
        && !offline
    {
        add(
            "update",
            Duration::ZERO,
            "workstation-connect update failed",
            format!(
                "{} → {}, retried every {} min. journalctl --user -u {}",
                u.installed,
                u.latest,
                crate::update::FAILED_BACKOFF.as_secs() / 60,
                crate::update::listen::RUN_UNIT
            ),
        );
    }
    if let Some(b) = &s.kde_build
        && b != crate::kdebuild::REBUILDING
    {
        add(
            "kde-build",
            Duration::ZERO,
            "KDE Connect build outdated",
            format!("{b}. Run in a terminal: workstation-connect kdeconnect build"),
        );
    }
    if s.paused {
        return out;
    }
    if let Some(e) = &s.wifi_error {
        add("wifi", LINK_GRACE, "Auto hotspot can't work", e.clone());
    } else if s.hotspot_saved == Some(false) {
        add(
            "hotspot-unsaved",
            Duration::ZERO,
            "Auto hotspot can't work",
            "The phone's hotspot isn't saved on this laptop: connect to it once by hand.".into(),
        );
    } else if let Some(e) = s
        .error
        .as_ref()
        .filter(|e| *e != PHONE_AWAY && !e.ends_with(crate::net::NO_DEVICE))
    {
        add(
            "error",
            Duration::ZERO,
            "workstation-connect error",
            e.clone(),
        );
    }
    match s.phone.problem {
        Some(Problem::NotPaired) => add(
            "not-paired",
            LINK_GRACE,
            "Phone not paired over Bluetooth",
            "No auto hotspot. Pair it in the Bluetooth menu.".into(),
        ),
        Some(Problem::ServiceMissing) => add(
            "service-missing",
            LINK_GRACE,
            "workstation-connect app doesn't answer",
            "Phone in reach, but no auto hotspot. App running? Bluetooth permission?".into(),
        ),
        None => {}
    }
    match s.kde_health.state {
        KdeState::Hung => add(
            "kde-hung",
            WATCHDOG_GRACE,
            "KDE Connect hangs",
            match &s.kde_health.restart_error {
                Some(e) => format!("Restart failed: {e}"),
                None => "Restarting it doesn't help.".into(),
            },
        ),
        KdeState::NoProviders => add(
            "kde-no-providers",
            WATCHDOG_GRACE,
            "KDE Connect is off",
            "No link provider on, and turning them on again fails.".into(),
        ),
        _ if s.kde_connected == Some(false) && s.phone.connected && s.mode != Mode::Activating => {
            add(
                "kde-disconnected",
                LINK_GRACE,
                "KDE Connect not connected",
                if s.tailscale.phone_paused {
                    crate::tailscale::PAUSED_MSG.into()
                } else {
                    "Phone in reach, but no notifications, clipboard or files.".into()
                },
            )
        }
        _ => {}
    }
    out
}

#[derive(Default)]
struct Reminder {
    since: HashMap<&'static str, Instant>,
    /// Kept when a fault clears: a hotspot that fails every minute clears its error in between.
    shown: HashMap<&'static str, Instant>,
}

impl Reminder {
    fn due(&mut self, faults: Vec<Fault>, now: Instant) -> Vec<Fault> {
        self.since.retain(|key, _| {
            let lasts = faults.iter().any(|f| f.key == *key);
            if !lasts {
                debug!(key, "fault cleared");
            }
            lasts
        });
        faults
            .into_iter()
            .filter(|f| {
                let since = *self.since.entry(f.key).or_insert_with(|| {
                    debug!(key = f.key, body = %f.body, "fault seen");
                    now
                });
                now - since >= f.grace && self.shown.get(f.key).is_none_or(|t| now - *t >= REPEAT)
            })
            .collect()
    }

    fn shown(&mut self, key: &'static str, now: Instant) {
        self.shown.insert(key, now);
    }
}

/// The daemon also runs before and without a desktop session.
async fn server_running(bus: &zbus::Connection) -> Result<bool> {
    let dbus = zbus::fdo::DBusProxy::new(bus).await.context("dbus proxy")?;
    let name = zbus::names::BusName::try_from("org.freedesktop.Notifications")?;
    dbus.name_has_owner(name).await.context("NameHasOwner")
}

/// Daemon task. Faults without a notification server stay due until there is one.
pub async fn watch(status: watch::Receiver<Status>) {
    let bus = match zbus::Connection::session().await {
        Ok(b) => b,
        Err(e) => return warn!("no fault notifications: session bus: {e}"),
    };
    let mut reminder = Reminder::default();
    let mut waiting = false;
    loop {
        tokio::time::sleep(TICK).await;
        let current = faults(&status.borrow());
        let due = reminder.due(current, Instant::now());
        if due.is_empty() {
            continue;
        }
        let running = match server_running(&bus).await {
            Ok(r) => r,
            Err(e) => {
                debug!("notification server: {e:#}");
                false
            }
        };
        if !running {
            if !waiting {
                info!(
                    faults = due.len(),
                    "no notification server, faults shown once it runs"
                );
            }
            waiting = true;
            continue;
        }
        waiting = false;
        for f in due {
            info!(key = f.key, body = %f.body, "fault notification: {}", f.title);
            crate::actions::notify(f.title, &f.body, Some(SHOW_FOR)).await;
            reminder.shown(f.key, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::Update;

    fn keys(s: &Status) -> Vec<&'static str> {
        faults(s).iter().map(|f| f.key).collect()
    }

    fn fault(grace: u64) -> Vec<Fault> {
        vec![Fault {
            key: "x",
            grace: Duration::from_secs(grace),
            title: "t",
            body: "b".into(),
        }]
    }

    #[test]
    fn healthy_or_phone_away_is_no_fault() {
        let mut s = Status::new();
        assert!(faults(&s).is_empty());
        s.mode = Mode::Offline;
        s.error = Some(PHONE_AWAY.into());
        assert!(faults(&s).is_empty());
        s.kde_connected = Some(false);
        assert!(faults(&s).is_empty());
    }

    #[test]
    fn broken_hotspot_is_one_fault_also_online() {
        let mut s = Status::new();
        s.hotspot_saved = Some(false);
        assert_eq!(keys(&s), ["hotspot-unsaved"]);
        s.wifi_error = Some("iwd isn't running".into());
        s.error = Some("offline: iwd isn't running".into());
        assert_eq!(keys(&s), ["wifi"]);
        s.paused = true;
        assert!(faults(&s).is_empty());
    }

    #[test]
    fn wifi_switched_off_is_no_fault() {
        let mut s = Status::new();
        s.mode = Mode::Offline;
        s.error = Some(format!("offline: {}", crate::net::NO_DEVICE));
        assert!(faults(&s).is_empty());
    }

    #[test]
    fn pause_hides_all_but_builds() {
        let mut s = Status::new();
        s.error = Some("phone gave no hotspot".into());
        s.phone.problem = Some(Problem::NotPaired);
        s.kde_health.state = KdeState::Hung;
        s.kde_build = Some("needs rebuild".into());
        assert_eq!(keys(&s), ["kde-build", "error", "not-paired", "kde-hung"]);
        s.paused = true;
        assert_eq!(keys(&s), ["kde-build"]);
        s.kde_build = Some(crate::kdebuild::REBUILDING.into());
        assert!(faults(&s).is_empty());
        s.paused = false;
        s.mode = Mode::Selftest;
        assert!(faults(&s).is_empty());
    }

    #[test]
    fn kde_disconnected_needs_the_phone_near() {
        let mut s = Status::new();
        s.kde_connected = Some(false);
        s.phone.connected = true;
        assert_eq!(keys(&s), ["kde-disconnected"]);
        s.mode = Mode::Activating;
        assert!(faults(&s).is_empty());
        s.mode = Mode::Idle;
        s.kde_connected = None;
        assert!(faults(&s).is_empty());
    }

    #[test]
    fn failed_update_waits_for_internet() {
        let mut s = Status::new();
        s.update = Some(Update {
            installed: "v1".into(),
            latest: "v2".into(),
            state: UpdateState::Failed,
        });
        assert_eq!(keys(&s), ["update"]);
        s.mode = Mode::Offline;
        assert!(faults(&s).is_empty());
        s.mode = Mode::Idle;
        s.update.as_mut().unwrap().state = UpdateState::Updating;
        assert!(faults(&s).is_empty());
    }

    #[test]
    fn repeats_while_it_lasts() {
        let t = Instant::now();
        let mut r = Reminder::default();
        assert_eq!(r.due(fault(0), t).len(), 1);
        // Not shown (no server yet): still due
        assert_eq!(r.due(fault(0), t + TICK).len(), 1);
        r.shown("x", t);
        assert!(r.due(fault(0), t + REPEAT - TICK).is_empty());
        assert_eq!(r.due(fault(0), t + REPEAT).len(), 1);
    }

    #[test]
    fn a_flapping_fault_keeps_its_interval() {
        let t = Instant::now();
        let mut r = Reminder::default();
        r.due(fault(0), t);
        r.shown("x", t);
        r.due(vec![], t + TICK);
        assert!(r.due(fault(0), t + TICK * 2).is_empty());
        assert_eq!(r.due(fault(0), t + REPEAT).len(), 1);
    }

    #[test]
    fn grace_restarts_when_it_clears() {
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut r = Reminder::default();
        assert!(r.due(fault(60), t).is_empty());
        assert!(r.due(vec![], t + s(50)).is_empty());
        assert!(r.due(fault(60), t + s(55)).is_empty());
        assert!(r.due(fault(60), t + s(100)).is_empty());
        assert_eq!(r.due(fault(60), t + s(115)).len(), 1);
    }
}
