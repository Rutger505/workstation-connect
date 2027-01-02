//! The daemon: watches the network, asks the phone for its hotspot when offline, joins it,
//! switches back to known Wi-Fi, turns everything off on sleep or pause.

use crate::config::Config;
use crate::kde::{DeviceInfo, Watched};
use crate::logic::{self, HotspotGate, OfflineTimer};
use crate::logs::{Reason, Uploader};
use crate::net::{self, Net, Wifi};
use crate::phone::{Link, LinkEvent, Phone};
use crate::proto::{self, Cmd};
use crate::selftest::{Res, Step};
use anyhow::{Context, Result, bail};
use futures::{StreamExt, pin_mut};
use serde::Serialize;
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{Instrument, debug, error, info, info_span, trace, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Internet without the phone.
    Idle,
    /// No internet, counting down (or no phone in reach).
    Offline,
    /// Asked the phone, joining its hotspot.
    Activating,
    /// On the phone's hotspot.
    Hotspot,
    /// Failed; waiting before trying again.
    Cooldown,
    Paused,
    /// `workstation-connect selftest` holds the network (hotspot test); auto logic waits.
    Selftest,
}

/// Status error for the one failure nobody can do anything about.
pub const PHONE_AWAY: &str = "phone not in reach over Bluetooth";

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// Running daemon's version (may differ from the installed CLI until restarted).
    pub version: &'static str,
    /// Running daemon's full build commit ("unknown" without git).
    pub commit: &'static str,
    pub mode: Mode,
    pub paused: bool,
    pub phone: Link,
    pub offline_secs: Option<u64>,
    pub error: Option<String>,
    /// What's wrong right now (`faults.rs`): bar and menu show exactly this.
    pub faults: Vec<crate::faults::Fault>,
    /// iwd can't be used, so the hotspot can't be joined (laptop only).
    pub wifi_error: Option<String>,
    /// iwd has the phone's hotspot saved (laptop only; None: not checked yet).
    pub hotspot_saved: Option<bool>,
    /// Only when the installed workstation-connect is behind GitHub main.
    pub update: Option<crate::update::Update>,
    /// Last finished update check (None: none yet, or the build commit is unknown).
    pub update_check: Option<crate::update::Check>,
    /// kdeconnectd watchdog.
    pub kde_health: KdeHealth,
    /// Our kdeconnect build needs a rebuild / is rebuilding (None: current or unknown).
    pub kde_build: Option<String>,
    /// Phone connected in KDE Connect (None: not known yet, or no graphical session).
    pub kde_connected: Option<bool>,
    pub tailscale: TailscaleStatus,
}

impl Status {
    pub fn new() -> Self {
        Self {
            version: crate::update::VERSION,
            commit: crate::update::COMMIT,
            mode: Mode::Idle,
            paused: false,
            phone: Link::default(),
            offline_secs: None,
            error: None,
            faults: Vec::new(),
            wifi_error: None,
            hotspot_saved: None,
            update: None,
            update_check: None,
            kde_health: KdeHealth {
                state: KdeState::Unknown,
                last_restart: None,
                restart_error: None,
            },
            kde_build: None,
            kde_connected: None,
            tailscale: TailscaleStatus::default(),
        }
    }
}

/// KDE Connect over Tailscale (`tailscale_watch`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TailscaleStatus {
    /// Laptop's own `tailscale0` IPv4.
    pub laptop: Option<Ipv4Addr>,
    /// Phone's Tailscale IPv4 (last reported, kept across restarts), in kdeconnectd's custom devices.
    pub phone: Option<Ipv4Addr>,
    /// Phone connected over Bluetooth reports its Tailscale app paused (v7 flag 32, e.g. Extreme
    /// Battery Saver): `phone` is stale, KDE Connect over Tailscale can't work. False while the
    /// link is down (unknown).
    pub phone_paused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KdeState {
    /// No probe yet.
    Unknown,
    Ok,
    /// Not on the bus (D-Bus activation starts it on first use).
    NotRunning,
    /// On the bus but not answering; restarted after 2 probes in a row.
    Hung,
    /// Answers, not paused, but no link provider on besides loopback (KDE Connect can't reach
    /// the phone): the watchdog re-enables them; stays while that fails.
    NoProviders,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KdeHealth {
    pub state: KdeState,
    /// Last restart by the watchdog, unix seconds.
    pub last_restart: Option<u64>,
    /// Why the last restart failed (cleared by the next successful one).
    pub restart_error: Option<String>,
}

struct Ctx {
    cfg: Config,
    net: Net,
    /// Only a laptop ever asks the phone: a desktop is wired.
    laptop: bool,
    phone: Phone,
    status: watch::Sender<Status>,
    paused: watch::Sender<bool>,
    /// Selftest's hotspot test runs: auto logic waits, running flows abort.
    hold: watch::Sender<bool>,
    /// Bumped on pause and sleep: running flows see the change and bail out without side effects.
    epoch: AtomicU64,
    /// Bumped on every resume from suspend: offline timer and cooldown start over.
    resumes: watch::Sender<u64>,
    uploader: Uploader,
    /// Bumped on every report of the update listener.
    update_reports: watch::Sender<u64>,
    /// A KDE Connect call timed out or the graphical session came up: kdeconnectd watchdog probes
    /// early.
    kde_poke: tokio::sync::Notify,
    /// Phone's KDE Connect device has a LAN link (None: unknown), from `kde_watch`.
    kde_lan: watch::Sender<Option<bool>>,
    /// Network changed or kdeconnectd restarted: `tailscale_watch` re-checks now.
    tailscale_poke: tokio::sync::Notify,
}

impl Ctx {
    fn set(&self, f: impl FnOnce(&mut Status)) {
        let mut mode_change = None;
        self.status.send_if_modified(|s| {
            let before = serde_json::to_string(s).ok();
            let mode = s.mode;
            f(s);
            if s.mode != mode {
                mode_change = Some((mode, s.mode));
            }
            before != serde_json::to_string(s).ok()
        });
        // Logged outside the closure: it runs under the channel's lock.
        if let Some((from, to)) = mode_change {
            info!(?from, ?to, "mode changed");
        }
    }

    fn mode(&self, mode: Mode) {
        self.set(|s| s.mode = mode);
    }

    fn error(&self, e: impl std::fmt::Display) {
        let msg = e.to_string();
        warn!("{msg}");
        self.set(|s| s.error = Some(msg));
    }

    /// Like [`Ctx::error`] for loops that hit the same error every second: warns only when the
    /// status error changes.
    fn error_once(&self, e: impl std::fmt::Display) {
        let msg = e.to_string();
        if self.status.borrow().error.as_deref() == Some(msg.as_str()) {
            trace!("{msg} (again)");
        } else {
            warn!("{msg}");
        }
        self.set(|s| s.error = Some(msg));
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    fn abort_running(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Already on the phone's hotspot.
    fn on_hotspot(&self, wifi: &Wifi) -> bool {
        wifi.is_on(&self.cfg.hotspot_connection)
    }

    fn on_phone(&self) -> bool {
        matches!(self.status.borrow().mode, Mode::Activating | Mode::Hotspot)
    }
}

/// Raised when a pause/sleep/selftest happened mid-flow.
#[derive(Debug)]
struct Aborted;
impl std::fmt::Display for Aborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("aborted by pause/sleep/selftest")
    }
}
impl std::error::Error for Aborted {}

fn check(ctx: &Ctx, epoch: u64) -> Result<()> {
    if ctx.epoch() != epoch || *ctx.paused.borrow() || *ctx.hold.borrow() {
        bail!(Aborted);
    }
    Ok(())
}

pub async fn run(cfg: Config, log_filter: &str) -> Result<()> {
    info!(
        version = crate::update::VERSION,
        phone = %cfg.phone,
        hotspot = %cfg.hotspot_connection,
        offline_secs = cfg.offline_secs,
        ignore_ssids = cfg.ignore_ssids.len(),
        kdeconnect_device = cfg.kdeconnect_device.is_some(),
        auto_update = cfg.auto_update,
        log = log_filter,
        "workstation-connect daemon starting"
    );
    for key in cfg.obsolete_keys() {
        warn!("config: `{key}` is obsolete (Bluetooth tethering is gone), ignored: remove it");
    }
    let mut idle_mem = IdleMemory::default();
    let addr = cfg
        .phone
        .parse()
        .with_context(|| format!("phone address {:?}", cfg.phone))?;
    let phone = Phone::spawn(addr);
    let (status, _) = watch::channel(Status::new());
    let ctx = Arc::new(Ctx {
        cfg,
        net: Net::new().await?,
        laptop: net::is_laptop(),
        phone,
        status,
        paused: watch::channel(false).0,
        hold: watch::channel(false).0,
        epoch: AtomicU64::new(0),
        resumes: watch::channel(0).0,
        uploader: Uploader::spawn(),
        update_reports: watch::channel(0).0,
        kde_poke: tokio::sync::Notify::new(),
        kde_lan: watch::channel(None).0,
        tailscale_poke: tokio::sync::Notify::new(),
    });
    info!(
        "workstation-connect {} started",
        crate::update::VERSION_LONG
    );
    if !ctx.laptop {
        info!("no battery, so not a laptop: never asking the phone for its hotspot");
    }
    debug!(socket = %socket_path().display(), "tasks starting");
    ctx.uploader.trigger(Reason::Start);
    // Before the tasks: their first D-Bus call may start kdeconnectd, which reads it only then.
    kde_logging().await;

    // Mirror the phone link into the status.
    let c = ctx.clone();
    tokio::spawn(async move {
        let mut rx = c.phone.watch();
        loop {
            let link = *rx.borrow_and_update();
            c.set(|s| s.phone = link);
            if rx.changed().await.is_err() {
                error!("phone link task gone: status no longer follows the link");
                break;
            }
        }
    });
    // The listener's own first report may have come before our socket was up.
    tokio::spawn(poke_updates(Duration::ZERO));
    tokio::spawn(link_events(ctx.clone()));
    tokio::spawn(periodic_upload(ctx.clone()));
    tokio::spawn(kde_watch(ctx.clone()));
    tokio::spawn(crate::notif_trace::run());
    let c = ctx.clone();
    tokio::spawn(
        async move { crate::kdebuild::watch(|b| c.set(|s| s.kde_build = b)).await }
            .instrument(info_span!("kdeconnect_build")),
    );
    tokio::spawn(kde_watchdog(ctx.clone()).instrument(info_span!("kde_watchdog")));
    tokio::spawn(bt_adapter_watch(ctx.clone()).instrument(info_span!("bt_adapter")));
    tokio::spawn(reconnect_watch(ctx.clone()));
    tokio::spawn(sleep_guard(ctx.clone()));
    tokio::spawn(wifi_guard(ctx.clone()));
    tokio::spawn(tailscale_watch(ctx.clone()).instrument(info_span!("tailscale")));
    tokio::spawn(serve_socket(ctx.clone()));
    let c = ctx.clone();
    tokio::spawn(
        async move { crate::faults::watch(c.status.subscribe(), |l| c.set(|s| s.faults = l)).await }
            .instrument(info_span!("faults")),
    );
    tokio::spawn(crate::faults::remind(ctx.status.subscribe()).instrument(info_span!("faults")));

    loop {
        idle(&ctx, &mut idle_mem).await;
        let epoch = ctx.epoch();
        let result = match activate(&ctx, epoch).await {
            Ok(true) => {
                ctx.uploader.trigger(Reason::HotspotOk);
                on_phone(&ctx, epoch).await
            }
            Ok(false) => Ok(()),
            Err(e) => {
                if !e.is::<Aborted>() {
                    ctx.uploader.trigger(Reason::HotspotFail);
                }
                Err(e)
            }
        };
        match result {
            Ok(()) => {}
            Err(e) if e.is::<Aborted>() => info!("{e}"),
            Err(e) => {
                ctx.error(format!("{e:#}"));
                if let Err(e) = ctx.phone.send(Cmd::Off, Duration::from_secs(5)).await {
                    warn!("phone off after failure: {e:#}");
                }
                ctx.mode(Mode::Cooldown);
                let mut resumes = ctx.resumes.subscribe();
                tokio::select! {
                    _ = sleep(Duration::from_secs(60)) => debug!("cooldown over"),
                    _ = resumes.changed() => info!("resumed: cooldown over"),
                }
            }
        }
    }
}

/// Idle-loop state that outlives one `idle` call, so changes log once (not per offline spell).
#[derive(Default)]
struct IdleMemory {
    gate: HotspotGate,
    check_err: Option<String>,
    wifi_problem: Option<String>,
}

/// Logs when the Wi-Fi becomes unusable or usable again; iwd trouble also shows in the status.
fn note_wifi(ctx: &Ctx, wifi: &Wifi, mem: &mut IdleMemory) {
    let problem = wifi.problem();
    if problem == mem.wifi_problem {
        return;
    }
    let error = problem
        .clone()
        .filter(|_| matches!(wifi, Wifi::Unavailable(_)));
    match (&problem, &error) {
        (_, Some(e)) => warn!("auto hotspot can't work: {e}"),
        (Some(p), None) => info!("hotspot can't be joined: {p}"),
        (None, _) => info!("Wi-Fi usable again"),
    }
    ctx.set(|s| s.wifi_error = error);
    mem.wifi_problem = problem;
}

/// Re-checks that iwd has the hotspot saved; logs changes.
async fn check_hotspot_known(ctx: &Ctx, mem: &mut IdleMemory) {
    let ssid = ctx.cfg.hotspot_connection.as_str();
    let known = match ctx.net.is_known(ssid).await {
        Ok(known) => {
            mem.check_err = None;
            Some(known)
        }
        Err(e) => {
            let e = format!("{e:#}");
            if mem.check_err.as_ref() != Some(&e) {
                warn!("is the hotspot saved in iwd: {e}");
                mem.check_err = Some(e);
            }
            None
        }
    };
    debug!(ssid, known = ?known, "hotspot checked in iwd");
    if known.is_some() {
        ctx.set(|s| s.hotspot_saved = known);
    }
    match mem.gate.checked(known, Instant::now()) {
        Some(false) => warn!(
            "iwd has no saved network {ssid:?}: not asking the phone for its hotspot until it does \
             (connect to it once by hand, or fix `hotspot_connection` in the config)"
        ),
        Some(true) => info!("hotspot {ssid:?} is saved in iwd"),
        None => {}
    }
}

/// Why asking the phone can't help right now.
async fn hotspot_block(ctx: &Ctx, wifi: &Wifi, mem: &mut IdleMemory) -> Option<String> {
    let station = match wifi.station() {
        Some(s) => s,
        None => return wifi.problem(),
    };
    if let Some(iface) = net::preferred_over(&net::default_routes().await, &station.iface) {
        return Some(format!(
            "{iface} has no internet but goes before Wi-Fi: unplug it to use the hotspot"
        ));
    }
    if mem.gate.needs_check(Instant::now(), logic::HOTSPOT_RECHECK) {
        check_hotspot_known(ctx, mem).await;
    }
    mem.gate.blocked().then(|| {
        format!(
            "hotspot {:?} isn't saved in iwd (README setup)",
            ctx.cfg.hotspot_connection
        )
    })
}

/// Returns when the phone should take over (or we're already on it, e.g. after a daemon restart).
async fn idle(ctx: &Ctx, mem: &mut IdleMemory) {
    let mut timer = OfflineTimer::default();
    let threshold = Duration::from_secs(ctx.cfg.offline_secs);
    let mut resumes = ctx.resumes.subscribe();
    let mut exclude = vec![ctx.cfg.hotspot_connection.as_str()];
    exclude.extend(ctx.cfg.ignore_ssids.iter().map(String::as_str));
    // Last decision, so it's logged on change only (the loop runs every second).
    let mut was_trigger = false;
    loop {
        if *ctx.hold.borrow() {
            ctx.set(|s| {
                s.mode = Mode::Selftest;
                s.offline_secs = None;
            });
            debug!("auto logic on hold (selftest)");
            if let Err(e) = ctx.hold.subscribe().wait_for(|h| !h).await {
                warn!("hold channel: {e}");
            }
            timer.reset();
            was_trigger = false;
            continue;
        }
        if *ctx.paused.borrow() {
            ctx.set(|s| {
                s.mode = Mode::Paused;
                s.offline_secs = None;
            });
            debug!("auto logic paused");
            if let Err(e) = ctx.paused.subscribe().wait_for(|p| !p).await {
                warn!("pause channel: {e}");
            }
            timer.reset();
            was_trigger = false;
        }
        sleep(Duration::from_secs(1)).await;
        if *ctx.paused.borrow() || *ctx.hold.borrow() {
            continue;
        }
        if resumes.has_changed().unwrap_or(false) {
            resumes.mark_unchanged();
            debug!("resumed: offline timer reset");
            // Neither the scan nor the internet check says anything about where we woke up.
            timer.reset();
            ctx.net.recheck().await;
            was_trigger = false;
        }
        if !ctx.laptop {
            ctx.mode(Mode::Idle);
            continue;
        }
        let wifi = ctx.net.wifi().await;
        trace!(?wifi, "idle poll");
        note_wifi(ctx, &wifi, mem);
        if wifi.station().is_some()
            && mem
                .gate
                .needs_check(Instant::now(), logic::HOTSPOT_RECHECK_IDLE)
        {
            check_hotspot_known(ctx, mem).await;
        }
        if ctx.on_hotspot(&wifi) {
            info!("already on the phone: taking over");
            return;
        }
        let online = ctx.net.online().await;
        let connecting = wifi.connecting();
        let mut now = Instant::now();
        timer.update(online, connecting, now, threshold);
        // Nothing to scan with, or iwd is already joining one: the timer falls back to the threshold.
        if wifi.station().is_some() && !connecting && timer.needs_scan(now) {
            ctx.set(|s| s.mode = Mode::Offline);
            let known = match ctx.net.known_wifi(&exclude, net::ANY_SIGNAL).await {
                Ok(Some(ssid)) => {
                    info!("offline: known Wi-Fi {ssid:?} in range, giving iwd its chance");
                    Some(true)
                }
                Ok(None) => {
                    info!("offline: no known Wi-Fi in range, asking the phone now");
                    Some(false)
                }
                Err(e) => {
                    warn!(
                        "offline scan: {e:#} (waiting {}s for iwd instead)",
                        threshold.as_secs()
                    );
                    None
                }
            };
            now = Instant::now();
            timer.scanned(known, now);
        }
        let trigger = timer.update(online, connecting, now, threshold);
        let offline = timer.offline_for(now).map(|d| d.as_secs());
        ctx.set(|s| {
            s.mode = if online { Mode::Idle } else { Mode::Offline };
            s.offline_secs = offline;
            if online {
                s.error = None;
            }
        });
        if trigger != was_trigger {
            debug!(
                trigger,
                online,
                connecting,
                offline_secs = ?offline,
                threshold_secs = threshold.as_secs(),
                "offline decision: {}",
                if trigger { "ask the phone" } else { "wait" }
            );
            was_trigger = trigger;
        }
        if !trigger {
            continue;
        }
        if let Some(block) = hotspot_block(ctx, &wifi, mem).await {
            let msg = format!("offline: {block}");
            if ctx.status.borrow().error.as_deref() != Some(msg.as_str()) {
                info!("not asking the phone: {block}");
            }
            ctx.set(|s| s.error = Some(msg));
            continue;
        }
        let link = ctx.phone.link();
        match link.state {
            Some(st) if link.connected && st.shizuku => {
                debug!(battery = st.battery, "phone ready: activating");
                return;
            }
            Some(_) if link.connected => {
                ctx.error_once("phone: Shizuku not running (start it via wireless debugging)")
            }
            _ => {
                if ctx.status.borrow().error.as_deref() != Some(PHONE_AWAY) {
                    info!("offline, but {PHONE_AWAY}: waiting for the link");
                }
                ctx.set(|s| s.error = Some(PHONE_AWAY.into()))
            }
        }
    }
}

/// Returns false when a Wi-Fi with internet came up before the hotspot did.
async fn activate(ctx: &Ctx, epoch: u64) -> Result<bool> {
    let wifi = ctx.net.wifi().await;
    if ctx.on_hotspot(&wifi) {
        ctx.mode(Mode::Hotspot);
        return Ok(true);
    }
    ctx.set(|s| {
        s.mode = Mode::Activating;
        s.offline_secs = None;
        s.error = None;
    });
    match wifi.connected() {
        Some(n) => info!(
            "Wi-Fi {:?} has no internet: asking the phone, its hotspot replaces it",
            n.ssid
        ),
        None => info!("offline: asking the phone"),
    }
    ctx.phone.send(Cmd::On, Duration::from_secs(10)).await?;
    check(ctx, epoch)?;
    match try_hotspot(ctx, epoch, Duration::from_secs(45)).await? {
        Join::Hotspot => {}
        Join::OtherWifi => {
            info!("Wi-Fi with internet came up meanwhile: phone off");
            if let Err(e) = ctx.phone.send(Cmd::Off, Duration::from_secs(10)).await {
                warn!("phone off: {e:#}");
            }
            return Ok(false);
        }
        Join::Failed => {
            if ctx.phone.link().state.is_some_and(|s| s.error) {
                warn!("phone reports a failed hotspot command (see its app log)");
            }
            bail!("phone gave no hotspot");
        }
    }
    ctx.mode(Mode::Hotspot);
    info!("on the phone's hotspot");
    Ok(true)
}

enum Join {
    Hotspot,
    OtherWifi,
    Failed,
}

/// Waits (≤10 s) for the phone's hotspot flag, then joins, with a fresh scan between tries.
async fn try_hotspot(ctx: &Ctx, epoch: u64, within: Duration) -> Result<Join> {
    let hotspot = ctx.cfg.hotspot_connection.as_str();
    let start = Instant::now();
    let deadline = start + within;
    // The phone's hotspot is up ~3 s after "on": scanning before the flag finds nothing.
    let flag = ctx
        .phone
        .wait_for(Duration::from_secs(10), |s| s.hotspot)
        .await;
    if flag {
        info!(
            "phone hotspot flag after {:.1}s",
            start.elapsed().as_secs_f32()
        );
    } else {
        warn!(
            "no phone hotspot flag after {:.1}s: trying to join anyway",
            start.elapsed().as_secs_f32()
        );
    }
    if ctx.net.online().await && !ctx.on_hotspot(&ctx.net.wifi().await) {
        return Ok(Join::OtherWifi);
    }
    for attempt in 1.. {
        check(ctx, epoch)?;
        match ctx.net.join(hotspot, HOTSPOT_JOIN).await {
            Ok(()) => {
                info!(
                    "hotspot up (attempt {attempt}, {:.1}s after on)",
                    start.elapsed().as_secs_f32()
                );
                return Ok(Join::Hotspot);
            }
            Err(e) => {
                warn!("hotspot up (attempt {attempt}): {e:#}");
                if Instant::now() >= deadline {
                    debug!(
                        attempts = attempt,
                        within_secs = within.as_secs(),
                        "hotspot join: giving up"
                    );
                    break;
                }
                rescan(ctx).await;
            }
        }
    }
    Ok(Join::Failed)
}

/// One try at the hotspot: scan, connect and DHCP.
const HOTSPOT_JOIN: Duration = Duration::from_secs(20);

/// iwd keeps a network that's gone listed for 30 s: look again before the next try.
async fn rescan(ctx: &Ctx) {
    sleep(Duration::from_secs(1)).await;
    if let Err(e) = ctx.net.scan().await {
        debug!("rescan: {e:#}");
    }
}

/// On the phone until a known Wi-Fi works again, the hotspot drops, or pause/sleep.
async fn on_phone(ctx: &Ctx, epoch: u64) -> Result<()> {
    let hotspot = ctx.cfg.hotspot_connection.as_str();
    let mut tried: HashSet<String> = HashSet::new();
    let mut last_scan = Instant::now();
    let mut gone: Option<Instant> = None;
    loop {
        sleep(Duration::from_secs(1)).await;
        check(ctx, epoch)?;
        let wifi = ctx.net.wifi().await;
        if !ctx.on_hotspot(&wifi) {
            let since = *gone.get_or_insert_with(|| {
                info!(?wifi, "hotspot connection dropped");
                Instant::now()
            });
            let phone_up = ctx.phone.link().state.is_none_or(|s| s.hotspot);
            if phone_up && wifi.connected().is_none() && since.elapsed() < logic::HOTSPOT_REJOIN {
                continue; // iwd rejoins it by itself
            }
            warn!(phone_up, "phone connection gone");
            if let Err(e) = ctx.phone.send(Cmd::Off, Duration::from_secs(5)).await {
                debug!("phone off after the hotspot dropped: {e:#}");
            }
            return Ok(()); // idle: asks again if still offline
        }
        if let Some(since) = gone.take() {
            info!(
                after_ms = since.elapsed().as_millis() as u64,
                "back on the hotspot"
            );
        }
        ctx.mode(Mode::Hotspot);

        if last_scan.elapsed() >= Duration::from_secs(60) {
            last_scan = Instant::now();
            let mut exclude: Vec<&str> = vec![hotspot];
            exclude.extend(ctx.cfg.ignore_ssids.iter().map(String::as_str));
            exclude.extend(tried.iter().map(String::as_str));
            match ctx.net.known_wifi(&exclude, net::DECENT_SIGNAL).await {
                Ok(Some(id)) => {
                    // Each network gets one try per session: no flapping between hotspot and bad Wi-Fi.
                    tried.insert(id.clone());
                    if try_known_wifi(ctx, epoch, &id).await? {
                        match ctx.phone.send(Cmd::Off, Duration::from_secs(10)).await {
                            Ok(()) => info!("back on {id}: phone off"),
                            Err(e) => warn!("back on {id}, but phone off failed: {e:#}"),
                        }
                        return Ok(());
                    }
                }
                Ok(None) => debug!(tried = tried.len(), "no known Wi-Fi worth switching to"),
                Err(e) => warn!("wifi scan: {e:#}"),
            }
        }
    }
}

/// The Wi-Fi replaces the hotspot on the same radio, so a failure brings the hotspot back.
async fn try_known_wifi(ctx: &Ctx, epoch: u64, id: &str) -> Result<bool> {
    info!("known Wi-Fi in range: trying {id}");
    let t = Instant::now();
    match ctx.net.join(id, Duration::from_secs(20)).await {
        Ok(()) => {
            for _ in 0..15 {
                check(ctx, epoch)?;
                if !ctx.net.wifi().await.is_on(id) {
                    break;
                }
                if ctx.net.online().await {
                    debug!(elapsed_ms = t.elapsed().as_millis() as u64, "{id}: online");
                    return Ok(true);
                }
                sleep(Duration::from_secs(1)).await;
            }
        }
        Err(e) => warn!("{id} up: {e:#}"),
    }
    check(ctx, epoch)?;
    warn!("{id} has no internet: back to the hotspot");
    if let Err(e) = ctx
        .net
        .join(&ctx.cfg.hotspot_connection, Duration::from_secs(20))
        .await
    {
        warn!("hotspot back up: {e:#}");
    }
    Ok(false)
}

/// Log upload after every phone link connect outcome; Bluetooth releases the phone asks for.
async fn link_events(ctx: Arc<Ctx>) {
    let mut rx = ctx.phone.events();
    loop {
        match rx.recv().await {
            Ok(LinkEvent::Connected) => ctx.uploader.trigger(Reason::LinkOk),
            Ok(LinkEvent::GaveUp) => ctx.uploader.trigger(Reason::LinkFail),
            Ok(LinkEvent::ReleaseRequested(r)) => {
                tokio::spawn(crate::bt_release::for_phone(ctx.phone.clone(), r));
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                debug!("link events: {n} missed")
            }
            Err(_) => {
                debug!("link events: phone link task gone");
                break;
            }
        }
    }
}

/// Log upload every 30 min while online (skipped without new lines). Warnings and errors upload
/// on their own (`logs::WarnTrigger`).
async fn periodic_upload(ctx: Arc<Ctx>) {
    loop {
        sleep(Duration::from_secs(30 * 60)).await;
        if ctx.net.online().await {
            ctx.uploader.trigger(Reason::Periodic);
        } else {
            debug!("periodic upload skipped: offline");
        }
    }
}

/// The phone's KDE Connect device is read on its D-Bus signals, and at least this often.
const KDE_POLL: Duration = Duration::from_secs(15);

async fn kde_info(kde: &mut Option<Watched>, want: Option<&str>) -> Result<DeviceInfo> {
    let k = &Watched::get(kde).await?.kde;
    let id = k.find_phone(want).await?;
    k.device_info(&id).await
}

/// Logs every change of the phone's KDE Connect device (reachable, link types, loaded plugins)
/// and kdeconnectd D-Bus errors, for debugging input/notifications/clipboard from uploaded logs.
async fn kde_watch(ctx: Arc<Ctx>) {
    let want = ctx.cfg.kdeconnect_device.clone();
    let mut kde = None;
    let mut last: Option<DeviceInfo> = None;
    let mut last_err: Option<String> = None;
    let mut waiting = false;
    loop {
        let result = kde_info(&mut kde, want.as_deref()).await;
        let was_waiting = waiting;
        waiting = result.as_ref().is_err_and(crate::kde::no_session);
        if was_waiting && !waiting {
            info!("kde connect: graphical session is up");
            ctx.kde_poke.notify_one();
            // A pause during the wait never reached kdeconnectd.
            if *ctx.paused.borrow() {
                tokio::spawn(kde_pause_sync(ctx.clone()));
            }
        }
        match result {
            Ok(info) => {
                for line in crate::kde::describe_change(last.as_ref(), &info) {
                    info!("{line}");
                }
                let lan = crate::kde::has_lan_link(&info.providers);
                ctx.kde_lan
                    .send_if_modified(|l| l.replace(lan) != Some(lan));
                ctx.set(|s| s.kde_connected = Some(info.reachable));
                last = Some(info);
                last_err = None;
            }
            Err(e) => {
                kde = None; // reconnect: bus or kdeconnectd restarted
                ctx.set(|s| s.kde_connected = (!waiting).then_some(false));
                if crate::kde::timed_out(&e) {
                    ctx.kde_poke.notify_one();
                }
                let e = format!("{e:#}");
                if last_err.as_ref() != Some(&e) {
                    if waiting {
                        info!("kde connect: waiting: {e}");
                    } else {
                        warn!("kde connect: {e}");
                    }
                    last_err = Some(e);
                }
                last = None;
                ctx.kde_lan.send_replace(None);
            }
        }
        match &mut kde {
            Some(k) => k.changed(KDE_POLL).await,
            None => sleep(KDE_POLL).await,
        }
    }
}

/// Applies the latest pause state to kdeconnectd's link providers.
async fn kde_pause_sync(ctx: Arc<Ctx>) {
    let _providers = crate::kde::PROVIDER_LOCK.lock().await;
    // Latest pause state, not the request's: a quick pause → resume must end resumed.
    let on = *ctx.paused.borrow();
    match crate::kde::pause_sync(on).await {
        Ok(()) => {}
        Err(e) if crate::kde::no_session(&e) => {
            info!("kde connect pause={on}: applied once kdeconnectd runs: {e}");
        }
        Err(e) => {
            warn!("kde connect pause={on}: {e:#}");
            if crate::kde::timed_out(&e) {
                ctx.kde_poke.notify_one();
            }
        }
    }
}

/// kdeconnectd's connection/pairing log on, so an update alone is enough. Only when the drop-in
/// changed: restarts a running kdeconnectd to apply it.
async fn kde_logging() {
    let res = async {
        if crate::kde::ensure_logging_dropin().await? {
            crate::kde::restart_if_started().await?;
        }
        anyhow::Ok(())
    };
    if let Err(e) = res.await {
        warn!("kdeconnectd logging: {e:#}");
    }
}

/// kdeconnectd watchdog: probes every 2 min (earlier when a KDE Connect call timed out, at
/// most every 30 s); 2 hung probes in a row → restart its unit, at most once per 10 min. Runs
/// during pause too: pause only disables link providers, kdeconnectd keeps running. Answers and
/// not paused: also checks some link provider is on ([`kde_providers_check`]).
async fn kde_watchdog(ctx: Arc<Ctx>) {
    use crate::kde::{Health, Kde};
    use logic::{KdeProbe, KdeVerdict, KdeWatchdog};
    let mut wd = KdeWatchdog::default();
    let mut kde: Option<Kde> = None;
    let mut last_err: Option<String> = None;
    let mut providers_err: Option<String> = None;
    loop {
        let probed_at = Instant::now();
        if kde.is_none() {
            match Kde::connect().await {
                Ok(k) => kde = Some(k),
                Err(e) => warn!("kde watchdog: {e:#}"),
            }
        }
        let probe = match &kde {
            None => KdeProbe::Error,
            Some(k) => match k.health().await {
                Ok(Health::Ok) => KdeProbe::Ok,
                Ok(Health::NotRunning) => KdeProbe::NotRunning,
                Ok(Health::Hung) => KdeProbe::Hung,
                Err(e) => {
                    let e = format!("{e:#}");
                    if last_err.as_ref() != Some(&e) {
                        debug!("kde watchdog: probe failed: {e}");
                        last_err = Some(e);
                    }
                    kde = None; // fresh connection next time
                    KdeProbe::Error
                }
            },
        };
        if probe != KdeProbe::Error {
            last_err = None;
        }
        let state = match (probe, &kde) {
            (KdeProbe::Ok, Some(k)) => Some(kde_providers_check(&ctx, k, &mut providers_err).await),
            (KdeProbe::Ok, None) => Some(KdeState::Ok),
            (KdeProbe::NotRunning, _) => Some(KdeState::NotRunning),
            (KdeProbe::Hung, _) => Some(KdeState::Hung),
            (KdeProbe::Error, _) => None,
        };
        let before = ctx.status.borrow().kde_health.state;
        if let Some(state) = state {
            if state != before {
                match state {
                    KdeState::Hung => warn!(
                        timeout_s = crate::kde::PROBE_TIMEOUT.as_secs(),
                        "kdeconnectd hung: on the bus but not answering"
                    ),
                    _ if before == KdeState::Hung => info!(?state, "kdeconnectd answers again"),
                    _ => debug!(?state, "kdeconnectd state"),
                }
            }
            ctx.set(|s| s.kde_health.state = state);
        }
        match wd.observe(probe, probed_at) {
            KdeVerdict::Fine | KdeVerdict::Unchanged => {}
            KdeVerdict::Hung(n) => debug!(
                n,
                limit = logic::KDE_HUNG_LIMIT,
                "kde watchdog: hung probe, not restarting yet"
            ),
            KdeVerdict::Backoff { left, first } => {
                if first {
                    warn!(
                        left_s = left.as_secs(),
                        "kdeconnectd still hung after a restart: next restart allowed in {} s",
                        left.as_secs()
                    );
                } else {
                    debug!(left_s = left.as_secs(), "kde watchdog: restart backoff");
                }
            }
            KdeVerdict::Restart => restart_kdeconnectd(&ctx, kde.as_ref()).await,
        }
        tokio::select! {
            _ = sleep(logic::KDE_PROBE_EVERY) => {}
            _ = async {
                ctx.kde_poke.notified().await;
                let now = Instant::now();
                if !KdeWatchdog::early_probe_ok(probed_at, now) {
                    sleep(logic::KDE_PROBE_MIN_GAP - (now - probed_at)).await;
                }
            } => debug!("kde watchdog: early probe (call timed out or session came up)"),
        }
    }
}

/// Not paused but no link provider on besides loopback (pause list lost to a reboot on an older
/// build, switched off by hand): KDE Connect can't reach the phone. Re-enables them like resume
/// (remembered list, else lan + bluetooth). Under [`crate::kde::PROVIDER_LOCK`], pause state
/// read inside it: never undoes a pause, never races pause/resume. Returns the state to report.
async fn kde_providers_check(
    ctx: &Ctx,
    kde: &crate::kde::Kde,
    last_err: &mut Option<String>,
) -> KdeState {
    let _providers = crate::kde::PROVIDER_LOCK.lock().await;
    if *ctx.paused.borrow() {
        trace!("kde watchdog: paused, link providers off on purpose");
        return KdeState::Ok;
    }
    let providers = match kde.link_providers().await {
        Ok(p) => p,
        Err(e) => {
            warn_changed(last_err, "link providers", &e);
            if crate::kde::timed_out(&e) {
                ctx.kde_poke.notify_one();
            }
            // Unknown: keep reporting a known problem, else it answered (selfId did).
            return match ctx.status.borrow().kde_health.state {
                KdeState::NoProviders => KdeState::NoProviders,
                _ => KdeState::Ok,
            };
        }
    };
    if crate::kde::any_provider_enabled(&providers) {
        *last_err = None;
        return KdeState::Ok;
    }
    if ctx.status.borrow().kde_health.state != KdeState::NoProviders {
        warn!(
            ?providers,
            "kdeconnectd has no link provider on while not paused: KDE Connect can't reach the \
             phone, re-enabling"
        );
        ctx.set(|s| s.kde_health.state = KdeState::NoProviders);
    }
    match crate::kde::restore_providers(kde, "repair").await {
        Ok(enabled) if !enabled.is_empty() => {
            info!(?enabled, "kdeconnectd link providers repaired");
            *last_err = None;
            KdeState::Ok
        }
        Ok(_) => {
            warn_changed(
                last_err,
                "link providers",
                &anyhow::anyhow!(
                    "none of {:?} available to enable",
                    crate::kde::DEFAULT_PROVIDERS
                ),
            );
            KdeState::NoProviders
        }
        Err(e) => {
            warn_changed(last_err, "re-enable link providers", &e);
            if crate::kde::timed_out(&e) {
                ctx.kde_poke.notify_one();
            }
            KdeState::NoProviders
        }
    }
}

/// Warns only when the message changed since the last one (watchdog loop: changes, not repeats).
fn warn_changed(last: &mut Option<String>, what: &str, e: &anyhow::Error) {
    let e = format!("{what}: {e:#}");
    if last.as_ref() != Some(&e) {
        warn!("kde watchdog: {e}");
        *last = Some(e);
    }
}

async fn restart_kdeconnectd(ctx: &Ctx, kde: Option<&crate::kde::Kde>) {
    let unit = crate::kde::UNIT;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let result = match crate::kde::unit_active().await {
        Ok(true) => {
            let details = match kde {
                Some(k) => k.hung_details().await,
                None => "no bus connection".into(),
            };
            warn!(
                unit,
                hung_probes = logic::KDE_HUNG_LIMIT,
                "kdeconnectd hung: restarting its unit; was: {details}"
            );
            crate::kde::restart().await
        }
        Ok(false) => Err(anyhow::anyhow!(
            "kdeconnectd runs outside {unit} (bare kdeconnectd?): not restarting it, \
             kill it by hand and start the unit (README setup)"
        )),
        Err(e) => Err(e.context("is kdeconnectd's unit active")),
    };
    let restart_error = match result {
        Ok(()) => None,
        Err(e) => {
            error!("kdeconnectd restart failed: {e:#}");
            Some(format!("{e:#}"))
        }
    };
    ctx.set(|s| {
        s.kde_health.last_restart = Some(now);
        s.kde_health.restart_error = restart_error;
    });
    ctx.uploader.trigger(Reason::KdeRestart);
    ctx.tailscale_poke.notify_one();
}

/// Restarts kdeconnectd when the Bluetooth adapter comes back after a gap (see
/// [`logic::BtAdapterWatch`]): without it the phone stays off Bluetooth in KDE Connect (trackpad,
/// notifications) until kdeconnectd's next start. Event-driven; a slow poll catches missed events.
async fn bt_adapter_watch(ctx: Arc<Ctx>) {
    let mut watch = logic::BtAdapterWatch::default();
    let mut last_restart: Option<Instant> = None;
    loop {
        let res: Result<()> = bt_adapter_session(&ctx, &mut watch, &mut last_restart).await;
        if let Err(e) = res {
            warn!("bluetooth adapter watch: {e:#}, retrying in 10 s");
        }
        sleep(Duration::from_secs(10)).await;
    }
}

/// Adapter usable right now (present + powered), with its name.
async fn bt_adapter_state(session: &bluer::Session) -> (bool, Option<String>) {
    let call = Duration::from_secs(10);
    let adapter = match tokio::time::timeout(call, session.default_adapter()).await {
        Ok(Ok(a)) => a,
        Ok(Err(e)) => {
            debug!("bluetooth adapter watch: no adapter ({e})");
            return (false, None);
        }
        Err(_) => {
            debug!("bluetooth adapter watch: bluetoothd not answering");
            return (false, None);
        }
    };
    let name = adapter.name().to_string();
    let powered = matches!(
        tokio::time::timeout(call, adapter.is_powered()).await,
        Ok(Ok(true))
    );
    (powered, Some(name))
}

async fn bt_adapter_session(
    ctx: &Ctx,
    watch: &mut logic::BtAdapterWatch,
    last_restart: &mut Option<Instant>,
) -> Result<()> {
    use bluer::{AdapterEvent, AdapterProperty, SessionEvent};
    let session = bluer::Session::new().await.context("bluez session")?;
    let session_events = session.events().await.context("bluez adapter events")?;
    pin_mut!(session_events);
    loop {
        // Subscribe before reading the state: nothing slips in between.
        let (usable, name) = bt_adapter_state(&session).await;
        let adapter_events = match &name {
            Some(n) => Some(session.adapter(n)?.events().await?),
            None => None,
        };
        if watch.observe(usable) {
            info!(adapter = ?name, "bluetooth adapter back");
            restart_kdeconnectd_for_bt(ctx, &session, watch, last_restart).await;
        }
        let adapter_events = async {
            match adapter_events {
                Some(s) => {
                    pin_mut!(s);
                    while let Some(ev) = s.next().await {
                        if let AdapterEvent::PropertyChanged(AdapterProperty::Powered(on)) = ev {
                            return Some(on);
                        }
                    }
                    None
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            ev = session_events.next() => match ev {
                // Seen gone, even if it's back by the time we re-read the state.
                Some(SessionEvent::AdapterRemoved(n)) => {
                    info!(adapter = n, "bluetooth adapter removed");
                    watch.observe(false);
                }
                Some(SessionEvent::AdapterAdded(n)) => info!(adapter = n, "bluetooth adapter added"),
                None => bail!("bluez adapter event stream ended"),
            },
            on = adapter_events => match on {
                Some(on) => {
                    info!(on, "bluetooth adapter powered changed");
                    if !on {
                        watch.observe(false);
                    }
                }
                None => debug!("bluetooth adapter event stream ended"),
            },
            _ = sleep(Duration::from_secs(60)) => trace!("bluetooth adapter watch: poll"),
        }
    }
}

async fn restart_kdeconnectd_for_bt(
    ctx: &Ctx,
    session: &bluer::Session,
    watch: &mut logic::BtAdapterWatch,
    last_restart: &mut Option<Instant>,
) {
    sleep(logic::BT_ADAPTER_SETTLE).await;
    if let Some(t) = *last_restart {
        let since = t.elapsed();
        if since < logic::BT_ADAPTER_RESTART_GAP {
            let wait = logic::BT_ADAPTER_RESTART_GAP - since;
            debug!(
                wait_s = wait.as_secs(),
                "bluetooth adapter back: restart gap"
            );
            sleep(wait).await;
        }
    }
    let (usable, _) = bt_adapter_state(session).await;
    if !usable {
        debug!("bluetooth adapter gone again during settle: waiting for it");
        watch.observe(false);
        return;
    }
    match crate::kde::unit_active().await {
        Ok(true) => {}
        Ok(false) => {
            debug!("bluetooth adapter back: kdeconnectd unit not active, nothing to restart");
            return;
        }
        Err(e) => {
            warn!("bluetooth adapter back: is kdeconnectd's unit active: {e:#}");
            return;
        }
    }
    // Bluetooth provider off (pause, or disabled by hand): kdeconnectd doesn't use the adapter.
    match crate::kde::Kde::connect().await {
        Ok(kde) => {
            match tokio::time::timeout(Duration::from_secs(10), kde.link_providers()).await {
                Ok(Ok(p)) if !p.iter().any(|(id, on)| id == "bluetooth" && *on) => {
                    debug!(
                        "bluetooth adapter back: kdeconnectd bluetooth provider off, not restarting"
                    );
                    return;
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    debug!("bluetooth adapter back: link providers: {e:#}, restarting anyway")
                }
                Err(_) => {
                    debug!("bluetooth adapter back: link providers timed out, restarting anyway")
                }
            }
        }
        Err(e) => debug!("bluetooth adapter back: session bus: {e:#}, restarting anyway"),
    }
    info!("bluetooth adapter back: restarting kdeconnectd so it picks the adapter up again");
    *last_restart = Some(Instant::now());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let restart_error = match crate::kde::restart().await {
        Ok(()) => None,
        Err(e) => {
            error!("kdeconnectd restart after bluetooth adapter came back failed: {e:#}");
            Some(format!("{e:#}"))
        }
    };
    ctx.set(|s| {
        s.kde_health.last_restart = Some(now);
        s.kde_health.restart_error = restart_error;
    });
    ctx.uploader.trigger(Reason::KdeRestart);
    ctx.tailscale_poke.notify_one();
}

/// Routes and Wi-Fi are looked at this often for the reconnect and Wi-Fi watchers.
const NET_POLL: Duration = Duration::from_secs(2);

/// Settle time after a (re)connect before an update check: DNS and routes.
const AFTER_RECONNECT: Duration = Duration::from_secs(10);

async fn poke_updates(delay: Duration) {
    sleep(delay).await;
    if let Err(e) = crate::update::listen::poke().await {
        debug!("update check not requested: {e:#}");
    }
}

/// Pokes the update check on every network (re)connect: other default routes, or internet that
/// came back (portal login).
async fn reconnect_watch(ctx: Arc<Ctx>) {
    // The startup check covers the network the daemon starts on.
    let mut last = ctx.net.internet().await;
    loop {
        sleep(NET_POLL).await;
        let now = ctx.net.internet().await;
        if now == last {
            continue;
        }
        if let Some(routes) = &now {
            debug!(
                ?routes,
                "network (re)connected: update check, pending uploads, tailscale"
            );
            tokio::spawn(poke_updates(AFTER_RECONNECT));
            ctx.uploader.retry();
            ctx.tailscale_poke.notify_one();
        }
        last = now;
    }
}

/// The phone's KDE Connect keeps a dead TCP link "connected" for ~15 min after the laptop leaves
/// its network; tell it over Bluetooth whenever the Wi-Fi connection goes away.
async fn wifi_guard(ctx: Arc<Ctx>) {
    if !ctx.laptop {
        return;
    }
    let mut prev: Option<net::Network> = None;
    loop {
        let wifi = ctx.net.wifi().await;
        // No answer from iwd says nothing about the connection.
        if !matches!(wifi, Wifi::Unavailable(_)) {
            let new = wifi.connected().cloned();
            if new != prev {
                let ssid =
                    |n: &Option<net::Network>| n.as_ref().map_or("none".into(), |n| n.ssid.clone());
                let change = format!("{} → {}", ssid(&prev), ssid(&new));
                info!("Wi-Fi: {change}");
                ctx.net.recheck().await;
                let path = |n: &Option<net::Network>| n.as_ref().map(|n| n.path.to_string());
                if logic::wifi_left(path(&prev).as_deref(), path(&new).as_deref()) {
                    ctx.tailscale_poke.notify_one();
                    tokio::spawn(tell_net_changed(ctx.clone(), change));
                }
                prev = new;
            }
        }
        sleep(NET_POLL).await;
    }
}

/// Re-read our Tailscale IP / poll for the phone this often.
const TS_TICK: Duration = Duration::from_secs(15);
/// While the phone has no KDE Connect LAN link: forceOnNetworkChange this often.
const TS_NUDGE_EVERY: Duration = Duration::from_secs(60);
/// Re-read kdeconnectd's customDevices this often (kdeconnectd restarted by hand, edits).
const TS_VERIFY_EVERY: Duration = Duration::from_secs(5 * 60);

/// `tailscale_watch`'s memory.
#[derive(Default)]
struct Ts {
    /// Our tailscale0 IPv4; outer None until first read.
    own: Option<Option<Ipv4Addr>>,
    own_err: Option<String>,
    /// What the current connection's phone was told (None: nothing yet / reconnected).
    told: Option<Ipv4Addr>,
    send_err: Option<String>,
    /// Phone app version we logged as too old.
    old_app: Option<u8>,
    /// Custom device entry we manage (persisted), and the phone's latest IP.
    managed: Option<Ipv4Addr>,
    phone: Option<Ipv4Addr>,
    /// Phone reports its Tailscale app paused (mirrors status `tailscale.phone_paused`).
    paused: bool,
    /// Last reported address that isn't in our tailnet (e.g. the carrier's CGNAT IP from an old
    /// app) and when it was checked: skipped until [`TS_RECHECK_REJECTED`] passes.
    rejected: Option<(Ipv4Addr, Instant)>,
    verified_at: Option<Instant>,
    nudged_at: Option<Instant>,
    nudging: bool,
    /// KDE Connect has the phone paired (None: not checked yet). Unpaired: custom devices left
    /// alone, so `workstation-connect unpair` sticks while the phone still reports its address.
    kde_paired: Option<bool>,
    /// forceOnNetworkChange on the next round (network changed, custom devices set).
    force: bool,
    kde: Option<crate::kde::Kde>,
    kde_err: Option<String>,
}

/// KDE Connect over Tailscale (see `tailscale.rs`): tells the phone our Tailscale IPv4 (v6+
/// apps), keeps the phone's in kdeconnectd's custom devices and nudges kdeconnectd
/// (forceOnNetworkChange) while the phone has no LAN link, e.g. after it switched networks.
async fn tailscale_watch(ctx: Arc<Ctx>) {
    let mut link_rx = ctx.phone.watch();
    let mut events = ctx.phone.events();
    let managed = crate::tailscale::load_managed();
    let mut ts = Ts {
        managed,
        phone: managed,
        ..Ts::default()
    };
    info!(phone = ?managed, "tailscale watch started");
    ctx.set(|s| s.tailscale.phone = managed);
    loop {
        ts_own(&ctx, &mut ts);
        ts_phone(&ctx, &mut ts).await;
        if let Err(e) = ts_kde(&ctx, &mut ts).await {
            ts.kde = None; // fresh connection next round: kdeconnectd may have restarted
            if crate::kde::timed_out(&e) {
                ctx.kde_poke.notify_one();
            }
            let waiting = crate::kde::no_session(&e);
            let e = format!("{e:#}");
            if ts.kde_err.as_ref() != Some(&e) {
                if waiting {
                    debug!("tailscale: kde connect: waiting: {e}");
                } else {
                    warn!("tailscale: kde connect: {e}");
                }
                ts.kde_err = Some(e);
            }
        } else {
            ts.kde_err = None;
        }
        tokio::select! {
            _ = sleep(TS_TICK) => {}
            r = link_rx.changed() => if r.is_err() {
                error!("tailscale watch: phone link task gone");
                return;
            },
            ev = events.recv() => match ev {
                Ok(LinkEvent::Connected) => {
                    debug!("tailscale: phone (re)connected, telling it our address again");
                    ts.told = None;
                }
                Ok(LinkEvent::GaveUp | LinkEvent::ReleaseRequested(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    debug!("tailscale: {n} link events missed, telling the phone again");
                    ts.told = None;
                }
                Err(_) => {
                    error!("tailscale watch: phone link events gone");
                    return;
                }
            },
            _ = ctx.tailscale_poke.notified() => {
                debug!("tailscale: network changed or kdeconnectd restarted: re-checking now");
                ts.force = true;
                ts.verified_at = None;
            }
        }
    }
}

fn ts_own(ctx: &Ctx, ts: &mut Ts) {
    match crate::tailscale::own_ipv4() {
        Ok(ip) => {
            ts.own_err = None;
            if ts.own != Some(ip) {
                match ip {
                    Some(ip) => info!(laptop = %ip, "tailscale: own address"),
                    None => info!(
                        "tailscale: no IPv4 in 100.64.0.0/10 on {} (Tailscale down?)",
                        crate::tailscale::IFACE
                    ),
                }
                ts.own = Some(ip);
                ctx.set(|s| s.tailscale.laptop = ip);
            }
        }
        Err(e) => {
            let e = format!("getifaddrs: {e}");
            if ts.own_err.as_ref() != Some(&e) {
                warn!("tailscale: own address: {e}");
                ts.own_err = Some(e);
            }
        }
    }
}

/// Phone's Tailscale app paused or not; status + log only on change.
fn ts_paused(ctx: &Ctx, ts: &mut Ts, paused: bool, why: &str) {
    if ts.paused == paused {
        return;
    }
    ts.paused = paused;
    if paused {
        info!(phone = ?ts.phone, "tailscale: phone's Tailscale app paused (Extreme Battery Saver?): KDE Connect over Tailscale down");
    } else {
        info!(
            why,
            "tailscale: phone's Tailscale app no longer reported paused"
        );
    }
    ctx.set(|s| s.tailscale.phone_paused = paused);
}

/// Our address to the phone, the phone's address from its state.
async fn ts_phone(ctx: &Ctx, ts: &mut Ts) {
    let link = ctx.phone.link();
    let Some(st) = link.state.filter(|_| link.connected) else {
        ts.told = None;
        ts_paused(ctx, ts, false, "phone link down: unknown");
        return;
    };
    // Older apps never set the flag, so this is false for them.
    ts_paused(ctx, ts, st.tailscale_paused, "phone's state");
    if st.version < proto::TAILSCALE_VERSION {
        if ts.old_app != Some(st.version) {
            info!(
                "tailscale: phone app v{} predates the address exchange (v{}): not telling it",
                st.version,
                proto::TAILSCALE_VERSION
            );
            ts.old_app = Some(st.version);
        }
        return;
    }
    ts.old_app = None;
    if let Some(ip) = st.tailscale
        && ts.phone != Some(ip)
        && ts_accept(ts, ip).await
    {
        info!(phone = %ip, previous = ?ts.phone, "tailscale: phone reported its address");
        ts.phone = Some(ip);
        ts.verified_at = None;
        ctx.set(|s| s.tailscale.phone = Some(ip));
    }
    // Only once our own address was read: else a startup race would send 0.0.0.0 first.
    let Some(own) = ts.own else { return };
    let want = own.unwrap_or(Ipv4Addr::UNSPECIFIED);
    if ts.told == Some(want) {
        return;
    }
    match ctx
        .phone
        .send(Cmd::TailscaleAddr(want), Duration::from_secs(3))
        .await
    {
        Ok(()) => {
            info!(laptop = %want, "tailscale: told the phone our address");
            ts.told = Some(want);
            ts.send_err = None;
        }
        Err(e) => {
            let e = format!("{e:#}");
            if ts.send_err.as_ref() != Some(&e) {
                warn!("tailscale: telling the phone our address {want}: {e}");
                ts.send_err = Some(e);
            }
        }
    }
}

/// Recheck a rejected phone address this often (it may join the tailnet meanwhile).
const TS_RECHECK_REJECTED: Duration = Duration::from_secs(300);

/// A newly reported phone address counts only when it's a peer in our tailnet (100.64/10 is
/// also carrier CGNAT space). Tailscale not running / unknown: accepted as before.
async fn ts_accept(ts: &mut Ts, ip: Ipv4Addr) -> bool {
    if let Some((r, at)) = ts.rejected
        && r == ip
        && at.elapsed() < TS_RECHECK_REJECTED
    {
        trace!(phone = %ip, "tailscale: still ignoring the phone's non-tailnet address");
        return false;
    }
    match crate::tailscale::is_peer(ip).await {
        Some(false) => {
            if ts.rejected.map(|(r, _)| r) != Some(ip) {
                warn!(
                    phone = %ip,
                    current = ?ts.phone,
                    "tailscale: phone reported an address that isn't a peer in our tailnet \
                     (carrier CGNAT?): ignoring it"
                );
            } else {
                debug!(phone = %ip, "tailscale: rechecked, still not a tailnet peer");
            }
            ts.rejected = Some((ip, Instant::now()));
            false
        }
        Some(true) => {
            ts.rejected = None;
            true
        }
        None => {
            debug!(phone = %ip, "tailscale: tailnet unknown, taking the phone's address unchecked");
            true
        }
    }
}

/// The phone's IP in kdeconnectd's custom devices; forceOnNetworkChange when needed.
async fn ts_kde(ctx: &Ctx, ts: &mut Ts) -> Result<()> {
    let Some(ip) = ts.phone else { return Ok(()) };
    if *ctx.paused.borrow() {
        trace!("tailscale: paused, leaving kdeconnectd alone");
        return Ok(());
    }
    if ts.kde.is_none() {
        ts.kde = Some(crate::kde::Kde::connect().await?);
    }
    let kde = ts.kde.as_ref().expect("set above");
    if ts
        .verified_at
        .is_none_or(|t| t.elapsed() >= TS_VERIFY_EVERY)
    {
        let paired = kde
            .paired_phone(ctx.cfg.kdeconnect_device.as_deref())
            .await?
            .is_some();
        if ts.kde_paired != Some(paired) {
            if paired {
                info!(phone = %ip, "tailscale: phone paired in KDE Connect: managing its custom device");
            } else {
                info!(phone = %ip, "tailscale: no paired phone in KDE Connect: leaving custom devices alone");
            }
            ts.kde_paired = Some(paired);
        }
        if !paired {
            // Checked again next tick (not after TS_VERIFY_EVERY): a new pairing gets its entry soon.
            return Ok(());
        }
        let current = kde.custom_devices().await?;
        let merged = crate::tailscale::merge(&current, ts.managed, ip);
        if merged != current {
            info!(
                from = ?current,
                to = ?merged,
                "tailscale: putting the phone's address in kdeconnectd's custom devices"
            );
            kde.set_custom_devices(&merged).await?;
            ts.force = true;
        } else {
            debug!(phone = %ip, "tailscale: phone already in kdeconnectd's custom devices");
        }
        // Also when only the list changed: `unpair` deleted the file, the phone paired again.
        if ts.managed != Some(ip) || merged != current {
            crate::tailscale::save_managed(ip).context("remembering the managed custom device")?;
            debug!(phone = %ip, "tailscale: managed custom device saved");
            ts.managed = Some(ip);
        }
        ts.verified_at = Some(Instant::now());
    }
    // No LAN link (only Bluetooth, or not reachable): the phone may sit in another network.
    // Without our own Tailscale address a unicast to it can't leave the laptop anyway.
    let lan = *ctx.kde_lan.borrow();
    let nudge = lan == Some(false) && ts.own.flatten().is_some();
    if nudge != ts.nudging {
        if nudge {
            info!(
                phone = %ip,
                every_s = TS_NUDGE_EVERY.as_secs(),
                "tailscale: phone has no KDE Connect LAN link: nudging kdeconnectd"
            );
        } else {
            info!(lan = ?lan, "tailscale: stopped nudging kdeconnectd");
        }
        ts.nudging = nudge;
    }
    let due = nudge && ts.nudged_at.is_none_or(|t| t.elapsed() >= TS_NUDGE_EVERY);
    if ts.force || due {
        kde.force_network_change().await?;
        debug!(
            forced = ts.force,
            nudge = due,
            "tailscale: kdeconnectd re-announced"
        );
        ts.force = false;
        ts.nudged_at = Some(Instant::now());
    }
    Ok(())
}

/// Fire and forget: a dropped Wi-Fi isn't worth queueing for a phone that's out of reach.
async fn tell_net_changed(ctx: Arc<Ctx>, change: String) {
    let link = ctx.phone.link();
    match link.state.filter(|_| link.connected) {
        None => info!("wifi changed ({change}): phone not connected, not telling it"),
        Some(st) if st.version < proto::NET_CHANGED_VERSION => {
            info!(
                "wifi changed ({change}): phone app v{} too old to drop LAN links",
                st.version
            )
        }
        Some(_) => match ctx
            .phone
            .send(Cmd::NetChanged, Duration::from_secs(3))
            .await
        {
            Ok(()) => info!("wifi changed ({change}): told the phone to drop LAN links"),
            Err(e) => warn!("wifi changed ({change}): {e:#}"),
        },
    }
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Login {
    fn inhibit(
        &self,
        what: &str,
        who: &str,
        why: &str,
        mode: &str,
    ) -> zbus::Result<zbus::zvariant::OwnedFd>;
    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

/// Holds a logind delay lock so "phone off" goes out before suspend.
async fn sleep_guard(ctx: Arc<Ctx>) {
    let res: Result<()> = async {
        let bus = zbus::Connection::system().await?;
        let login = LoginProxy::new(&bus).await?;
        let mut signals = login.receive_prepare_for_sleep().await?;
        let mut lock = Some(
            login
                .inhibit(
                    "sleep",
                    "workstation-connect",
                    "turn the phone hotspot off",
                    "delay",
                )
                .await?,
        );
        debug!("sleep guard: delay lock held");
        while let Some(sig) = signals.next().await {
            if sig.args()?.start {
                info!(on_phone = ctx.on_phone(), "suspending");
                if ctx.on_phone() {
                    ctx.abort_running();
                    match ctx.phone.send(Cmd::Off, Duration::from_secs(3)).await {
                        Ok(()) => info!("suspend: phone off"),
                        Err(e) => warn!("suspend: {e:#}"),
                    }
                }
                lock = None; // release: suspend continues
                debug!("sleep guard: delay lock released");
            } else {
                info!("resumed");
                ctx.resumes.send_modify(|n| *n += 1);
                ctx.phone.kick();
            }
            if !sig.args()?.start && lock.is_none() {
                lock = Some(
                    login
                        .inhibit(
                            "sleep",
                            "workstation-connect",
                            "turn the phone hotspot off",
                            "delay",
                        )
                        .await?,
                );
                debug!("sleep guard: delay lock held again");
            }
        }
        Ok(())
    }
    .await;
    // Not retried: suspends no longer turn the phone off first.
    match res {
        Ok(()) => error!("sleep guard stopped: logind signal stream ended"),
        Err(e) => {
            let msg = format!("sleep guard stopped: {e:#}");
            error!("{msg}");
            ctx.set(|s| s.error = Some(msg));
        }
    }
}

pub fn socket_path() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("workstation-connect.sock")
}

async fn serve_socket(ctx: Arc<Ctx>) {
    let path = socket_path();
    match std::fs::remove_file(&path) {
        Ok(()) => debug!("removed stale socket {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("remove stale socket {}: {e}", path.display()),
    }
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            // CLI, waybar and selftest can't reach the daemon; automation keeps running.
            let msg = format!("socket {}: {e}", path.display());
            error!("{msg}");
            return ctx.set(|s| s.error = Some(msg));
        }
    };
    debug!("listening on {}", path.display());
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                warn!("socket accept: {e}");
                // Don't spin (and flood the journal) on a persistent error like EMFILE.
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let ctx = ctx.clone();
        tokio::spawn(
            async move {
                if let Err(e) = client(ctx, stream).await {
                    debug!("client: {e:#}");
                }
            }
            .instrument(info_span!("ctl")),
        );
    }
}

async fn client(ctx: Arc<Ctx>, stream: UnixStream) -> Result<()> {
    let (r, mut w) = stream.into_split();
    let mut line = String::new();
    BufReader::new(r).read_line(&mut line).await?;
    if line.trim_start().starts_with('{') {
        let reply = match serde_json::from_str::<CtlReq>(line.trim()) {
            Ok(req) => {
                // Only the command: the request may carry a whole selftest report.
                debug!(cmd = req.name(), "ctl request");
                handle(&ctx, req).await
            }
            Err(e) => {
                warn!(len = line.len(), "ctl: bad JSON request: {e}");
                serde_json::json!({"error": format!("bad request: {e}")})
            }
        };
        w.write_all(format!("{reply}\n").as_bytes()).await?;
        return Ok(());
    }
    let pause = |on: bool| {
        if on == *ctx.paused.borrow() {
            return;
        }
        ctx.paused.send_replace(on);
        ctx.set(|s| s.paused = on);
        if on {
            let was_on_phone = ctx.on_phone();
            ctx.abort_running();
            ctx.mode(Mode::Paused);
            if was_on_phone {
                let c = ctx.clone();
                tokio::spawn(async move {
                    if let Err(e) = c.phone.send(Cmd::Off, Duration::from_secs(10)).await {
                        warn!("pause: {e:#}");
                    }
                });
            }
        }
        tokio::spawn(kde_pause_sync(ctx.clone()));
        info!("paused: {on}");
    };
    match line.trim() {
        "watch" | "status" => trace!(cmd = line.trim(), "ctl request"),
        other => debug!(cmd = other, "ctl request"),
    }
    match line.trim() {
        "status" => {}
        "check" => check_now(&ctx).await,
        "pause" => pause(true),
        "resume" => pause(false),
        "toggle" => {
            // copy first: a borrow() guard alive during send_replace deadlocks the channel
            let on = *ctx.paused.borrow();
            pause(!on)
        }
        "watch" => {
            let mut rx = ctx.status.subscribe();
            loop {
                let s = serde_json::to_string(&*rx.borrow_and_update())?;
                w.write_all(format!("{s}\n").as_bytes()).await?;
                rx.changed().await?;
            }
        }
        other => {
            warn!("ctl: unknown command {other:?}");
            bail!("unknown command {other:?}")
        }
    }
    let s = serde_json::to_string(&*ctx.status.borrow())?;
    w.write_all(format!("{s}\n").as_bytes()).await?;
    Ok(())
}

/// ctl `check`: has the update listener check GitHub now and waits for the result (the menu
/// shows it). Returns at once when that can't happen: auto-update running or listener
/// not running.
async fn check_now(ctx: &Ctx) {
    // copy first: never hold a borrow() guard across an await
    let updating = ctx
        .status
        .borrow()
        .update
        .as_ref()
        .is_some_and(|u| u.state == crate::update::UpdateState::Updating);
    if updating {
        debug!("check: auto-update running, answering with the current status");
        return;
    }
    let mut reports = ctx.update_reports.subscribe();
    if let Err(e) = crate::update::listen::poke().await {
        warn!("check: {e:#}");
        let failed = crate::update::Check::new(&Err(e), std::time::SystemTime::now());
        ctx.set(|s| s.update_check = Some(failed));
        return;
    }
    let t = Instant::now();
    // The listener's requests have their own timeouts; this only bounds a stuck one.
    match tokio::time::timeout(Duration::from_secs(60), reports.changed()).await {
        Ok(_) => debug!(elapsed_ms = t.elapsed().as_millis() as u64, "check: done"),
        Err(_) => warn!("check: no result after 60 s, answering with the current status"),
    }
}

/// ctl `update_report`: what the update listener found, into the status.
fn update_report(ctx: &Ctx, check: crate::update::Check, update: Option<crate::update::Update>) {
    use crate::update::UpdateState::Failed;
    let failed = |u: &Option<crate::update::Update>| u.as_ref().is_some_and(|u| u.state == Failed);
    let newly_failed = failed(&update) && !failed(&ctx.status.borrow().update);
    ctx.set(|s| {
        s.update = update;
        s.update_check = Some(check);
    });
    ctx.update_reports.send_modify(|n| *n += 1);
    if newly_failed {
        ctx.uploader.trigger(Reason::Update);
    }
}

/// JSON requests on the ctl socket (one line, `{"cmd": …}`); answer: one JSON line, `{"error": …}`
/// on failure.
#[derive(serde::Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum CtlReq {
    SelftestLink,
    SelftestHotspot,
    Upload {
        reason: String,
        #[serde(default)]
        report: Option<String>,
    },
    /// Open a screen session on the phone (Shizuku route of `screen`); answers with the key, so
    /// never log the answer.
    ScreenSession,
    /// From the update listener after every check and state change.
    UpdateReport {
        check: crate::update::Check,
        update: Option<crate::update::Update>,
    },
    /// Ask the phone to disconnect a Bluetooth device (`AA:BB:CC:DD:EE:FF`) before the laptop
    /// connects it.
    BluetoothRelease {
        mac: String,
    },
}

impl CtlReq {
    fn name(&self) -> &'static str {
        match self {
            CtlReq::SelftestLink => "selftest_link",
            CtlReq::SelftestHotspot => "selftest_hotspot",
            CtlReq::Upload { .. } => "upload",
            CtlReq::ScreenSession => "screen_session",
            CtlReq::UpdateReport { .. } => "update_report",
            CtlReq::BluetoothRelease { .. } => "bluetooth_release",
        }
    }
}

async fn handle(ctx: &Arc<Ctx>, req: CtlReq) -> serde_json::Value {
    use serde_json::json;
    match req {
        CtlReq::SelftestLink => json!({"steps": selftest_link(ctx).await}),
        CtlReq::SelftestHotspot => json!({"steps": selftest_hotspot(ctx).await}),
        CtlReq::Upload { reason, report } => match Reason::parse(&reason) {
            None => {
                warn!("ctl upload: unknown reason {reason:?}");
                json!({"error": format!("unknown reason {reason:?}")})
            }
            Some(r) => match ctx.uploader.now(r, report).await {
                Ok(key) => json!({"key": key}),
                Err(e) => json!({"error": format!("{e:#}")}),
            },
        },
        CtlReq::ScreenSession => match screen_session(ctx).await {
            Ok(v) => v,
            Err(e) => {
                warn!("screen session: {e:#}");
                json!({"error": format!("{e:#}")})
            }
        },
        CtlReq::UpdateReport { check, update } => {
            update_report(ctx, check, update);
            json!({})
        }
        CtlReq::BluetoothRelease { mac } => match bluetooth_release(ctx, &mac).await {
            Ok(v) => v,
            Err(e) => {
                warn!(mac, "bluetooth release: {e:#}");
                json!({"error": format!("{e:#}")})
            }
        },
    }
}

/// The phone polls up to 4 s for the device to drop.
const BT_RELEASE_REPLY: Duration = Duration::from_secs(6);

/// Ctl `bluetooth_release`: `{"status": "released" | "not_connected"}`.
async fn bluetooth_release(ctx: &Ctx, mac: &str) -> Result<serde_json::Value> {
    use crate::proto::BtReleaseOutcome;
    let addr = crate::bt_release::parse_mac(mac)?;
    let mac = bluer::Address(addr);
    let link = ctx.phone.link();
    let Some(st) = link.state.filter(|_| link.connected) else {
        bail!("phone not connected over Bluetooth");
    };
    if st.version < proto::BT_RELEASE_VERSION {
        bail!(
            "phone app v{} predates Bluetooth release (v{}): update the app",
            st.version,
            proto::BT_RELEASE_VERSION
        );
    }
    if !st.shizuku {
        bail!("Shizuku isn't running on the phone (needs wireless debugging once after a reboot)");
    }
    let t = Instant::now();
    let reply = ctx.phone.bluetooth_release(addr, BT_RELEASE_REPLY).await?;
    let status = match reply.outcome {
        BtReleaseOutcome::Released => "released",
        BtReleaseOutcome::NotConnected => "not_connected",
        BtReleaseOutcome::NoHelper => bail!("phone: Shizuku helper not running"),
        BtReleaseOutcome::Failed(reason) => bail!("phone: disconnecting {mac} failed: {reason}"),
        BtReleaseOutcome::Unknown(s) => {
            bail!("phone: Bluetooth release failed with unknown status {s}")
        }
    };
    info!(%mac, status, ms = t.elapsed().as_millis() as u64, "bluetooth release");
    Ok(serde_json::json!({"status": status}))
}

/// Phone bind + listener open; the CLI waits a bit longer for the whole request.
const SCREEN_REPLY: Duration = Duration::from_secs(10);

/// Ctl `screen_session`: `{session, port, key, addrs, tailscale}`; key = secret.
async fn screen_session(ctx: &Ctx) -> Result<serde_json::Value> {
    use crate::proto::ScreenOutcome;
    let link = ctx.phone.link();
    let Some(st) = link.state.filter(|_| link.connected) else {
        bail!("phone not connected over Bluetooth");
    };
    if st.version < proto::SCREEN_VERSION {
        bail!(
            "phone app v{} predates screen sessions (v{}): update the app",
            st.version,
            proto::SCREEN_VERSION
        );
    }
    if !st.shizuku {
        bail!("Shizuku isn't running on the phone (needs wireless debugging once after a reboot)");
    }
    let t = Instant::now();
    let reply = ctx.phone.screen_session(SCREEN_REPLY).await?;
    let offer = match reply.outcome {
        ScreenOutcome::Ok(o) => o,
        ScreenOutcome::NoHelper => bail!("phone: Shizuku helper not running"),
        ScreenOutcome::Failed => {
            bail!("phone: opening the screen session failed (see the app log)")
        }
        ScreenOutcome::Unknown(s) => bail!("phone: screen session failed with unknown status {s}"),
    };
    // Paused: the kept address is dead.
    let tailscale = {
        let s = ctx.status.borrow();
        s.tailscale.phone.filter(|_| !s.tailscale.phone_paused)
    };
    info!(
        session = format_args!("{:08x}", offer.session),
        port = offer.port,
        addrs = offer.addrs.len(),
        tailscale = ?tailscale,
        ms = t.elapsed().as_millis() as u64,
        "screen session opened"
    );
    Ok(serde_json::json!({
        "session": format!("{:08x}", offer.session),
        "port": offer.port,
        "key": hex::encode(offer.key),
        "addrs": offer.addrs.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "tailscale": tailscale.map(|ip| ip.to_string()),
    }))
}

/// Selftest b: connect now if needed (timed), ping round trip, phone state.
async fn selftest_link(ctx: &Ctx) -> Vec<Step> {
    let mut steps = Vec::new();
    if ctx.phone.link().connected {
        steps.push(Step::pass("connected", None, "already connected"));
    } else {
        info!("selftest: phone link not connected, connecting now");
        let t = Instant::now();
        ctx.phone.kick();
        let mut rx = ctx.phone.watch();
        let ok = tokio::time::timeout(Duration::from_secs(30), rx.wait_for(|l| l.connected))
            .await
            .is_ok_and(|r| r.is_ok());
        if ok {
            steps.push(Step::pass("connect now", Some(t), "connected"));
        } else {
            let link = ctx.phone.link();
            let why = match (link.problem, ctx.phone.last_error()) {
                (Some(p), e) => format!("{p:?}; last error: {}", e.unwrap_or_default()),
                (None, Some(e)) => e,
                (None, None) => "no error recorded".into(),
            };
            warn!("selftest: phone link not connected after 30 s: {why}");
            steps.push(Step::fail(
                "connect now",
                Some(t),
                format!("not connected after 30 s: {why}"),
            ));
            return steps;
        }
    }
    steps.push(match ctx.phone.ping(Duration::from_secs(5)).await {
        Ok(rtt) => {
            info!(rtt_ms = rtt.as_millis() as u64, "selftest: ping answered");
            Step::new(
                "ping round trip",
                Res::Pass,
                Some(rtt.as_millis() as u64),
                "state frame back",
            )
        }
        Err(e) => {
            warn!("selftest: ping: {e:#}");
            Step::fail("ping round trip", None, format!("{e:#}"))
        }
    });
    match ctx.phone.link().state {
        Some(st) => {
            let detail = format!(
                "battery {}%, signal {}, app protocol v{}, Shizuku ready {}, hotspot on {}, \
                 wanted {}, last command failed {}",
                st.battery,
                st.signal.map_or("unknown".into(), |s| format!("{s}/4")),
                st.version,
                st.shizuku,
                st.hotspot,
                st.wanted,
                st.error
            );
            steps.push(if st.shizuku {
                Step::pass("phone state", None, detail)
            } else {
                Step::fail(
                    "phone state",
                    None,
                    format!("{detail}: Shizuku not running, the hotspot can't start"),
                )
            });
        }
        None => steps.push(Step::fail("phone state", None, "no state from the phone")),
    }
    steps
}

/// Selftest c, inside the daemon: holds the auto logic, turns the hotspot on, joins it, checks
/// internet, turns it off and rejoins the previous Wi-Fi. Restores also on error/timeout.
async fn selftest_hotspot(ctx: &Arc<Ctx>) -> Vec<Step> {
    if !ctx.laptop {
        return vec![Step::skip(
            "hotspot test",
            "no battery: never uses the hotspot",
        )];
    }
    if ctx.hold.send_replace(true) {
        return vec![Step::fail(
            "hotspot test",
            None,
            "another selftest is running",
        )];
    }
    info!("selftest: hotspot test, auto logic on hold");
    ctx.abort_running();
    ctx.mode(Mode::Selftest);
    // Running flows notice the hold at their next check (≤1 s).
    sleep(Duration::from_millis(1500)).await;
    let hotspot = ctx.cfg.hotspot_connection.clone();
    let mut steps = Vec::new();
    let wifi = ctx.net.wifi().await;
    if let Some(e) = wifi.problem() {
        warn!("selftest: {e}");
        steps.push(Step::fail("Wi-Fi", None, e));
    }
    let was_on_hotspot = ctx.on_hotspot(&wifi);
    let previous = wifi
        .connected()
        .filter(|_| !was_on_hotspot)
        .map(|n| n.ssid.clone());
    debug!(was_on_hotspot, previous = ?previous, "selftest: network before");
    steps.push(Step::pass(
        "before",
        None,
        match (&previous, was_on_hotspot) {
            (_, true) => "on the hotspot already".to_string(),
            (Some(p), _) => format!("Wi-Fi {p:?}"),
            (None, _) => "no Wi-Fi".to_string(),
        },
    ));
    let t = Instant::now();
    if tokio::time::timeout(
        Duration::from_secs(60),
        hotspot_steps(ctx, &hotspot, was_on_hotspot, &mut steps),
    )
    .await
    .is_err()
    {
        warn!("selftest: hotspot test timed out after 60 s");
        steps.push(Step::fail("hotspot test", Some(t), "timed out after 60 s"));
    }
    if was_on_hotspot {
        steps.push(Step::skip("restore", "was on the hotspot before: left on"));
    } else {
        let t = Instant::now();
        steps.push(Step::timed(
            "phone off",
            t,
            ctx.phone
                .send(Cmd::Off, Duration::from_secs(10))
                .await
                .map(|()| "sent".into()),
        ));
        match &previous {
            Some(p) => {
                let t = Instant::now();
                steps.push(Step::timed(
                    "restore",
                    t,
                    ctx.net
                        .join(p, Duration::from_secs(20))
                        .await
                        .map(|()| format!("back on {p:?}")),
                ));
            }
            None => steps.push(Step::skip("restore", "no Wi-Fi before")),
        }
    }
    ctx.hold.send_replace(false);
    let failed = steps.iter().filter(|s| s.res == Res::Fail).count();
    info!(failed, "selftest: hotspot test done, auto logic back");
    steps
}

async fn hotspot_steps(ctx: &Ctx, hotspot: &str, already: bool, steps: &mut Vec<Step>) {
    let on = Instant::now();
    let r = ctx.phone.send(Cmd::On, Duration::from_secs(10)).await;
    let failed = r.is_err();
    steps.push(Step::timed("phone on", on, r.map(|()| "sent".into())));
    if failed {
        return;
    }
    let up = ctx
        .phone
        .wait_for(Duration::from_secs(20), |s| s.hotspot)
        .await;
    steps.push(if up {
        Step::pass("phone reports hotspot up", Some(on), "since on")
    } else {
        Step::fail(
            "phone reports hotspot up",
            Some(on),
            "no hotspot flag within 20 s",
        )
    });
    info!(
        "selftest: hotspot flag {up} after {} ms",
        on.elapsed().as_millis()
    );
    if already {
        steps.push(Step::skip("join hotspot", "already connected"));
    } else {
        let t = Instant::now();
        let mut res = Err(anyhow::anyhow!("not tried"));
        for attempt in 1..=3 {
            res = ctx.net.join(hotspot, HOTSPOT_JOIN).await;
            match &res {
                Ok(()) => break,
                Err(e) => warn!("selftest: hotspot up (attempt {attempt}): {e:#}"),
            }
            rescan(ctx).await;
        }
        let failed = res.is_err();
        steps.push(Step::timed(
            "join hotspot",
            t,
            res.map(|()| format!("{hotspot:?} up")),
        ));
        if failed {
            return;
        }
    }
    let t = Instant::now();
    loop {
        let last = match net::probe().await {
            Ok(url) => {
                steps.push(Step::pass("internet", Some(t), format!("GET {url}")));
                break;
            }
            Err(e) => e,
        };
        trace!("selftest: internet check: {last:#}");
        if t.elapsed() > Duration::from_secs(15) {
            warn!("selftest: no internet over the hotspot: {last:#}");
            steps.push(Step::fail("internet", Some(t), format!("{last:#}")));
            break;
        }
        sleep(Duration::from_secs(1)).await;
    }
    info!(
        "selftest: internet check done after {} ms",
        t.elapsed().as_millis()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kde_state_serializes_snake_case() {
        for (state, name) in [
            (KdeState::Unknown, "unknown"),
            (KdeState::Ok, "ok"),
            (KdeState::NotRunning, "not_running"),
            (KdeState::Hung, "hung"),
            (KdeState::NoProviders, "no_providers"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<KdeState>(serde_json::json!(name)).unwrap(),
                state
            );
        }
    }
}
