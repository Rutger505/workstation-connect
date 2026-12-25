//! Wi-Fi through iwd (D-Bus), default routes from the kernel, internet by an own HTTP check.
//! iwd only authenticates; systemd-networkd does the addresses and routes by itself.

use crate::logic::InternetCheck;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::time::sleep;
use tracing::{debug, info, trace};
use zbus::proxy::{CacheProperties, MethodFlags};
use zbus::zvariant::{DynamicDeserialize, DynamicType, OwnedObjectPath, OwnedValue, Value};

const IWD: &str = "net.connman.iwd";
const STATION: &str = "net.connman.iwd.Station";
const DEVICE: &str = "net.connman.iwd.Device";
const NETWORK: &str = "net.connman.iwd.Network";
const KNOWN_NETWORK: &str = "net.connman.iwd.KnownNetwork";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// iwd answers these at once; anything slower means it hangs.
const CALL: Duration = Duration::from_secs(5);
/// All bands, one subset after the other.
const SCAN: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(250);

/// Weakest signal worth leaving the hotspot for, in iwd's 0.01 dBm.
pub const DECENT_SIGNAL: i16 = -7600;
/// Any signal at all: iwd may still join it by itself.
pub const ANY_SIGNAL: i16 = i16::MIN;

type Props = HashMap<String, OwnedValue>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Props>>;

/// What iwd says about the Wi-Fi device.
#[derive(Debug, Clone, PartialEq)]
pub enum Wifi {
    /// iwd can't be used: not running, no permission, hanging.
    Unavailable(String),
    /// No device in station mode: none there, radio off, or still coming back after resume.
    NoDevice,
    Station(Station),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Station {
    pub iface: String,
    /// iwd's: connected, disconnected, connecting, disconnecting, roaming.
    state: String,
    /// Network it is on or connecting to.
    network: Option<Network>,
    /// networkd has set a default route through it (DHCP done).
    routed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Network {
    pub path: OwnedObjectPath,
    pub ssid: String,
}

/// Also what a Wi-Fi switched off on purpose looks like.
pub const NO_DEVICE: &str = "no Wi-Fi device in iwd (radio off?)";

impl Wifi {
    pub fn station(&self) -> Option<&Station> {
        match self {
            Wifi::Station(s) => Some(s),
            _ => None,
        }
    }

    /// The network the laptop is on (not one it is still connecting to).
    pub fn connected(&self) -> Option<&Network> {
        self.station()
            .filter(|s| matches!(s.state.as_str(), "connected" | "roaming"))?
            .network
            .as_ref()
    }

    pub fn is_on(&self, ssid: &str) -> bool {
        self.connected().is_some_and(|n| n.ssid == ssid)
    }

    /// Busy getting online (authentication or DHCP): don't judge connectivity yet.
    pub fn connecting(&self) -> bool {
        self.station().is_some_and(|s| s.state == "connecting")
            || (self.connected().is_some() && self.station().is_some_and(|s| !s.routed))
    }

    /// Why the phone's hotspot can't be joined.
    pub fn problem(&self) -> Option<String> {
        match self {
            Wifi::Unavailable(e) => Some(e.clone()),
            Wifi::NoDevice => Some(NO_DEVICE.into()),
            Wifi::Station(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DefaultRoute {
    pub iface: String,
    gateway: String,
    /// IPv4 only: IPv6 metrics aren't comparable to them.
    metric: Option<u32>,
}

/// Where the station was last found. Its path and interface name change over a resume.
struct Found {
    path: OwnedObjectPath,
    iface: String,
    network: Option<Network>,
}

pub struct Net {
    bus: zbus::Connection,
    found: Mutex<Option<Found>>,
    internet: tokio::sync::Mutex<InternetCheck<Vec<DefaultRoute>>>,
}

fn error_name(e: &anyhow::Error) -> Option<&str> {
    e.chain()
        .find_map(|cause| match cause.downcast_ref::<zbus::Error>() {
            Some(zbus::Error::MethodError(name, ..)) => Some(name.as_str()),
            _ => None,
        })
}

fn unavailable(e: &anyhow::Error) -> String {
    match error_name(e) {
        Some(
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner",
        ) => "iwd isn't running (systemctl status iwd)".into(),
        Some("org.freedesktop.DBus.Error.AccessDenied") => {
            "no permission to use iwd (user not in group wheel or network)".into()
        }
        _ => format!("iwd: {e:#}"),
    }
}

fn text(props: &Props, key: &str) -> Option<String> {
    match &**props.get(key)? {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn flag(props: &Props, key: &str) -> bool {
    matches!(props.get(key).map(|v| &**v), Some(Value::Bool(true)))
}

/// First station (lowest path) and its interface name.
fn find_station(objects: &Objects) -> Option<(OwnedObjectPath, String)> {
    objects
        .iter()
        .filter(|(_, ifaces)| ifaces.contains_key(STATION))
        .filter_map(|(path, ifaces)| Some((path.clone(), text(ifaces.get(DEVICE)?, "Name")?)))
        .min_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()))
}

/// Path of a saved network that is in the scan results.
fn find_known(objects: &Objects, ssid: &str) -> Option<OwnedObjectPath> {
    objects.iter().find_map(|(path, ifaces)| {
        let n = ifaces.get(NETWORK)?;
        (text(n, "Name")? == ssid && n.contains_key("KnownNetwork")).then(|| path.clone())
    })
}

fn is_known(objects: &Objects, ssid: &str) -> bool {
    objects
        .values()
        .filter_map(|ifaces| ifaces.get(KNOWN_NETWORK))
        .any(|k| text(k, "Name").as_deref() == Some(ssid))
}

/// Strongest network that iwd would join by itself (saved, autoconnect on), not excluded.
fn pick_known(
    objects: &Objects,
    ordered: &[(OwnedObjectPath, i16)],
    exclude: &[&str],
    min_signal: i16,
) -> Option<String> {
    ordered
        .iter()
        .filter(|(_, signal)| *signal >= min_signal)
        .filter_map(|(path, signal)| {
            let network = objects.get(path)?.get(NETWORK)?;
            let ssid = text(network, "Name")?;
            let known = text(network, "KnownNetwork")?;
            let known = objects
                .iter()
                .find(|(p, _)| p.as_str() == known)?
                .1
                .get(KNOWN_NETWORK)?;
            (flag(known, "AutoConnect") && !exclude.contains(&ssid.as_str()))
                .then_some((*signal, ssid))
        })
        .max()
        .map(|(_, ssid)| ssid)
}

impl Net {
    pub async fn new() -> Result<Self> {
        Ok(Self {
            bus: zbus::Connection::system().await.context("system bus")?,
            found: Mutex::new(None),
            internet: tokio::sync::Mutex::default(),
        })
    }

    async fn call<B, R>(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
        timeout: Duration,
    ) -> Result<R>
    where
        B: Serialize + DynamicType,
        R: for<'d> DynamicDeserialize<'d>,
    {
        let t = Instant::now();
        let res = tokio::time::timeout(timeout, async {
            zbus::proxy::Builder::<zbus::Proxy<'_>>::new(&self.bus)
                .destination(IWD)?
                .path(path)?
                .interface(interface)?
                .cache_properties(CacheProperties::No)
                .build()
                .await?
                // A stopped iwd stays stopped.
                .call_with_flags(method, MethodFlags::NoAutoStart.into(), body)
                .await
        })
        .await;
        trace!(
            path,
            method,
            elapsed_ms = t.elapsed().as_millis() as u64,
            "iwd call"
        );
        let name = method.rsplit('.').next().unwrap_or(method);
        res.with_context(|| format!("{name}: no answer in {} s", timeout.as_secs()))?
            .with_context(|| name.to_string())?
            .with_context(|| format!("{name}: empty reply"))
    }

    async fn objects(&self) -> Result<Objects> {
        self.call(
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
            &(),
            CALL,
        )
        .await
    }

    async fn properties(&self, path: &str, interface: &str) -> Result<Props> {
        self.call(path, PROPERTIES, "GetAll", &(interface,), CALL)
            .await
    }

    pub async fn wifi(&self) -> Wifi {
        match self.read_station().await {
            Ok(Some(s)) => Wifi::Station(s),
            Ok(None) => Wifi::NoDevice,
            Err(e) => Wifi::Unavailable(unavailable(&e)),
        }
    }

    async fn read_station(&self) -> Result<Option<Station>> {
        let Some((path, props)) = self.station().await? else {
            return Ok(None);
        };
        let network = match text(&props, "ConnectedNetwork") {
            Some(p) => self.network(&path, &p).await?,
            None => None,
        };
        let Some(iface) = self.with_found(|f| f.iface.clone()) else {
            return Ok(None);
        };
        Ok(Some(Station {
            state: text(&props, "State").unwrap_or_default(),
            network,
            routed: default_routes().await.iter().any(|r| r.iface == iface),
            iface,
        }))
    }

    fn with_found<T>(&self, f: impl FnOnce(&mut Found) -> T) -> Option<T> {
        self.found
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .map(f)
    }

    /// The station's path and properties, looked up again when it moved.
    async fn station(&self) -> Result<Option<(OwnedObjectPath, Props)>> {
        let cached = self
            .with_found(|f| (f.path.clone(), f.iface.clone()))
            .filter(|(_, iface)| Path::new("/sys/class/net").join(iface).exists());
        if let Some((path, _)) = cached {
            match self.properties(&path, STATION).await {
                Ok(props) => return Ok(Some((path, props))),
                Err(e) => debug!(%path, "Wi-Fi station moved, looking it up again: {e:#}"),
            }
        }
        let found = match self.objects().await {
            Ok(objects) => find_station(&objects).map(|(path, iface)| {
                info!(%path, iface, "Wi-Fi station found");
                let props = objects[&path][STATION]
                    .iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.try_clone().ok()?)))
                    .collect();
                (path, iface, props)
            }),
            Err(e) => {
                *self.found.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err(e);
            }
        };
        *self.found.lock().unwrap_or_else(|e| e.into_inner()) =
            found.as_ref().map(|(path, iface, _)| Found {
                path: path.clone(),
                iface: iface.clone(),
                network: None,
            });
        Ok(found.map(|(path, _, props)| (path, props)))
    }

    async fn network(&self, station: &OwnedObjectPath, path: &str) -> Result<Option<Network>> {
        let cached = self
            .with_found(|f| f.network.clone())
            .flatten()
            .filter(|n| n.path.as_str() == path);
        if cached.is_some() {
            return Ok(cached);
        }
        let props = match self.properties(path, NETWORK).await {
            Ok(p) => p,
            Err(e) => {
                debug!(path, "network gone while reading it: {e:#}");
                return Ok(None);
            }
        };
        let network = Network {
            path: OwnedObjectPath::try_from(path)?,
            ssid: text(&props, "Name").unwrap_or_default(),
        };
        self.with_found(|f| {
            if f.path == *station {
                f.network = Some(network.clone());
            }
        });
        Ok(Some(network))
    }

    /// Fresh scan, done when this returns.
    pub async fn scan(&self) -> Result<()> {
        let t = Instant::now();
        let (path, _) = self.station().await?.context("no Wi-Fi device")?;
        let started = self
            .call::<_, ()>(&path, STATION, "Scan", &(), SCAN)
            .await
            .context("Wi-Fi scan");
        loop {
            let (_, props) = self.station().await?.context("Wi-Fi device gone")?;
            if !flag(&props, "Scanning") {
                break;
            }
            if t.elapsed() > SCAN {
                bail!("Wi-Fi scan still busy after {} s", SCAN.as_secs());
            }
            sleep(POLL).await;
        }
        // Refused because one was already running: that one counts, it just finished.
        if let Err(e) = started
            && (error_name(&e) != Some("net.connman.iwd.Busy") || t.elapsed() < POLL)
        {
            return Err(e);
        }
        debug!(
            elapsed_ms = t.elapsed().as_millis() as u64,
            "Wi-Fi scan done"
        );
        Ok(())
    }

    /// Scans, then the strongest saved network in range that isn't excluded.
    pub async fn known_wifi(&self, exclude: &[&str], min_signal: i16) -> Result<Option<String>> {
        self.scan().await?;
        let (path, _) = self.station().await?.context("Wi-Fi device gone")?;
        let ordered: Vec<(OwnedObjectPath, i16)> = self
            .call(&path, STATION, "GetOrderedNetworks", &(), CALL)
            .await?;
        let pick = pick_known(&self.objects().await?, &ordered, exclude, min_signal);
        debug!(visible = ordered.len(), min_signal, pick = ?pick, "known Wi-Fi in range");
        Ok(pick)
    }

    /// iwd has this network saved, so it can be joined without asking for a password.
    pub async fn is_known(&self, ssid: &str) -> Result<bool> {
        Ok(is_known(&self.objects().await?, ssid))
    }

    /// Switches to a saved network, scanning until it shows up; done once it has a default route.
    /// iwd leaves the current network by itself. Never `Station.Disconnect`: that turns iwd's
    /// autoconnect off until the next explicit connect.
    pub async fn join(&self, ssid: &str, within: Duration) -> Result<()> {
        let t = Instant::now();
        let left = || within.saturating_sub(t.elapsed());
        debug!(ssid, within_secs = within.as_secs(), "joining");
        let network = self.find_in_range(ssid, within).await?;
        let found_ms = t.elapsed().as_millis() as u64;
        self.call::<_, ()>(&network, NETWORK, "Connect", &(), left().max(CALL))
            .await?;
        let connected_ms = t.elapsed().as_millis() as u64;
        loop {
            let wifi = self.wifi().await;
            if wifi.is_on(ssid) && !wifi.connecting() {
                break;
            }
            let state = wifi.station().map_or("gone", |s| s.state.as_str());
            if matches!(state, "gone" | "disconnected") {
                bail!("dropped right after connecting (Wi-Fi {state})");
            }
            if left().is_zero() {
                bail!("{state}, but no default route (DHCP)");
            }
            sleep(POLL).await;
        }
        self.recheck().await;
        debug!(
            ssid,
            found_ms,
            connected_ms,
            routed_ms = t.elapsed().as_millis() as u64,
            "joined"
        );
        Ok(())
    }

    async fn find_in_range(&self, ssid: &str, within: Duration) -> Result<OwnedObjectPath> {
        let t = Instant::now();
        let mut scans = 0;
        loop {
            if let Some(path) = find_known(&self.objects().await?, ssid) {
                return Ok(path);
            }
            if t.elapsed() >= within {
                bail!("not in range ({scans} scans)");
            }
            let (path, props) = self.station().await?.context("no Wi-Fi device")?;
            // Results come in per band, so look between them instead of after the whole scan.
            if !flag(&props, "Scanning") {
                match self.call::<_, ()>(&path, STATION, "Scan", &(), SCAN).await {
                    Ok(()) => scans += 1,
                    Err(e) => debug!("Wi-Fi scan: {e:#}"),
                }
            }
            sleep(POLL).await;
        }
    }

    /// The default routes when they lead to the internet, else None. Checks again when they
    /// changed and now and then after that.
    pub async fn internet(&self) -> Option<Vec<DefaultRoute>> {
        let mut check = self.internet.lock().await;
        let routes = default_routes().await;
        if check.path(&routes) {
            debug!(?routes, "default routes changed");
        }
        if check.due(Instant::now()) {
            let t = Instant::now();
            let res = probe().await;
            debug!(
                elapsed_ms = t.elapsed().as_millis() as u64,
                "internet check: {}",
                res.as_ref()
                    .map_or_else(|e| format!("{e:#}"), |url| format!("{url} ok"))
            );
            match check.checked(res.is_ok(), Instant::now()) {
                Some(true) => info!(?routes, "internet reachable"),
                Some(false) => info!(?routes, "no internet (captive portal or dead uplink)"),
                None => {}
            }
        }
        check.online().then_some(routes)
    }

    pub async fn online(&self) -> bool {
        self.internet().await.is_some()
    }

    /// Forget the last internet check, the network may be another one.
    pub async fn recheck(&self) {
        self.internet.lock().await.reset();
    }
}

/// Plain HTTP on purpose: a captive portal answers these itself. Two hosts, so one of them being
/// down doesn't cost a working Wi-Fi.
const CHECKS: [(&str, u16, &str); 2] = [
    (
        "http://ping.archlinux.org/nm-check.txt",
        200,
        "NetworkManager is online",
    ),
    ("http://connectivitycheck.gstatic.com/generate_204", 204, ""),
];

/// The URL that answered as it should.
pub async fn probe() -> Result<&'static str> {
    let checks = CHECKS.map(|(url, status, body)| {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || check_url(url, status, body)).await??;
            Ok::<_, anyhow::Error>(url)
        })
    });
    Ok(futures::future::select_ok(checks).await?.0)
}

fn check_url(url: &str, status: u16, body: &str) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .max_redirects(0)
        .build()
        .into();
    let mut res = agent.get(url).call().with_context(|| url.to_string())?;
    let got = res.status().as_u16();
    if got != status {
        bail!("{url}: HTTP {got} (captive portal?)");
    }
    let text = res
        .body_mut()
        .with_config()
        .limit(4096)
        .read_to_string()
        .with_context(|| url.to_string())?;
    if !text.trim().starts_with(body) {
        bail!("{url}: unexpected answer (captive portal?)");
    }
    Ok(())
}

pub async fn default_routes() -> Vec<DefaultRoute> {
    let mut routes = Vec::new();
    for (file, parse) in [
        ("/proc/net/route", parse_v4 as fn(&str) -> Vec<DefaultRoute>),
        ("/proc/net/ipv6_route", parse_v6),
    ] {
        match tokio::fs::read_to_string(file).await {
            Ok(text) => routes.extend(parse(&text)),
            Err(e) => debug!("{file}: {e}"),
        }
    }
    routes.sort();
    routes
}

/// Interface other than the Wi-Fi's that the kernel prefers for IPv4: the hotspot wouldn't get
/// any traffic next to it.
pub fn preferred_over(routes: &[DefaultRoute], wifi: &str) -> Option<String> {
    routes
        .iter()
        .filter(|r| r.metric.is_some())
        .min_by_key(|r| r.metric)
        .filter(|r| r.iface != wifi)
        .map(|r| r.iface.clone())
}

/// Route flags (hex): RTF_UP set, RTF_REJECT not.
fn route_up(flags: &str) -> Option<bool> {
    let f = u32::from_str_radix(flags, 16).ok()?;
    Some(f & 0x1 != 0 && f & 0x200 == 0)
}

/// Default routes in `/proc/net/route` (dest and mask 0).
fn parse_v4(text: &str) -> Vec<DefaultRoute> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let default = f.get(1)? == &"00000000" && f.get(7)? == &"00000000";
            (default && route_up(f[3])? && f[0] != "lo").then(|| DefaultRoute {
                iface: f[0].into(),
                gateway: f[2].into(),
                metric: f[6].parse().ok(),
            })
        })
        .collect()
}

/// Default routes in `/proc/net/ipv6_route` (::/0), not `lo` (the kernel's unreachable default
/// lives there).
fn parse_v6(text: &str) -> Vec<DefaultRoute> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let iface = *f.get(9)?;
            let default = f[0].bytes().all(|b| b == b'0') && f[1] == "00";
            (default && route_up(f[8])? && iface != "lo").then(|| DefaultRoute {
                iface: iface.into(),
                gateway: f[4].into(),
                metric: None,
            })
        })
        .collect()
}

/// A system battery means laptop (mice and headsets report theirs with scope Device), same rule
/// as workstation's `workstation-machine`.
pub fn is_laptop() -> bool {
    has_battery(Path::new("/sys/class/power_supply"))
}

fn has_battery(dir: &Path) -> bool {
    let read = |p: &Path, name: &str| std::fs::read_to_string(p.join(name)).unwrap_or_default();
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let p = e.path();
            read(&p, "type").trim() == "Battery" && read(&p, "scope").trim() != "Device"
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(list: &[(&str, Value<'static>)]) -> Props {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.try_to_owned().unwrap()))
            .collect()
    }

    fn path(p: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(p.to_string()).unwrap()
    }

    fn object_path(p: &str) -> Value<'static> {
        Value::from(zbus::zvariant::ObjectPath::try_from(p.to_string()).unwrap())
    }

    /// (ssid, saved: Some(autoconnect))
    fn objects(networks: &[(&'static str, Option<bool>)]) -> Objects {
        let mut o = Objects::new();
        o.insert(
            path("/net/connman/iwd/4/13"),
            HashMap::from([
                (DEVICE.into(), props(&[("Name", "wlan4".into())])),
                (STATION.into(), props(&[("Scanning", false.into())])),
            ]),
        );
        for (i, (ssid, saved)) in networks.iter().enumerate() {
            let known = format!("/net/connman/iwd/known{i}");
            let mut n = vec![("Name", Value::from(*ssid))];
            if let Some(auto) = saved {
                n.push(("KnownNetwork", object_path(&known)));
                o.insert(
                    path(&known),
                    HashMap::from([(
                        KNOWN_NETWORK.into(),
                        props(&[("Name", (*ssid).into()), ("AutoConnect", (*auto).into())]),
                    )]),
                );
            }
            o.insert(
                path(&format!("/net/connman/iwd/4/13/n{i}")),
                HashMap::from([(NETWORK.into(), props(&n))]),
            );
        }
        o
    }

    fn wifi(state: &str, ssid: Option<&str>, routed: bool) -> Wifi {
        Wifi::Station(Station {
            iface: "wlan4".into(),
            state: state.into(),
            network: ssid.map(|s| Network {
                path: path("/n"),
                ssid: s.into(),
            }),
            routed,
        })
    }

    #[test]
    fn finds_the_station() {
        let (p, iface) = find_station(&objects(&[("Home", Some(true))])).unwrap();
        assert_eq!(
            (p.as_str(), iface.as_str()),
            ("/net/connman/iwd/4/13", "wlan4")
        );
        assert!(find_station(&Objects::new()).is_none());
    }

    #[test]
    fn finds_only_saved_networks() {
        let o = objects(&[("Rutger's Pixel", Some(true)), ("Neighbour", None)]);
        assert!(find_known(&o, "Rutger's Pixel").is_some());
        assert!(is_known(&o, "Rutger's Pixel"));
        assert!(find_known(&o, "Neighbour").is_none());
        assert!(!is_known(&o, "Neighbour"));
    }

    #[test]
    fn picks_strongest_known_not_excluded() {
        let o = objects(&[
            ("home", Some(true)),
            ("eduroam", Some(true)),
            ("WiFi in de trein", Some(true)),
            ("other", None),
            ("manual", Some(false)),
        ]);
        let ordered: Vec<_> = [-8000, -5000, -4000, -3000, -3000]
            .iter()
            .enumerate()
            .map(|(i, s)| (path(&format!("/net/connman/iwd/4/13/n{i}")), *s))
            .collect();
        let pick = |exclude: &[&str], min| pick_known(&o, &ordered, exclude, min);
        let train = "WiFi in de trein";
        assert_eq!(pick(&[], DECENT_SIGNAL).as_deref(), Some(train));
        assert_eq!(pick(&[train], DECENT_SIGNAL).as_deref(), Some("eduroam"));
        assert_eq!(pick(&[train, "eduroam"], DECENT_SIGNAL), None);
        assert_eq!(
            pick(&[train, "eduroam"], ANY_SIGNAL).as_deref(),
            Some("home")
        );
    }

    #[test]
    fn wifi_states() {
        let on = wifi("connected", Some("a"), true);
        assert!(on.is_on("a") && !on.is_on("b") && !on.connecting());
        assert!(wifi("roaming", Some("a"), true).is_on("a"));
        let dhcp = wifi("connected", Some("a"), false);
        assert!(dhcp.is_on("a") && dhcp.connecting());
        let auth = wifi("connecting", Some("a"), false);
        assert!(!auth.is_on("a") && auth.connecting());
        let off = wifi("disconnected", None, false);
        assert!(off.connected().is_none() && !off.connecting() && off.problem().is_none());
        assert!(Wifi::NoDevice.problem().is_some() && !Wifi::NoDevice.connecting());
    }

    #[test]
    fn parses_v4_default_routes() {
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            wlan4\t00000000\t0102A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
            enp3s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
            enp3s0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
            wg0\t00000000\t00000000\t0201\t0\t0\t0\t00000000\t0\t0\t0\n";
        let routes = parse_v4(text);
        assert_eq!(routes.len(), 2);
        assert_eq!(preferred_over(&routes, "wlan4").as_deref(), Some("enp3s0"));
        assert_eq!(preferred_over(&routes[..1], "wlan4"), None);
        assert_eq!(preferred_over(&[], "wlan4"), None);
        assert!(parse_v4("Iface\tDestination\n").is_empty());
    }

    #[test]
    fn parses_v6_default_routes() {
        let zero = "00000000000000000000000000000000";
        let text = format!(
            "{zero} 00 {zero} 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 enp3s0\n\
             fe800000000000000000000000000000 40 {zero} 00 {zero} 00000100 00000001 00000000 00000001 enp3s0\n\
             {zero} 00 {zero} 00 {zero} ffffffff 00000001 00000000 00200200 lo\n"
        );
        let routes = parse_v6(&text);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].iface, "enp3s0");
        assert_eq!(preferred_over(&routes, "wlan4"), None);
    }

    /// One-answer HTTP server.
    fn answer(response: &'static str) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 1024]);
            s.write_all(response.as_bytes()).unwrap();
        });
        url
    }

    #[test]
    fn internet_check_sees_through_captive_portals() {
        let ok =
            answer("HTTP/1.1 200 OK\r\nContent-Length: 26\r\n\r\nNetworkManager is online\r\n");
        check_url(&ok, 200, "NetworkManager is online").unwrap();
        let ok = answer("HTTP/1.1 204 No Content\r\n\r\n");
        check_url(&ok, 204, "").unwrap();
        for portal in [
            "HTTP/1.1 302 Found\r\nLocation: http://portal/\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nlogin",
            "HTTP/1.1 511 Login\r\nContent-Length: 0\r\n\r\n",
        ] {
            assert!(check_url(&answer(portal), 200, "NetworkManager is online").is_err());
            assert!(check_url(&answer(portal), 204, "").is_err());
        }
    }

    #[test]
    fn only_a_system_battery_makes_a_laptop() {
        let dir = std::env::temp_dir().join(format!("wsc-power-{}", std::process::id()));
        let supply = |name: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            for (f, text) in files {
                std::fs::write(dir.join(name).join(f), text).unwrap();
            }
        };
        assert!(!has_battery(&dir));
        supply("ACAD", &[("type", "Mains\n")]);
        supply(
            "hidpp_battery_0",
            &[("type", "Battery\n"), ("scope", "Device\n")],
        );
        assert!(!has_battery(&dir), "wireless mouse on a desktop");
        supply("BAT1", &[("type", "Battery\n")]);
        assert!(has_battery(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `$RIG/<tool> <args>` of `test/iwd-rig`.
    fn rig(tool: &str, args: &[&str]) {
        let dir = std::env::var("RIG").expect("run it with test/iwd-rig");
        let ok = std::process::Command::new(Path::new(&dir).join(tool))
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "{tool} {args:?}");
    }

    async fn until(what: &str, secs: u64, mut done: impl AsyncFnMut() -> bool) {
        let t = Instant::now();
        while !done().await {
            assert!(t.elapsed().as_secs() < secs, "{what}: not in {secs} s");
            sleep(Duration::from_millis(100)).await;
        }
        println!("{what}: {} ms", t.elapsed().as_millis());
    }

    #[tokio::test]
    #[ignore = "needs test/iwd-rig"]
    async fn real_iwd() {
        let net = Net::new().await.unwrap();
        let secs = Duration::from_secs;
        until("iwd joins Home by itself", 30, async || {
            let w = net.wifi().await;
            w.is_on("Home") && !w.connecting()
        })
        .await;
        until("Home has internet", 10, async || net.online().await).await;
        assert!(net.is_known("Phone").await.unwrap());
        assert!(!net.is_known("Nope").await.unwrap());

        rig("ap", &["Home", "portal"]);
        net.recheck().await;
        assert!(!net.online().await, "captive portal");
        let e = net.join("Phone", secs(4)).await.unwrap_err();
        assert!(format!("{e:#}").contains("not in range"), "{e:#}");
        assert!(
            net.wifi().await.is_on("Home"),
            "kept while there's no hotspot"
        );

        rig("ap", &["Phone", "on"]);
        let t = Instant::now();
        net.join("Phone", secs(15)).await.unwrap();
        println!("portal to hotspot: {} ms", t.elapsed().as_millis());
        assert!(net.wifi().await.is_on("Phone"));
        until("internet over the hotspot", 10, async || net.online().await).await;

        let known = net.known_wifi(&["Phone"], DECENT_SIGNAL).await.unwrap();
        assert_eq!(known.as_deref(), Some("Home"), "seen while on the hotspot");
        assert_eq!(
            net.known_wifi(&["Phone", "Home"], ANY_SIGNAL)
                .await
                .unwrap(),
            None
        );
        rig("ap", &["Home", "internet"]);
        net.join("Home", secs(20)).await.unwrap();
        until("back on Home", 10, async || net.online().await).await;

        net.join("Phone", secs(15)).await.unwrap();
        rig("ap", &["Phone", "off"]);
        until(
            "iwd still joins by itself after a lost hotspot",
            30,
            async || net.wifi().await.is_on("Home"),
        )
        .await;

        rig("iwd", &["stop"]);
        until("a stopped iwd is noticed", 5, async || {
            matches!(net.wifi().await, Wifi::Unavailable(e) if e.contains("isn't running"))
        })
        .await;
        rig("iwd", &["start"]);
        until("found again after a restart", 30, async || {
            net.wifi().await.is_on("Home")
        })
        .await;
    }
}
