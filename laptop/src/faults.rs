//! The one list of faults: [`faults`] decides what's wrong from the daemon's status. [`watch`] puts it
//! in the status (bar and menu only render that), [`remind`] shows it as desktop notifications,
//! repeated for as long as a fault lasts.

use crate::daemon::{KdeState, Mode, PHONE_AWAY, Status};
use crate::phone::Problem;
use crate::update::UpdateState;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, info, warn};

const REPEAT: Duration = Duration::from_secs(15 * 60);
const TICK: Duration = Duration::from_secs(10);
/// Longer than the server's default: these are for noticing, not a reply to a click.
const SHOW_FOR: Duration = Duration::from_secs(30);
/// KDE Connect links up later than Bluetooth and drops briefly on a network change.
const KDE_SETTLE: Duration = Duration::from_secs(30);
/// Links come up one after another after a resume or network change.
const LINK_GRACE: Duration = Duration::from_secs(2 * 60);
/// The watchdog needs two probes (2 min apart) and a restart to fix it by itself.
const WATCHDOG_GRACE: Duration = Duration::from_secs(5 * 60);

/// Key of the failed update: bar and menu have their own update text.
pub const UPDATE: &str = "update";

/// A fault as bar and menu get it (status `faults`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fault {
    pub key: String,
    /// Extra bar class next to `warning`.
    pub class: Option<String>,
    pub title: String,
    pub body: String,
}

/// The faults in a daemon status line; none from a daemon without the list.
pub fn of(status: Option<&serde_json::Value>) -> Vec<Fault> {
    let Some(list) = status.and_then(|v| v.get("faults")) else {
        return Vec::new();
    };
    Vec::deserialize(list).unwrap_or_else(|e| {
        warn!("faults in the daemon's status: {e}");
        Vec::new()
    })
}

#[derive(Debug, Clone, PartialEq)]
struct Found {
    /// Repeats and waits are counted per key, the body may change.
    key: &'static str,
    class: Option<&'static str>,
    title: &'static str,
    body: String,
    /// In the status (bar, menu) once it lasts this long.
    settle: Duration,
    /// Notification once it lasts this long; None: never.
    notify: Option<Duration>,
}

impl Found {
    fn new(key: &'static str, title: &'static str, body: impl Into<String>) -> Self {
        Self {
            key,
            class: None,
            title,
            body: body.into(),
            settle: Duration::ZERO,
            notify: Some(Duration::ZERO),
        }
    }

    fn class(self, class: &'static str) -> Self {
        Self {
            class: Some(class),
            ..self
        }
    }

    fn settle(self, settle: Duration) -> Self {
        Self { settle, ..self }
    }

    fn notify(self, notify: impl Into<Option<Duration>>) -> Self {
        Self {
            notify: notify.into(),
            ..self
        }
    }

    fn fault(&self) -> Fault {
        Fault {
            key: self.key.into(),
            class: self.class.map(Into::into),
            title: self.title.into(),
            body: self.body.clone(),
        }
    }
}

/// Only what Rutger can act on: a phone out of reach, Wi-Fi switched off or a paused daemon is no fault.
fn faults(s: &Status) -> Vec<Found> {
    let mut out = Vec::new();
    if s.mode == Mode::Selftest {
        return out;
    }
    let offline = matches!(s.mode, Mode::Offline | Mode::Activating | Mode::Cooldown);
    if let Some(u) = &s.update
        && u.state == UpdateState::Failed
        && !offline
    {
        out.push(Found::new(
            UPDATE,
            "workstation-connect update failed",
            format!(
                "{} → {}, retried every {} min. journalctl --user -u {}",
                u.installed,
                u.latest,
                crate::update::FAILED_BACKOFF.as_secs() / 60,
                crate::update::listen::RUN_UNIT
            ),
        ));
    }
    if let Some(b) = &s.kde_build
        && b != crate::kdebuild::REBUILDING
    {
        out.push(Found::new(
            "kde-build",
            "KDE Connect build outdated",
            format!("{b}. Run in a terminal: workstation-connect kdeconnect build"),
        ));
    }
    if s.paused {
        return out;
    }
    if let Some(e) = &s.wifi_error {
        out.push(
            Found::new("wifi", "Auto hotspot can't work", e)
                .class("wifi-error")
                .notify(LINK_GRACE),
        );
    } else if s.hotspot_saved == Some(false) {
        out.push(
            Found::new(
                "hotspot-unsaved",
                "Auto hotspot can't work",
                "The phone's hotspot isn't saved on this laptop: connect to it once by hand.",
            )
            .class("wifi-error"),
        );
    } else if let Some(e) = s
        .error
        .as_ref()
        .filter(|e| *e != PHONE_AWAY && !e.ends_with(crate::net::NO_DEVICE))
    {
        out.push(Found::new("error", "workstation-connect error", e));
    }
    match s.phone.problem {
        Some(Problem::NotPaired) => out.push(
            Found::new(
                "not-paired",
                "Phone not paired over Bluetooth",
                "No auto hotspot. Pair it in the Bluetooth menu.",
            )
            .class("not-paired")
            .notify(LINK_GRACE),
        ),
        Some(Problem::ServiceMissing) => out.push(
            Found::new(
                "service-missing",
                "workstation-connect app doesn't answer",
                "Phone in reach, but no auto hotspot. App running? Bluetooth permission?",
            )
            .class("service-missing")
            .notify(LINK_GRACE),
        ),
        None => {}
    }
    let mut disconnected = false;
    match s.kde_health.state {
        KdeState::Hung => out.push(
            Found::new(
                "kde-hung",
                "KDE Connect hangs",
                match &s.kde_health.restart_error {
                    Some(e) => format!("Restart failed: {e}"),
                    None => "The daemon restarts it, at most once per 10 min.".into(),
                },
            )
            .class("kde-hung")
            .notify(WATCHDOG_GRACE),
        ),
        KdeState::NoProviders => out.push(
            Found::new(
                "kde-no-providers",
                "KDE Connect is off",
                "No link provider on, and turning them on again fails.",
            )
            .class("kde-no-providers")
            .settle(KDE_SETTLE)
            .notify(WATCHDOG_GRACE),
        ),
        _ => {
            disconnected =
                s.kde_connected == Some(false) && s.phone.connected && s.mode != Mode::Activating;
        }
    }
    let tailscale_paused = s.tailscale.phone_paused;
    if disconnected {
        out.push(
            Found::new(
                "kde-disconnected",
                "KDE Connect not connected",
                "Phone in reach, but no notifications, clipboard or files.",
            )
            .class("kde-disconnected")
            .settle(KDE_SETTLE)
            // One notification, the one with the cause.
            .notify((!tailscale_paused).then_some(LINK_GRACE)),
        );
    }
    if tailscale_paused {
        out.push(
            Found::new(
                "tailscale-paused",
                "Tailscale paused on the phone",
                crate::tailscale::PAUSED_MSG,
            )
            .class("tailscale-paused")
            // On the same network KDE Connect works without it.
            .notify(disconnected.then_some(LINK_GRACE)),
        );
    }
    out
}

/// Since when each current fault lasts.
#[derive(Default)]
struct Since(HashMap<&'static str, Instant>);

impl Since {
    /// Faults that are gone start over next time.
    fn update(&mut self, keys: &[&'static str], now: Instant) {
        self.0.retain(|key, _| keys.contains(key));
        for key in keys {
            self.0.entry(key).or_insert(now);
        }
    }

    fn at(&self, key: &str) -> Option<Instant> {
        self.0.get(key).copied()
    }
}

/// The settled faults, and when the next one settles.
fn settled(since: &mut Since, found: &[Found], now: Instant) -> (Vec<Fault>, Option<Instant>) {
    since.update(&found.iter().map(|f| f.key).collect::<Vec<_>>(), now);
    let at = |f: &Found| since.at(f.key).unwrap_or(now) + f.settle;
    let shown = found.iter().filter(|f| at(f) <= now);
    (
        shown.map(Found::fault).collect(),
        found.iter().map(at).filter(|t| *t > now).min(),
    )
}

/// Daemon task: keeps the list in the status current.
pub async fn watch(mut status: watch::Receiver<Status>, show: impl Fn(Vec<Fault>)) {
    let mut since = Since::default();
    let mut last = Vec::new();
    loop {
        // In its own statement: `show` writes the channel this borrows from.
        let found = faults(&status.borrow_and_update());
        let now = Instant::now();
        let (list, next) = settled(&mut since, &found, now);
        if list != last {
            let keys: Vec<_> = list.iter().map(|f| f.key.as_str()).collect();
            info!(?keys, "faults changed");
            show(list.clone());
            last = list;
        }
        tokio::select! {
            r = status.changed() => if r.is_err() {
                return debug!("fault list: status gone");
            },
            _ = tokio::time::sleep_until(next.unwrap_or(now)), if next.is_some() => {}
        }
    }
}

#[derive(Default)]
struct Reminder {
    since: Since,
    /// Kept when a fault clears: a hotspot that fails every minute clears its error in between.
    shown: HashMap<&'static str, Instant>,
}

impl Reminder {
    fn due(&mut self, found: Vec<Found>, now: Instant) -> Vec<Found> {
        let found: Vec<(Found, Duration)> = found
            .into_iter()
            .filter_map(|f| f.notify.map(|grace| (f, grace)))
            .collect();
        self.since
            .update(&found.iter().map(|(f, _)| f.key).collect::<Vec<_>>(), now);
        found
            .into_iter()
            .filter(|(f, grace)| {
                self.since.at(f.key).is_some_and(|t| now - t >= *grace)
                    && self.shown.get(f.key).is_none_or(|t| now - *t >= REPEAT)
            })
            .map(|(f, _)| f)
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
pub async fn remind(status: watch::Receiver<Status>) {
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

    fn fault(grace: u64) -> Vec<Found> {
        vec![Found::new("x", "t", "b").notify(Duration::from_secs(grace))]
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

    #[test]
    fn the_bar_waits_only_for_kde_connect() {
        let t = Instant::now();
        let mut since = Since::default();
        let mut s = Status::new();
        s.phone.connected = true;
        s.phone.problem = Some(Problem::NotPaired);
        s.kde_connected = Some(false);
        let keys = |l: &[Fault]| l.iter().map(|f| f.key.clone()).collect::<Vec<_>>();
        let (list, next) = settled(&mut since, &faults(&s), t);
        assert_eq!(keys(&list), ["not-paired"]);
        assert_eq!(next, Some(t + KDE_SETTLE));
        let (list, next) = settled(&mut since, &faults(&s), t + KDE_SETTLE);
        assert_eq!(keys(&list), ["not-paired", "kde-disconnected"]);
        assert_eq!(next, None);
    }

    #[test]
    fn paused_tailscale_notifies_only_without_kde_connect() {
        let notified = |s: &Status| -> Vec<_> {
            let found = faults(s).into_iter().filter(|f| f.notify.is_some());
            found.map(|f| f.key).collect()
        };
        let mut s = Status::new();
        s.phone.connected = true;
        s.kde_connected = Some(true);
        s.tailscale.phone_paused = true;
        assert_eq!(keys(&s), ["tailscale-paused"]);
        assert!(notified(&s).is_empty());
        s.kde_connected = Some(false);
        assert_eq!(keys(&s), ["kde-disconnected", "tailscale-paused"]);
        assert_eq!(notified(&s), ["tailscale-paused"]);
    }

    #[test]
    fn grace_counts_from_when_it_may_notify() {
        let t = Instant::now();
        let mut r = Reminder::default();
        let silent = || vec![Found::new("x", "t", "b").notify(None)];
        assert!(r.due(silent(), t).is_empty());
        let later = t + Duration::from_secs(300);
        assert!(r.due(fault(60), later).is_empty());
        assert_eq!(r.due(fault(60), later + Duration::from_secs(60)).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_status_follows_the_list() {
        let (tx, rx) = watch::channel(Status::new());
        let writer = tx.clone();
        tokio::spawn(watch(rx, move |l| writer.send_modify(|s| s.faults = l)));
        tx.send_modify(|s| {
            s.phone.connected = true;
            s.kde_connected = Some(false);
        });
        let mut seen = tx.subscribe();
        let start = Instant::now();
        seen.wait_for(|s| !s.faults.is_empty()).await.unwrap();
        assert_eq!(start.elapsed().as_secs(), KDE_SETTLE.as_secs());
        let line = serde_json::to_value(&*tx.borrow()).unwrap();
        assert_eq!(of(Some(&line)), tx.borrow().faults);
        tx.send_modify(|s| s.kde_connected = Some(true));
        seen.wait_for(|s| s.faults.is_empty()).await.unwrap();
    }
}
