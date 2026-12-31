//! KDE Connect engine: talks to kdeconnectd on the session bus. kdeconnectd does the protocol
//! (pairing, encryption, notifications, clipboard, files); this is only our own UI on top.
//! API: kdeconnect-kde core/daemon.h, core/device.h, plugins/*/…plugin.h (Q_SCRIPTABLE / Q_PROPERTY).

use anyhow::{Context, Result, bail};
use futures::{FutureExt, Stream, StreamExt};
use serde::Serialize;
use std::time::Duration;
use tracing::{debug, info, trace, warn};
use zbus::{Connection, Proxy};

const DEST: &str = "org.kde.kdeconnect";
const ROOT: &str = "/modules/kdeconnect";
/// kdeconnectd is a Qt GUI app: without a display it aborts (core dump). Same target as its unit's
/// `Requisite=`, which also covers starts that don't come from us.
const SESSION_TARGET: &str = "graphical-session.target";
/// Every kdeconnectd call (zbus never times out by itself; kdeconnectd can hang for days with its
/// name still on the bus). Generous: `mountAndWait` waits for the phone.
const CALL: Duration = Duration::from_secs(30);
/// Health probe: a healthy kdeconnectd answers `selfId` in milliseconds.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The user unit kdeconnectd runs in: our own build's unit + D-Bus activation file, written by
/// `laptop/kdeconnect/build` (`kdebuild`). Name must stay `app-org.kde.kdeconnect.daemon@<alnum>`
/// (portal app id, trackpad whitelist): xdg-desktop-portal's unit regex only takes `[[:alnum:]]*`
/// after `@`, a `-` makes the id `org.kde.kdeconnect.daemon@…` (no such .desktop → empty id).
pub const UNIT: &str = "app-org.kde.kdeconnect.daemon@workstationconnect.service";
/// systemctl calls (restart of a hung kdeconnectd: SIGTERM ends it, its main thread isn't needed).
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(30);

/// Qt logging rules for kdeconnectd: `kdeconnect.core` debug = discovery, link up/down, pairing,
/// plugin loading (checked against kdeconnect-kde core/: no packet bodies, those lines are
/// commented out upstream). Plugin categories (`kdeconnect.plugin.*`) stay off: clipboard and
/// notification content.
pub const QT_LOGGING_RULES: &str = "kdeconnect.core.debug=true";
/// Drop-in for the template dir, so it applies to every instance (ours: `@workstation-connect`).
const DROPIN_DIR: &str = "systemd/user/app-org.kde.kdeconnect.daemon@.service.d";
const DROPIN_FILE: &str = "workstation-connect-logging.conf";

/// Shown when kdeconnect isn't our current patched build (`kdebuild`).
pub const PATCH_HINT: &str = "run `workstation-connect kdeconnect build` \
     (patched kdeconnect: Bluetooth discovery while linked lags the trackpad ~0.5 s)";

/// kdeconnectd's state as seen by a probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ok,
    /// Name not on the session bus: not started yet; D-Bus activation starts it on first use
    /// (within a graphical session, see [`NoSession`]).
    NotRunning,
    /// On the bus but no answer within [`PROBE_TIMEOUT`].
    Hung,
}

/// kdeconnectd isn't running and can't start: no graphical session (text console, before login).
/// A normal state, not a failure; its unit starts with the session.
#[derive(Debug)]
pub struct NoSession;

impl std::fmt::Display for NoSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no graphical session ({SESSION_TARGET} not active), kdeconnectd starts with it"
        )
    }
}

impl std::error::Error for NoSession {}

pub fn no_session(e: &anyhow::Error) -> bool {
    e.is::<NoSession>()
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Phone {
    pub id: String,
    pub name: String,
    pub reachable: bool,
    pub battery: Option<i32>,
    pub charging: bool,
    /// e.g. "5G", "LTE"
    pub network: Option<String>,
    /// 0-4
    pub signal: Option<i32>,
}

/// Everything about the phone's KDE Connect device worth logging / testing.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub paired: bool,
    pub reachable: bool,
    /// Active link types as kdeconnectd names them: ["LAN"], before 26.08 ["LanLinkProvider"].
    pub providers: Vec<String>,
    /// Link summary; None on kdeconnectd releases without the property (added after 26.08).
    pub connection: Option<String>,
    /// Loaded plugin ids, sorted, e.g. "kdeconnect_mousepad".
    pub plugins: Vec<String>,
    /// D-Bus errors reading the above, verbatim (older kdeconnectd lacks some properties).
    pub errors: Vec<String>,
}

/// Plugins worth calling out: (id, what it's for). Not remotekeyboard/remotecontrol: they need
/// the phone-side receivers the app deliberately dropped (typing = scrcpy).
pub const KEY_PLUGINS: [(&str, &str); 5] = [
    ("kdeconnect_mousepad", "trackpad/mouse input"),
    ("kdeconnect_notifications", "phone notifications"),
    (
        "kdeconnect_sendnotifications",
        "laptop notifications to phone",
    ),
    ("kdeconnect_clipboard", "clipboard"),
    ("kdeconnect_ping", "ping"),
];

pub struct Kde {
    conn: Connection,
}

impl Kde {
    pub async fn connect() -> Result<Self> {
        let conn = zbus::connection::Builder::session()
            .context("session bus")?
            .method_timeout(CALL)
            .build()
            .await
            .context("session bus")?;
        Ok(Self { conn })
    }

    /// Cheap liveness check: is the name owned, and does kdeconnectd's main loop answer
    /// (`selfId`, dispatched on its main thread like every real call)? Err: the probe itself
    /// failed (bus trouble, error reply), not a verdict on kdeconnectd.
    pub async fn health(&self) -> Result<Health> {
        let t = std::time::Instant::now();
        if !self.on_bus().await? {
            debug!("kde connect: health: kdeconnectd not on the bus");
            return Ok(Health::NotRunning);
        }
        let daemon = self.proxy(ROOT.into(), "org.kde.kdeconnect.daemon").await?;
        match tokio::time::timeout(PROBE_TIMEOUT, daemon.call::<_, _, String>("selfId", &())).await
        {
            Ok(Ok(_)) => {
                trace!(
                    elapsed_ms = t.elapsed().as_millis() as u64,
                    "kde connect: health ok"
                );
                Ok(Health::Ok)
            }
            Ok(Err(e)) => Err(e).context("kdeconnectd selfId"),
            Err(_) => {
                debug!(
                    timeout_s = PROBE_TIMEOUT.as_secs(),
                    "kde connect: health: kdeconnectd on the bus but selfId unanswered"
                );
                Ok(Health::Hung)
            }
        }
    }

    async fn on_bus(&self) -> Result<bool> {
        let bus = zbus::fdo::DBusProxy::new(&self.conn)
            .await
            .context("dbus proxy")?;
        let name = zbus::names::BusName::try_from(DEST).expect("valid bus name");
        tokio::time::timeout(PROBE_TIMEOUT, bus.name_has_owner(name))
            .await
            .context("dbus NameHasOwner: no answer from the bus")?
            .context("dbus NameHasOwner")
    }

    async fn session_target_state(&self) -> Result<String> {
        const SYSTEMD: &str = "org.freedesktop.systemd1";
        let manager = Proxy::new(
            &self.conn,
            SYSTEMD,
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        )
        .await?;
        let path: zbus::zvariant::OwnedObjectPath =
            manager.call("LoadUnit", &(SESSION_TARGET,)).await?;
        let unit = zbus::proxy::Builder::<Proxy<'static>>::new(&self.conn)
            .destination(SYSTEMD)?
            .path(path)?
            .interface("org.freedesktop.systemd1.Unit")?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        Ok(unit.get_property("ActiveState").await?)
    }

    /// Every call to kdeconnectd D-Bus-activates it when it isn't running: [`NoSession`] instead
    /// when that start is bound to fail.
    async fn ensure_startable(&self) -> Result<()> {
        if self.on_bus().await? {
            return Ok(());
        }
        match self.session_target_state().await {
            Ok(state) if state == "active" => Ok(()),
            Ok(state) => {
                trace!(%state, "kde connect: kdeconnectd not running, {SESSION_TARGET} not active");
                Err(NoSession.into())
            }
            Err(e) => {
                debug!(
                    "kde connect: {SESSION_TARGET} state unknown: {e:#}, calling kdeconnectd anyway"
                );
                Ok(())
            }
        }
    }

    async fn proxy(&self, path: String, iface: &'static str) -> Result<Proxy<'static>> {
        self.ensure_startable().await?;
        Ok(Proxy::new(&self.conn, DEST, path, iface).await?)
    }

    async fn device(
        &self,
        id: &str,
        plugin: Option<&str>,
        iface: &'static str,
    ) -> Result<Proxy<'static>> {
        let mut path = format!("{ROOT}/devices/{id}");
        if let Some(p) = plugin {
            path.push('/');
            path.push_str(p);
        }
        self.proxy(path, iface).await
    }

    /// What the kdeconnectd process is stuck on, for the log before a restart: pid and per
    /// thread name, state and kernel wait channel (e.g. `kdeconnectd S futex_wait_queue`).
    pub async fn hung_details(&self) -> String {
        let pid = async {
            let bus = zbus::fdo::DBusProxy::new(&self.conn).await?;
            let name = zbus::names::BusName::try_from(DEST).expect("valid bus name");
            Ok::<u32, zbus::Error>(bus.get_connection_unix_process_id(name).await?)
        };
        let pid = match tokio::time::timeout(PROBE_TIMEOUT, pid).await {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return format!("pid unknown: {e}"),
            Err(_) => return "pid unknown: no answer from the bus".into(),
        };
        let read = |p: std::path::PathBuf| {
            std::fs::read_to_string(p)
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "?".into())
        };
        let mut threads = Vec::new();
        match std::fs::read_dir(format!("/proc/{pid}/task")) {
            Ok(dir) => {
                for t in dir.flatten() {
                    let state = read(t.path().join("stat"));
                    // stat: "tid (comm) S ...": state is the field after the closing paren.
                    let state = state
                        .rsplit_once(')')
                        .and_then(|(_, rest)| rest.split_whitespace().next())
                        .unwrap_or("?")
                        .to_string();
                    threads.push(format!(
                        "{} {state} {}",
                        read(t.path().join("comm")),
                        read(t.path().join("wchan"))
                    ));
                }
            }
            Err(e) => return format!("pid {pid}: threads unreadable: {e}"),
        }
        threads.sort();
        format!("pid {pid}, threads: {}", threads.join(", "))
    }

    /// Paired device ids.
    pub async fn paired(&self) -> Result<Vec<String>> {
        let daemon = self.proxy(ROOT.into(), "org.kde.kdeconnect.daemon").await?;
        let r: Result<Vec<String>> = daemon
            .call("devices", &(false, true))
            .await
            .map_err(Into::into);
        r.map_err(|e| {
            let hint = if timed_out(&e) {
                "kdeconnectd not answering (hung? the daemon restarts it)"
            } else {
                "kdeconnectd not running? (kdeconnectd / kdeconnect-indicator)"
            };
            e.context(hint)
        })
    }

    /// Reachable but unpaired devices as "name (id)": tells "phone not visible" apart from
    /// "visible, pairing missing" (e.g. after a fresh app install with a new device id).
    async fn unpaired_reachable(&self) -> Result<Vec<String>> {
        let daemon = self.proxy(ROOT.into(), "org.kde.kdeconnect.daemon").await?;
        let ids: Vec<String> = daemon
            .call("devices", &(true, false))
            .await
            .context("kdeconnectd devices")?;
        let mut out = Vec::new();
        for id in ids {
            let dev = self.device(&id, None, "org.kde.kdeconnect.device").await?;
            if dev.get_property::<bool>("isPaired").await.unwrap_or(false) {
                continue;
            }
            let name: String = dev.get_property("name").await.unwrap_or_default();
            out.push(format!("{name} ({id})"));
        }
        Ok(out)
    }

    /// The phone: `want` (device id or name) if set, else the first paired smartphone/tablet.
    pub async fn find_phone(&self, want: Option<&str>) -> Result<String> {
        if let Some(id) = self.paired_phone(want).await? {
            return Ok(id);
        }
        match want {
            Some(w) => bail!("no paired KDE Connect device '{w}'"),
            None => {
                let seen = match self.unpaired_reachable().await {
                    Ok(v) if v.is_empty() => {
                        "phone not visible to KDE Connect either (same network? app running?)"
                            .into()
                    }
                    Ok(v) => format!("visible but unpaired: {}", v.join(", ")),
                    Err(e) => {
                        format!("unpaired devices unknown: {e:#}")
                    }
                };
                debug!(%seen, "kde connect: no paired phone");
                bail!("no paired phone in KDE Connect: pair it from the phone app first; {seen}")
            }
        }
    }

    /// Yields whenever something [`Self::phone`] reports may have changed, incl. kdeconnectd (re)starting.
    pub async fn phone_changes(&self) -> Result<impl Stream<Item = ()> + Unpin + use<>> {
        let signals = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(DEST)?
            .path_namespace(ROOT)?
            .build();
        let owner = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg(0, DEST)?
            .build();
        let signals = zbus::MessageStream::for_match_rule(signals, &self.conn, None)
            .await
            .context("watch kdeconnectd signals")?;
        let owner = zbus::MessageStream::for_match_rule(owner, &self.conn, None)
            .await
            .context("watch kdeconnectd's bus name")?;
        Ok(futures::stream::select(signals, owner).filter_map(|msg| {
            let relevant = msg.is_ok_and(|m| {
                m.header()
                    .member()
                    .is_some_and(|name| changes_phone(name.as_str()))
            });
            std::future::ready(relevant.then_some(()))
        }))
    }

    /// Like [`Self::find_phone`], but None instead of an error when no such device is paired.
    pub async fn paired_phone(&self, want: Option<&str>) -> Result<Option<String>> {
        let ids = self.paired().await?;
        for id in &ids {
            let dev = self.device(id, None, "org.kde.kdeconnect.device").await?;
            let name: String = dev.get_property("name").await.unwrap_or_else(|e| {
                debug!("kde connect: {id}: name unreadable: {e}");
                String::new()
            });
            let kind: String = dev.get_property("type").await.unwrap_or_else(|e| {
                debug!("kde connect: {id}: type unreadable: {e}");
                String::new()
            });
            let hit = match want {
                Some(w) => w == id || w == name,
                None => kind == "smartphone" || kind == "phone" || kind == "tablet",
            };
            trace!(%id, %name, %kind, hit, "kde connect: paired device");
            if hit {
                return Ok(Some(id.clone()));
            }
        }
        debug!(paired = ids.len(), want = ?want, "kde connect: no matching device");
        Ok(None)
    }

    pub async fn phone(&self, id: &str) -> Result<Phone> {
        let dev = self.device(id, None, "org.kde.kdeconnect.device").await?;
        let reachable: bool = dev.get_property("isReachable").await?;
        let name: String = dev.get_property("name").await?;
        let (mut battery, mut charging, mut network, mut signal) = (None, false, None, None);
        if reachable {
            // Plugin objects only exist while the plugin is loaded: missing = unknown, not an error.
            // Read on every change (waybar): trace only.
            match self
                .device(id, Some("battery"), "org.kde.kdeconnect.device.battery")
                .await
            {
                Ok(b) => {
                    battery = b
                        .get_property::<i32>("charge")
                        .await
                        .map_err(|e| trace!("kde connect: battery charge: {e}"))
                        .ok()
                        .filter(|c| *c >= 0);
                    charging = b
                        .get_property("isCharging")
                        .await
                        .map_err(|e| trace!("kde connect: battery isCharging: {e}"))
                        .unwrap_or(false);
                }
                Err(e) => trace!("kde connect: battery plugin not loaded: {e:#}"),
            }
            match self
                .device(
                    id,
                    Some("connectivity_report"),
                    "org.kde.kdeconnect.device.connectivity_report",
                )
                .await
            {
                Ok(c) => {
                    network = c
                        .get_property::<String>("cellularNetworkType")
                        .await
                        .map_err(|e| trace!("kde connect: cellularNetworkType: {e}"))
                        .ok()
                        .filter(|s| !s.is_empty());
                    signal = c
                        .get_property::<i32>("cellularNetworkStrength")
                        .await
                        .map_err(|e| trace!("kde connect: cellularNetworkStrength: {e}"))
                        .ok()
                        .filter(|s| *s >= 0);
                }
                Err(e) => trace!("kde connect: connectivity_report plugin not loaded: {e:#}"),
            }
        }
        Ok(Phone {
            id: id.into(),
            name,
            reachable,
            battery,
            charging,
            network,
            signal,
        })
    }

    pub async fn device_info(&self, id: &str) -> Result<DeviceInfo> {
        let dev = self.device(id, None, "org.kde.kdeconnect.device").await?;
        let mut errors = Vec::new();
        let mut note = |what: &str, e: zbus::Error| errors.push(format!("{what}: {e}"));
        let name: String = dev.get_property("name").await?;
        let reachable: bool = dev.get_property("isReachable").await?;
        let paired = dev
            .get_property::<bool>("isPaired")
            .await
            .unwrap_or_else(|e| {
                note("isPaired", e);
                false
            });
        let providers = dev
            .get_property::<Vec<String>>("activeProviderNames")
            .await
            .unwrap_or_else(|e| {
                note("activeProviderNames", e);
                vec![]
            });
        let connection = match dev.get_property::<String>("connectionDescription").await {
            Ok(c) => Some(c),
            // Only on kdeconnect-kde master (d03d131b8), not in 26.08.x releases.
            Err(zbus::Error::FDO(e)) if matches!(*e, zbus::fdo::Error::UnknownProperty(_)) => {
                debug!("kdeconnectd has no connectionDescription property, skipping");
                None
            }
            Err(e) => {
                note("connectionDescription", e);
                None
            }
        };
        let mut plugins = dev
            .call::<_, _, Vec<String>>("loadedPlugins", &())
            .await
            .unwrap_or_else(|e| {
                note("loadedPlugins", e);
                vec![]
            });
        plugins.sort();
        Ok(DeviceInfo {
            id: id.into(),
            name,
            paired,
            reachable,
            providers,
            connection,
            plugins,
            errors,
        })
    }

    /// KDE Connect ping: a notification on the phone.
    pub async fn ping(&self, id: &str, message: &str) -> Result<()> {
        let p = self
            .device(id, Some("ping"), "org.kde.kdeconnect.device.ping")
            .await?;
        p.call::<_, _, ()>("sendPing", &(message,))
            .await
            .context("ping plugin sendPing")?;
        info!(device = id, "kde connect: ping sent");
        Ok(())
    }

    /// `kind` only for the log (`clip.rs`; "unknown" if it couldn't be read). kdeconnectd returns
    /// nothing and drops types the phone doesn't advertise: callers check [`crate::clip::Kind::sendable`].
    /// Content never logged (privacy).
    pub async fn send_clipboard(&self, id: &str, kind: &str) -> Result<()> {
        let p = self
            .device(id, Some("clipboard"), "org.kde.kdeconnect.device.clipboard")
            .await?;
        p.call::<_, _, ()>("sendClipboard", &()).await?;
        info!(device = id, kind, "kde connect: clipboard sent");
        Ok(())
    }

    /// Files as file:// URLs, or http(s) links (opened on the phone). Only the count is logged.
    pub async fn share(&self, id: &str, urls: Vec<String>) -> Result<()> {
        let p = self
            .device(id, Some("share"), "org.kde.kdeconnect.device.share")
            .await?;
        let n = urls.len();
        p.call::<_, _, ()>("shareUrls", &(urls,)).await?;
        info!(device = id, files = n, "kde connect: shared");
        Ok(())
    }

    /// Mounts the phone over sftp; returns the mount point.
    pub async fn mount(&self, id: &str) -> Result<String> {
        let p = self
            .device(id, Some("sftp"), "org.kde.kdeconnect.device.sftp")
            .await?;
        let t = std::time::Instant::now();
        let ok: bool = p.call("mountAndWait", &()).await?;
        if !ok {
            let err: String = p.call("getMountError", &()).await.unwrap_or_else(|e| {
                debug!("kde connect: getMountError: {e}");
                String::new()
            });
            bail!("mount failed: {err} (allow file access in the phone app)");
        }
        let dir: String = p.call("mountPoint", &()).await?;
        info!(
            device = id,
            elapsed_ms = t.elapsed().as_millis() as u64,
            "kde connect: mounted at {dir}"
        );
        Ok(dir)
    }
}

impl Kde {
    pub async fn set_plugin(&self, id: &str, plugin: &str, on: bool) -> Result<()> {
        let dev = self.device(id, None, "org.kde.kdeconnect.device").await?;
        dev.call::<_, _, ()>("setPluginEnabled", &(plugin, on))
            .await?;
        info!(device = id, plugin, on, "kde connect: plugin set");
        Ok(())
    }

    /// kdeconnectd sends `pair: false` to the phone (only while it's reachable, so its app drops
    /// the pairing too) and forgets the device's certificate.
    pub async fn unpair(&self, id: &str) -> Result<()> {
        let dev = self.device(id, None, "org.kde.kdeconnect.device").await?;
        dev.call::<_, _, ()>("unpair", &())
            .await
            .context("kdeconnectd unpair")?;
        info!(device = id, "kde connect: unpaired");
        Ok(())
    }

    pub async fn reachable(&self, id: &str) -> Result<bool> {
        let dev = self.device(id, None, "org.kde.kdeconnect.device").await?;
        dev.get_property("isReachable")
            .await
            .context("kdeconnectd isReachable")
    }

    /// Link providers as (id, enabled), e.g. ("bluetooth", true).
    pub async fn link_providers(&self) -> Result<Vec<(String, bool)>> {
        let daemon = self.proxy(ROOT.into(), "org.kde.kdeconnect.daemon").await?;
        let lines: Vec<String> = daemon.call("linkProviders", &()).await?;
        Ok(lines.iter().filter_map(|l| parse_provider(l)).collect())
    }

    pub async fn set_link_provider(&self, provider: &str, on: bool) -> Result<()> {
        let daemon = self.proxy(ROOT.into(), "org.kde.kdeconnect.daemon").await?;
        daemon
            .call::<_, _, ()>("setLinkProviderState", &(provider, on))
            .await?;
        debug!(provider, on, "kde connect: link provider set");
        Ok(())
    }
}

/// Custom devices: addresses kdeconnectd sends its UDP identity to besides the LAN broadcast
/// (`Q_PROPERTY customDevices` on `org.kde.kdeconnect.daemon`, exported via
/// ExportScriptableContents; kdeconnectd persists it in its config).
impl Kde {
    /// Uncached: kdeconnectd (Qt) doesn't emit PropertiesChanged, a cached value goes stale.
    async fn daemon_uncached(&self) -> Result<Proxy<'static>> {
        self.ensure_startable().await?;
        Ok(zbus::proxy::Builder::<Proxy<'static>>::new(&self.conn)
            .destination(DEST)?
            .path(ROOT)?
            .interface("org.kde.kdeconnect.daemon")?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?)
    }

    pub async fn custom_devices(&self) -> Result<Vec<String>> {
        let daemon = self.daemon_uncached().await?;
        daemon
            .get_property::<Vec<String>>("customDevices")
            .await
            .context("kdeconnectd customDevices")
    }

    /// kdeconnectd saves the list and, when it changed, runs forceOnNetworkChange itself.
    pub async fn set_custom_devices(&self, list: &[String]) -> Result<()> {
        let daemon = self.daemon_uncached().await?;
        daemon
            .set_property("customDevices", list.to_vec())
            .await
            .context("kdeconnectd set customDevices")?;
        info!(?list, "kde connect: custom devices set");
        Ok(())
    }

    /// Re-announce on every link provider: LAN sends its UDP identity to the broadcast address
    /// and every custom device (debounced by kdeconnectd); Bluetooth only re-checks its server.
    pub async fn force_network_change(&self) -> Result<()> {
        let daemon = self.proxy(ROOT.into(), "org.kde.kdeconnect.daemon").await?;
        daemon
            .call::<_, _, ()>("forceOnNetworkChange", &())
            .await
            .context("kdeconnectd forceOnNetworkChange")?;
        debug!("kde connect: forceOnNetworkChange");
        Ok(())
    }
}

/// Executable of the process owning kdeconnectd's bus name; None when the name has no owner.
pub async fn daemon_exe(kde: &Kde) -> Result<Option<std::path::PathBuf>> {
    let dbus = zbus::fdo::DBusProxy::new(&kde.conn)
        .await
        .context("org.freedesktop.DBus proxy")?;
    let name = zbus::names::BusName::try_from(DEST).context("bus name")?;
    let pid = match dbus.get_connection_unix_process_id(name).await {
        Ok(pid) => pid,
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => return Ok(None),
        Err(e) => return Err(e).context("GetConnectionUnixProcessID org.kde.kdeconnect"),
    };
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .with_context(|| format!("/proc/{pid}/exe"))?;
    debug!(pid, exe = %exe.display(), "kde connect: bus name owner");
    Ok(Some(exe))
}

/// One change comes as several signals.
const CHANGE_SETTLE: Duration = Duration::from_millis(300);
const RECONNECT: Duration = Duration::from_secs(5);

/// A connection with its [`Kde::phone_changes`]. Drop it after an error: the bus or kdeconnectd
/// may have restarted.
pub struct Watched {
    pub kde: Kde,
    changes: Box<dyn Stream<Item = ()> + Send + Unpin>,
}

impl Watched {
    /// Connects unless `slot` has one. Subscribed before anything is read, so no change is missed.
    pub async fn get(slot: &mut Option<Self>) -> Result<&mut Self> {
        if slot.is_none() {
            let kde = Kde::connect().await?;
            let changes = Box::new(kde.phone_changes().await?);
            *slot = Some(Self { kde, changes });
        }
        Ok(slot.as_mut().expect("set above"))
    }

    /// Returns after a change, or after `at_most`: a change kdeconnectd sent no signal for.
    pub async fn changed(&mut self, at_most: Duration) {
        match tokio::time::timeout(at_most, self.changes.next()).await {
            Ok(Some(())) => {
                tokio::time::sleep(CHANGE_SETTLE).await;
                while let Some(Some(())) = self.changes.next().now_or_never() {}
            }
            // Stream ended: the bus is gone, the next read fails and reconnects.
            Ok(None) => tokio::time::sleep(RECONNECT).await,
            Err(_) => trace!("kde connect: no change signal, refreshing"),
        }
    }
}

/// Signals after which [`Kde::phone`] or [`Kde::find_phone`] can answer differently. The rest
/// (notifications, conversations, media) is frequent and irrelevant.
fn changes_phone(signal: &str) -> bool {
    matches!(
        signal,
        "refreshed"
            | "reachableChanged"
            | "nameChanged"
            | "typeChanged"
            | "pairStateChanged"
            | "pluginsChanged"
            | "deviceAdded"
            | "deviceRemoved"
            | "deviceVisibilityChanged"
            | "deviceListChanged"
            | "NameOwnerChanged"
    )
}

/// A kdeconnectd call ran into the [`CALL`] timeout (kdeconnectd possibly hung).
pub fn timed_out(e: &anyhow::Error) -> bool {
    e.chain().any(|c| match c.downcast_ref::<zbus::Error>() {
        Some(zbus::Error::InputOutput(io)) => io.kind() == std::io::ErrorKind::TimedOut,
        _ => false,
    })
}

pub(crate) async fn systemctl(args: &[&str]) -> Result<(bool, String)> {
    let out = tokio::time::timeout(
        SYSTEMCTL_TIMEOUT,
        tokio::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .with_context(|| {
        format!(
            "systemctl --user {}: no result in {} s",
            args.join(" "),
            SYSTEMCTL_TIMEOUT.as_secs()
        )
    })?
    .with_context(|| format!("systemctl --user {}", args.join(" ")))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok((out.status.success(), text.trim().to_string()))
}

/// Is kdeconnectd's unit active? Hung kdeconnectd outside it (bare `kdeconnectd`) can't be
/// restarted through it: starting the unit would only add a second instance.
pub async fn unit_active() -> Result<bool> {
    Ok(systemctl(&["is-active", "--quiet", UNIT]).await?.0)
}

/// Restarts kdeconnectd's unit (it then reconnects to the phone by itself).
pub async fn restart() -> Result<()> {
    let t = std::time::Instant::now();
    let (ok, out) = systemctl(&["restart", UNIT]).await?;
    if !ok {
        bail!("systemctl --user restart {UNIT}: {out}");
    }
    info!(
        unit = UNIT,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "kde connect: kdeconnectd restarted"
    );
    Ok(())
}

/// Like [`restart`], but leaves a stopped unit alone. Also restarts one that is still starting
/// (`is-active` calls that inactive): it may have read its unit before a daemon-reload.
pub async fn restart_if_started() -> Result<()> {
    let (ok, out) = systemctl(&["try-restart", UNIT]).await?;
    if !ok {
        bail!("systemctl --user try-restart {UNIT}: {out}");
    }
    info!(unit = UNIT, "kde connect: kdeconnectd restarted if it was running or starting");
    Ok(())
}

pub fn logging_dropin_path() -> std::path::PathBuf {
    crate::config::xdg_config()
        .join(DROPIN_DIR)
        .join(DROPIN_FILE)
}

pub fn logging_dropin() -> String {
    format!(
        "# Written by workstation-connect: kdeconnectd connection/pairing lifecycle in the\n\
         # journal (uploaded with the laptop logs). kdeconnect.core only: no packet or plugin content.\n\
         [Service]\n\
         Environment=QT_LOGGING_RULES={QT_LOGGING_RULES}\n"
    )
}

/// Writes the kdeconnectd logging drop-in and reloads systemd if it changed. Returns whether it
/// changed (kdeconnectd picks it up on its next start).
pub async fn ensure_logging_dropin() -> Result<bool> {
    let path = logging_dropin_path();
    let want = logging_dropin();
    match std::fs::read_to_string(&path) {
        Ok(have) if have == want => {
            debug!(path = %path.display(), "kde connect: logging drop-in up to date");
            return Ok(false);
        }
        Ok(_) => debug!(path = %path.display(), "kde connect: logging drop-in outdated"),
        Err(e) => debug!(path = %path.display(), "kde connect: logging drop-in: {e}"),
    }
    let dir = path.parent().expect("has a parent");
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    std::fs::write(&path, want).with_context(|| format!("write {}", path.display()))?;
    info!(path = %path.display(), "kde connect: logging drop-in written");
    let (ok, out) = systemctl(&["daemon-reload"]).await?;
    if !ok {
        bail!("systemctl --user daemon-reload: {out}");
    }
    Ok(true)
}

/// File name of the providers pause disabled, in [`crate::config::state_dir`].
pub const PAUSED_PROVIDERS_FILE: &str = "kde-paused-providers";
/// Enabled on resume / repair when no remembered list exists. Never `loopback` (test-only
/// provider, off by default in kdeconnectd).
pub const DEFAULT_PROVIDERS: [&str; 2] = ["lan", "bluetooth"];
const LOOPBACK: &str = "loopback";

/// Where pause remembers the providers it disabled. State dir, not XDG_RUNTIME_DIR: kdeconnectd
/// keeps disabled providers in its own config across reboots, so the list must survive them too.
pub fn paused_providers_path() -> std::path::PathBuf {
    crate::config::state_dir().join(PAUSED_PROVIDERS_FILE)
}

/// Before the list moved to the state dir: XDG_RUNTIME_DIR (tmpfs, lost on reboot). Still read on
/// resume (and removed) so a laptop paused on an older build resumes correctly.
pub fn legacy_paused_providers_path(runtime: &std::path::Path) -> std::path::PathBuf {
    runtime.join("workstation-connect-paused-providers")
}

fn runtime_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Any link provider on besides loopback (loopback alone can't reach the phone).
pub fn any_provider_enabled(providers: &[(String, bool)]) -> bool {
    providers.iter().any(|(id, on)| *on && id != LOOPBACK)
}

/// Providers to enable on resume / repair. Remembered list: those of it kdeconnectd has and has
/// off. No list: [`DEFAULT_PROVIDERS`] it has, only when no provider is on at all (a resume
/// without a pause must not turn on providers the user switched off). Only ids kdeconnectd
/// lists: `setLinkProviderState` with an unknown id dereferences null in release builds.
pub fn providers_to_enable(
    remembered: Option<&[String]>,
    current: &[(String, bool)],
) -> Vec<String> {
    let off = |id: &str| current.iter().any(|(c, on)| c == id && !on);
    match remembered {
        Some(list) if !list.is_empty() => list.iter().filter(|id| off(id)).cloned().collect(),
        _ if any_provider_enabled(current) => Vec::new(),
        _ => DEFAULT_PROVIDERS
            .iter()
            .filter(|id| off(id))
            .map(|id| id.to_string())
            .collect(),
    }
}

fn parse_remembered(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Remembered list from the first of `paths` that exists, plus every existing file (all removed
/// after a successful resume). Unreadable file: warned, skipped.
fn read_remembered(paths: &[std::path::PathBuf]) -> (Option<Vec<String>>, Vec<std::path::PathBuf>) {
    let mut list = None;
    let mut found = Vec::new();
    for path in paths {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                found.push(path.clone());
                if list.is_none() {
                    debug!(path = %path.display(), "kde connect: remembered link providers found");
                    list = Some(parse_remembered(&text));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(
                    path = %path.display(),
                    "kde connect: remembered link providers unreadable, ignoring: {e}"
                );
                found.push(path.clone());
            }
        }
    }
    (list, found)
}

/// Serializes pause, resume and the watchdog's provider repair: each reads the providers and
/// then flips them, interleaving would remember or restore the wrong set.
pub static PROVIDER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Pause = KDE Connect fully off too: disables every enabled link provider and remembers which
/// ones ([`paused_providers_path`], survives daemon restarts and reboots); resume re-enables
/// those, or [`DEFAULT_PROVIDERS`] when the list is gone. Callers hold [`PROVIDER_LOCK`].
pub async fn pause_sync(on: bool) -> Result<()> {
    let kde = Kde::connect().await?;
    if on {
        let enabled: Vec<String> = kde
            .link_providers()
            .await?
            .into_iter()
            .filter(|(_, e)| *e)
            .map(|(id, _)| id)
            .collect();
        if enabled.is_empty() {
            debug!("kde connect: pause: no link provider enabled, keeping the remembered list");
            return Ok(()); // already paused (or nothing on): keep the remembered list
        }
        let path = paused_providers_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&path, enabled.join("\n"))
            .with_context(|| format!("write {}", path.display()))?;
        info!("kde connect: pause: disabling link providers {enabled:?}");
        for id in &enabled {
            kde.set_link_provider(id, false).await?;
        }
    } else {
        restore_providers(&kde, "resume").await?;
    }
    Ok(())
}

/// Resume / repair: enables [`providers_to_enable`], then drops the remembered list (current and
/// legacy path). Returns what it enabled. Callers hold [`PROVIDER_LOCK`].
pub async fn restore_providers(kde: &Kde, why: &str) -> Result<Vec<String>> {
    let current = kde.link_providers().await?;
    let paths = [
        paused_providers_path(),
        legacy_paused_providers_path(&runtime_dir()),
    ];
    let (remembered, files) = read_remembered(&paths);
    let enable = providers_to_enable(remembered.as_deref(), &current);
    match (&remembered, enable.is_empty()) {
        (Some(list), _) => {
            info!("kde connect: {why}: enabling link providers {enable:?} (remembered {list:?})")
        }
        (None, true) => debug!(
            "kde connect: {why}: no remembered link providers, already on: {:?}",
            current
                .iter()
                .filter(|(_, on)| *on)
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        ),
        (None, false) => warn!(
            "kde connect: {why}: no remembered link providers ({} missing) and none on: \
             enabling defaults {enable:?}",
            paths[0].display()
        ),
    }
    for id in &enable {
        kde.set_link_provider(id, true).await?;
    }
    for f in files {
        match std::fs::remove_file(&f) {
            Ok(()) => debug!(path = %f.display(), "kde connect: remembered link providers removed"),
            Err(e) => {
                warn!(path = %f.display(), "kde connect: remove remembered link providers: {e}")
            }
        }
    }
    Ok(enable)
}

/// `["LanLinkProvider"] (description)`, without the description where kdeconnectd lacks it.
pub fn links(d: &DeviceInfo) -> String {
    match d.connection.as_deref() {
        Some(c) if !c.is_empty() => format!("{:?} ({c})", d.providers),
        _ => format!("{:?}", d.providers),
    }
}

/// One of the device's active links is LAN. Case-insensitive: "LAN", "LanLinkProvider" in older releases.
pub fn has_lan_link(providers: &[String]) -> bool {
    providers
        .iter()
        .any(|p| p.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("lan")))
}

/// Log lines for a change of the phone's KDE Connect device (all of it when `prev` is None).
pub fn describe_change(prev: Option<&DeviceInfo>, new: &DeviceInfo) -> Vec<String> {
    let Some(p) = prev.filter(|p| p.id == new.id) else {
        let mut l = vec![format!(
            "kde connect: {} ({}) paired={} reachable={} links={} plugins={:?}",
            new.name,
            new.id,
            new.paired,
            new.reachable,
            links(new),
            new.plugins
        )];
        l.extend(new.errors.iter().map(|e| format!("kde connect: D-Bus {e}")));
        return l;
    };
    let mut l = Vec::new();
    if p.paired != new.paired {
        l.push(format!("kde connect: {} paired={}", new.name, new.paired));
    }
    if p.reachable != new.reachable
        || p.providers != new.providers
        || p.connection != new.connection
    {
        l.push(format!(
            "kde connect: {} reachable={} links={}",
            new.name,
            new.reachable,
            links(new)
        ));
    }
    let added: Vec<_> = new
        .plugins
        .iter()
        .filter(|x| !p.plugins.contains(x))
        .collect();
    let removed: Vec<_> = p
        .plugins
        .iter()
        .filter(|x| !new.plugins.contains(x))
        .collect();
    if !added.is_empty() || !removed.is_empty() {
        l.push(format!(
            "kde connect: {} plugins loaded {added:?}, unloaded {removed:?}",
            new.name
        ));
    }
    l.extend(
        new.errors
            .iter()
            .filter(|e| !p.errors.contains(e))
            .map(|e| format!("kde connect: D-Bus {e}")),
    );
    l
}

/// "Bluetooth|bluetooth|enabled" → ("bluetooth", true)
fn parse_provider(line: &str) -> Option<(String, bool)> {
    let mut parts = line.split('|');
    let (_name, id, state) = (parts.next()?, parts.next()?, parts.next()?);
    Some((id.to_string(), state == "enabled"))
}

/// Sets `key=value` in the [General] section of a QSettings INI file (kdeconnectd plugin config).
pub fn set_ini(text: &str, key: &str, value: &str) -> String {
    let mut out = Vec::new();
    let (mut in_general, mut seen_general, mut done) = (false, false, false);
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            if in_general && !done {
                out.push(format!("{key}={value}"));
                done = true;
            }
            in_general = t == "[General]";
            seen_general |= in_general;
        } else if in_general && t.split('=').next().map(str::trim) == Some(key) {
            out.push(format!("{key}={value}"));
            done = true;
            continue;
        }
        out.push(line.to_string());
    }
    if !done {
        if !seen_general {
            out.push("[General]".into());
        }
        out.push(format!("{key}={value}"));
    }
    out.join("\n") + "\n"
}

/// file:// URL for a local path (absolute), percent-encoding what URLs can't hold.
pub fn file_url(path: &std::path::Path) -> Result<String> {
    let abs = std::path::absolute(path)?;
    let mut out = String::from("file://");
    for b in abs.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_phone_signals_refresh() {
        assert!(changes_phone("refreshed"));
        assert!(changes_phone("NameOwnerChanged"));
        assert!(!changes_phone("notificationPosted"));
        assert!(!changes_phone("conversationUpdated"));
    }

    #[test]
    fn parses_providers() {
        assert_eq!(
            parse_provider("Bluetooth|bluetooth|disabled"),
            Some(("bluetooth".into(), false))
        );
        assert_eq!(parse_provider("garbage"), None);
    }

    fn providers(list: &[(&str, bool)]) -> Vec<(String, bool)> {
        list.iter().map(|(id, on)| (id.to_string(), *on)).collect()
    }

    #[test]
    fn resume_enables_remembered_providers() {
        let current = providers(&[("bluetooth", false), ("lan", false), ("loopback", false)]);
        let remembered = vec!["lan".to_string(), "gone".to_string()];
        // Unknown ids never reach setLinkProviderState.
        assert_eq!(providers_to_enable(Some(&remembered), &current), ["lan"]);
        let current = providers(&[("bluetooth", false), ("lan", true)]);
        assert!(providers_to_enable(Some(&remembered), &current).is_empty());
    }

    #[test]
    fn resume_without_list_falls_back_to_defaults() {
        let all_off = providers(&[("bluetooth", false), ("lan", false), ("loopback", false)]);
        assert_eq!(providers_to_enable(None, &all_off), ["lan", "bluetooth"]);
        assert_eq!(
            providers_to_enable(Some(&[]), &all_off),
            ["lan", "bluetooth"]
        );
        // Only providers this kdeconnectd has.
        let lan_only = providers(&[("lan", false)]);
        assert_eq!(providers_to_enable(None, &lan_only), ["lan"]);
        // Loopback alone doesn't count as on.
        let loopback_on = providers(&[("bluetooth", false), ("lan", false), ("loopback", true)]);
        assert!(!any_provider_enabled(&loopback_on));
        assert_eq!(
            providers_to_enable(None, &loopback_on),
            ["lan", "bluetooth"]
        );
        // Something real on: a user choice, leave it.
        let bt_on = providers(&[("bluetooth", true), ("lan", false)]);
        assert!(any_provider_enabled(&bt_on));
        assert!(providers_to_enable(None, &bt_on).is_empty());
    }

    #[test]
    fn remembered_list_prefers_state_dir_then_legacy() {
        let dir = std::env::temp_dir().join(format!("wsc-paused-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join(PAUSED_PROVIDERS_FILE);
        let legacy = legacy_paused_providers_path(&dir);
        let paths = [state.clone(), legacy.clone()];
        assert_eq!(read_remembered(&paths), (None, vec![]));
        std::fs::write(&legacy, "bluetooth\nlan\n").unwrap();
        assert_eq!(
            read_remembered(&paths),
            (
                Some(vec!["bluetooth".into(), "lan".into()]),
                vec![legacy.clone()]
            )
        );
        std::fs::write(&state, "lan").unwrap();
        assert_eq!(
            read_remembered(&paths),
            (Some(vec!["lan".into()]), vec![state, legacy])
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paused_providers_live_in_state_dir() {
        assert!(paused_providers_path().starts_with(crate::config::state_dir()));
        assert_eq!(
            legacy_paused_providers_path(std::path::Path::new("/run/user/1000")),
            std::path::Path::new("/run/user/1000/workstation-connect-paused-providers")
        );
    }

    fn info() -> DeviceInfo {
        DeviceInfo {
            id: "abc".into(),
            name: "Pixel 9".into(),
            paired: true,
            reachable: true,
            providers: vec!["LanLinkProvider".into()],
            connection: Some("Connected via LAN".into()),
            plugins: vec!["kdeconnect_mousepad".into(), "kdeconnect_ping".into()],
            errors: vec![],
        }
    }

    #[test]
    fn finds_the_lan_link() {
        let has = |p: &[&str]| has_lan_link(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(has(&["LAN"]));
        assert!(has(&["LanLinkProvider"]));
        assert!(has(&["Bluetooth (beta)", "LAN"]));
        assert!(!has(&["Bluetooth (beta)"]));
        assert!(!has(&[]));
    }

    #[test]
    fn describes_kde_changes() {
        let a = info();
        assert_eq!(describe_change(None, &a).len(), 1);
        assert!(describe_change(Some(&a), &a).is_empty());
        let mut b = a.clone();
        b.reachable = false;
        b.providers.clear();
        b.plugins = vec!["kdeconnect_ping".into(), "kdeconnect_clipboard".into()];
        let l = describe_change(Some(&a), &b);
        assert_eq!(l.len(), 2, "{l:?}");
        assert!(l[0].contains("reachable=false links=[]"), "{l:?}");
        assert!(
            l[1].contains("loaded [\"kdeconnect_clipboard\"], unloaded [\"kdeconnect_mousepad\"]"),
            "{l:?}"
        );
    }

    #[test]
    fn edits_ini() {
        assert_eq!(
            set_ini("", "incoming_path", "/x"),
            "[General]\nincoming_path=/x\n"
        );
        assert_eq!(
            set_ini(
                "[General]\nincoming_path=/old\nfoo=1\n",
                "incoming_path",
                "/x"
            ),
            "[General]\nincoming_path=/x\nfoo=1\n"
        );
        assert_eq!(
            set_ini("[General]\nfoo=1\n[Other]\na=b\n", "incoming_path", "/x"),
            "[General]\nfoo=1\nincoming_path=/x\n[Other]\na=b\n"
        );
    }

    #[test]
    fn encodes_file_urls() {
        assert_eq!(
            file_url(std::path::Path::new("/tmp/a b#é.txt")).unwrap(),
            "file:///tmp/a%20b%23%C3%A9.txt"
        );
    }

    /// xdg-desktop-portal 1.22 `_xdp_app_info_host_parse_app_id_from_unit_name`:
    /// `^app-(?:[[:alnum:]]+\-)?(.+?)(?:@[[:alnum:]]*|\-autostart)?\.service$`. An instance with
    /// a `-` doesn't match `@[[:alnum:]]*`, the lazy group then swallows it into the app id.
    #[test]
    fn unit_gives_portal_app_id() {
        let rest = UNIT
            .strip_prefix("app-")
            .unwrap()
            .strip_suffix(".service")
            .unwrap();
        let (id, instance) = rest.split_once('@').unwrap();
        assert_eq!(id, "org.kde.kdeconnect.daemon");
        assert!(
            instance.chars().all(|c| c.is_ascii_alphanumeric()),
            "{instance}"
        );
    }
}
