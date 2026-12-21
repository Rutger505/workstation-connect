//! NetworkManager: state over D-Bus (polled; Wi-Fi device changes as events), actions via nmcli.

use anyhow::{Context, Result, bail};
use futures::{Stream, StreamExt};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tracing::{debug, trace};
use zbus::proxy::CacheProperties;
use zbus::zvariant::OwnedObjectPath;

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager"
)]
trait NetworkManager {
    #[zbus(property)]
    fn connectivity(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn state(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn active_connections(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    #[zbus(property)]
    fn primary_connection(&self) -> zbus::Result<OwnedObjectPath>;
    fn check_connectivity(&self) -> zbus::Result<u32>;
    fn get_devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    fn get_device_by_ip_iface(&self, iface: &str) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Device",
    default_service = "org.freedesktop.NetworkManager"
)]
trait Device {
    #[zbus(property)]
    fn device_type(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn state(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn active_connection(&self) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Connection.Active",
    default_service = "org.freedesktop.NetworkManager"
)]
trait ActiveConnection {
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;
    #[zbus(property, name = "Type")]
    fn kind(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn state(&self) -> zbus::Result<u32>;
}

const CONNECTIVITY_UNKNOWN: u32 = 0;
const CONNECTIVITY_FULL: u32 = 4;
const NM_STATE_CONNECTING: u32 = 40;
const NM_STATE_CONNECTED_GLOBAL: u32 = 70;
const ACTIVE_ACTIVATING: u32 = 1;
const DEVICE_TYPE_WIFI: u32 = 2;
/// NMDeviceState: 0 unknown, 10 unmanaged; 20 (unavailable, e.g. radio off) and up = NM drives it.
const DEVICE_STATE_UNMANAGED: u32 = 10;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Full internet (NM connectivity check, or NM's global state if checks are disabled).
    pub online: bool,
    /// NM is busy bringing something up; don't judge connectivity yet.
    pub connecting: bool,
    /// Active NM connections.
    pub active: Vec<ActiveConn>,
    /// NM manages a Wi-Fi device: without one the phone's hotspot can't be joined.
    pub wifi_device: bool,
    /// Interface with a default route that NM doesn't manage (e.g. wired via systemd-networkd):
    /// internet NM can't see. Only looked up while NM itself says offline.
    pub unmanaged_uplink: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveConn {
    pub id: String,
    /// NM type, e.g. "802-11-wireless", "bluetooth", "802-3-ethernet"
    pub kind: String,
}

impl Snapshot {
    pub fn is_active(&self, id: &str) -> bool {
        self.active.iter().any(|a| a.id == id)
    }

    /// Internet by NM's judgement, or via an uplink NM doesn't manage.
    pub fn has_internet(&self) -> bool {
        self.online || self.unmanaged_uplink.is_some()
    }
}

/// Nobody owns NetworkManager's bus name and D-Bus can't start it: not installed, or not running.
pub fn nm_missing(e: &anyhow::Error) -> bool {
    use zbus::fdo::Error as Fdo;
    e.chain()
        .any(|cause| match cause.downcast_ref::<zbus::Error>() {
            Some(zbus::Error::FDO(e)) => {
                matches!(**e, Fdo::ServiceUnknown(_) | Fdo::NameHasNoOwner(_))
            }
            Some(zbus::Error::MethodError(name, ..)) => matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
            ),
            _ => false,
        })
}

pub struct Nm {
    bus: zbus::Connection,
    /// Device object path → NM device type (fixed per path): device list polled every second.
    device_types: Mutex<HashMap<OwnedObjectPath, u32>>,
}

impl Nm {
    pub async fn new() -> Result<Self> {
        Ok(Self {
            bus: zbus::Connection::system().await.context("system bus")?,
            device_types: Mutex::new(HashMap::new()),
        })
    }

    async fn manager(&self) -> Result<NetworkManagerProxy<'_>> {
        Ok(NetworkManagerProxy::builder(&self.bus)
            .cache_properties(CacheProperties::No)
            .build()
            .await?)
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        let nm = self.manager().await?;
        let connectivity = nm.connectivity().await?;
        let state = nm.state().await?;
        let mut snap = Snapshot {
            online: connectivity == CONNECTIVITY_FULL
                || (connectivity == CONNECTIVITY_UNKNOWN && state == NM_STATE_CONNECTED_GLOBAL),
            connecting: state == NM_STATE_CONNECTING,
            active: Vec::new(),
            wifi_device: self.wifi_device(&nm).await?,
            unmanaged_uplink: None,
        };
        if !snap.online {
            snap.unmanaged_uplink = self.unmanaged_uplink(&nm).await;
        }
        for path in nm.active_connections().await? {
            let builder = match ActiveConnectionProxy::builder(&self.bus).path(path.clone()) {
                Ok(b) => b,
                Err(e) => {
                    debug!("active connection {path}: {e}");
                    continue;
                }
            };
            // Connections vanish between listing and reading; skip those.
            let ac = match builder.cache_properties(CacheProperties::No).build().await {
                Ok(ac) => ac,
                Err(e) => {
                    trace!("active connection {path} gone: {e}");
                    continue;
                }
            };
            let (id, kind, st) = match (ac.id().await, ac.kind().await, ac.state().await) {
                (Ok(id), Ok(kind), Ok(st)) => (id, kind, st),
                (id, kind, st) => {
                    let e = [id.err(), kind.err(), st.err()]
                        .into_iter()
                        .flatten()
                        .next();
                    trace!("active connection {path} unreadable (gone?): {e:?}");
                    continue;
                }
            };
            snap.connecting |= st == ACTIVE_ACTIVATING;
            snap.active.push(ActiveConn { id, kind });
        }
        Ok(snap)
    }

    /// NM device paths of type Wi-Fi (types cached; new paths read once).
    async fn wifi_paths(&self, nm: &NetworkManagerProxy<'_>) -> Result<Vec<OwnedObjectPath>> {
        let paths = nm.get_devices().await?;
        let unknown: Vec<OwnedObjectPath> = {
            let mut types = self.device_types.lock().unwrap_or_else(|e| e.into_inner());
            types.retain(|p, _| paths.contains(p));
            paths
                .iter()
                .filter(|p| !types.contains_key(*p))
                .cloned()
                .collect()
        };
        for path in unknown {
            let dev = DeviceProxy::builder(&self.bus)
                .path(path.clone())?
                .build()
                .await?;
            match dev.device_type().await {
                Ok(t) => {
                    debug!(device = %path, device_type = t, "NetworkManager device seen");
                    self.device_types
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(path, t);
                }
                // Removed between listing and reading: next poll sees it gone.
                Err(e) => trace!("device {path} type unreadable (gone?): {e}"),
            }
        }
        let types = self.device_types.lock().unwrap_or_else(|e| e.into_inner());
        Ok(paths
            .into_iter()
            .filter(|p| types.get(p) == Some(&DEVICE_TYPE_WIFI))
            .collect())
    }

    /// Some Wi-Fi device is managed by NM (unmanaged ones, e.g. iwd's, are useless to nmcli).
    async fn wifi_device(&self, nm: &NetworkManagerProxy<'_>) -> Result<bool> {
        for path in self.wifi_paths(nm).await? {
            let dev = DeviceProxy::builder(&self.bus)
                .path(path.clone())?
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            match dev.state().await {
                Ok(st) if device_managed(st) => return Ok(true),
                Ok(st) => trace!(device = %path, state = st, "Wi-Fi device not managed"),
                Err(e) => trace!("Wi-Fi device {path} state unreadable (gone?): {e}"),
            }
        }
        Ok(false)
    }

    /// First default-route interface (kernel main table) that NM doesn't manage.
    async fn unmanaged_uplink(&self, nm: &NetworkManagerProxy<'_>) -> Option<String> {
        let mut ifaces = Vec::new();
        for (file, parse) in [
            (
                "/proc/net/route",
                default_ifaces_v4 as fn(&str) -> Vec<String>,
            ),
            ("/proc/net/ipv6_route", default_ifaces_v6),
        ] {
            match tokio::fs::read_to_string(file).await {
                Ok(text) => ifaces.extend(parse(&text)),
                Err(e) => debug!("{file}: {e}"),
            }
        }
        for iface in ifaces {
            let managed = match nm.get_device_by_ip_iface(&iface).await {
                Ok(path) => {
                    let st = async {
                        DeviceProxy::builder(&self.bus)
                            .path(path)?
                            .cache_properties(CacheProperties::No)
                            .build()
                            .await?
                            .state()
                            .await
                    }
                    .await;
                    match st {
                        Ok(st) => device_managed(st),
                        Err(e) => {
                            debug!("{iface}: NM device state unreadable, assuming managed: {e}");
                            true
                        }
                    }
                }
                // NM doesn't know the interface at all (UnknownDevice).
                Err(e) => {
                    trace!("{iface}: not an NM device: {e}");
                    false
                }
            };
            trace!(iface, managed, "default route");
            if !managed {
                return Some(iface);
            }
        }
        None
    }

    /// Fires on every (re)connect: primary connection changed or connectivity became full.
    /// Includes the initial values once.
    pub async fn reconnects(&self) -> Result<impl Stream<Item = ()> + '_> {
        let nm = NetworkManagerProxy::new(&self.bus).await?;
        let primary = nm.receive_primary_connection_changed().await.map(|_| ());
        let full = nm
            .receive_connectivity_changed()
            .await
            .filter_map(|c| async move {
                match c.get().await {
                    Ok(v) => (v == CONNECTIVITY_FULL).then_some(()),
                    Err(e) => {
                        debug!("connectivity change unreadable: {e}");
                        None
                    }
                }
            });
        Ok(futures::stream::select(primary, full))
    }

    /// The Wi-Fi device's active connection as `(object path, id)`, now and on every change.
    /// Path "/" (id empty) = not connected. None: no Wi-Fi device.
    pub async fn wifi_connections(
        &self,
    ) -> Result<Option<impl Stream<Item = (String, String)> + '_>> {
        let nm = self.manager().await?;
        let Some(path) = self.wifi_paths(&nm).await?.into_iter().next() else {
            return Ok(None);
        };
        let dev = DeviceProxy::builder(&self.bus).path(path)?.build().await?;
        debug!(device = %dev.inner().path(), "watching Wi-Fi device");
        let changes = dev.receive_active_connection_changed().await;
        Ok(Some(changes.then(move |c| async move {
            let path = match c.get().await {
                Ok(p) => p,
                Err(e) => {
                    debug!("Wi-Fi active connection unreadable, assuming none: {e}");
                    return ("/".to_string(), String::new());
                }
            };
            let id = self.active_id(&path).await.unwrap_or_else(|| "?".into());
            (path.to_string(), id)
        })))
    }

    async fn active_id(&self, path: &OwnedObjectPath) -> Option<String> {
        if path.as_str() == "/" {
            return Some(String::new());
        }
        let res: Result<String> = async {
            let ac = ActiveConnectionProxy::builder(&self.bus)
                .path(path.clone())?
                .cache_properties(CacheProperties::No)
                .build()
                .await?;
            Ok(ac.id().await?)
        }
        .await;
        res.map_err(|e| debug!("active connection {path}: id unreadable: {e:#}"))
            .ok()
    }

    /// Ask NM to re-run its connectivity check now (it otherwise waits up to 5 min).
    pub async fn recheck(&self) {
        let res =
            async { Ok::<_, anyhow::Error>(self.manager().await?.check_connectivity().await?) }
                .await;
        match res {
            Ok(c) => debug!(connectivity = c, "NetworkManager connectivity rechecked"),
            Err(e) => debug!("NetworkManager connectivity recheck: {e:#}"),
        }
    }
}

async fn nmcli(args: &[&str], timeout: Duration) -> Result<String> {
    let t = Instant::now();
    let out = tokio::time::timeout(
        timeout,
        Command::new("nmcli").args(args).kill_on_drop(true).output(),
    )
    .await
    .with_context(|| format!("nmcli {} timed out", args.join(" ")))??;
    trace!(
        args = %args.join(" "),
        status = %out.status,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "nmcli"
    );
    if !out.status.success() {
        bail!(
            "nmcli {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub async fn up(id: &str, wait_secs: u64) -> Result<()> {
    let wait = wait_secs.to_string();
    let t = Instant::now();
    debug!("connection up: {id}");
    nmcli(
        &["--wait", &wait, "connection", "up", "id", id],
        Duration::from_secs(wait_secs + 5),
    )
    .await?;
    debug!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        "connection up: {id}: done"
    );
    Ok(())
}

/// Marks the hotspot connection hidden: NetworkManager then probes for its SSID instead of
/// waiting until a scan lists it (after resume the scan cache is stale: seconds lost).
pub async fn ensure_hidden(id: &str) -> Result<()> {
    let out = nmcli(
        &[
            "-g",
            "802-11-wireless.hidden",
            "connection",
            "show",
            "id",
            id,
        ],
        Duration::from_secs(10),
    )
    .await?;
    debug!(hidden = out.trim(), "{id}: 802-11-wireless.hidden");
    if out.trim() != "yes" {
        nmcli(
            &[
                "connection",
                "modify",
                "id",
                id,
                "802-11-wireless.hidden",
                "yes",
            ],
            Duration::from_secs(10),
        )
        .await?;
        tracing::info!("{id}: set 802-11-wireless.hidden yes (faster connect)");
    }
    Ok(())
}

/// A saved NM connection with this name exists (`nmcli connection up id` needs one).
pub async fn connection_exists(id: &str) -> Result<bool> {
    let out = nmcli(&["-t", "-f", "NAME", "connection", "show"], NMCLI_SLOW).await?;
    Ok(lists_connection(&out, id))
}

fn lists_connection(nmcli_names: &str, id: &str) -> bool {
    nmcli_names
        .lines()
        .any(|l| split_terse(l).first().is_some_and(|n| n == id))
}

fn device_managed(state: u32) -> bool {
    state > DEVICE_STATE_UNMANAGED
}

/// Route flags (hex): RTF_UP set, RTF_REJECT not.
fn route_up(flags: &str) -> Option<bool> {
    let f = u32::from_str_radix(flags, 16).ok()?;
    Some(f & 0x1 != 0 && f & 0x200 == 0)
}

/// Interfaces of default routes in `/proc/net/route` (dest and mask 0, flag RTF_UP).
fn default_ifaces_v4(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let up = route_up(f.get(3)?)?;
            (f.get(1)? == &"00000000" && f.get(7)? == &"00000000" && up && f[0] != "lo")
                .then(|| f[0].to_string())
        })
        .collect()
}

/// Interfaces of default routes in `/proc/net/ipv6_route` (::/0, flag RTF_UP), not `lo`
/// (the kernel's unreachable default lives there).
fn default_ifaces_v6(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let iface = *f.get(9)?;
            let up = route_up(f.get(8)?)?;
            (f[0].bytes().all(|b| b == b'0') && f.get(1)? == &"00" && up && iface != "lo")
                .then(|| iface.to_string())
        })
        .collect()
}

/// Best effort: NM refuses while a scan runs ("Scanning not allowed"), which is fine.
pub async fn rescan() {
    match nmcli(&["device", "wifi", "rescan"], Duration::from_secs(10)).await {
        Ok(_) => debug!("wifi rescan requested"),
        Err(e) => debug!("wifi rescan: {e:#}"),
    }
}

pub async fn down(id: &str) -> Result<()> {
    debug!("connection down: {id}");
    nmcli(&["connection", "down", "id", id], Duration::from_secs(15)).await?;
    Ok(())
}

/// A saved Wi-Fi connection (not excluded) whose SSID is in range with decent signal.
pub async fn known_wifi_in_range(
    exclude_ids: &[&str],
    exclude_ssids: &[String],
) -> Result<Option<String>> {
    let t = Instant::now();
    let saved = saved_wifi(exclude_ids).await?;
    let scan = scan().await?;
    let pick = pick_known(&saved, &scan, exclude_ssids, MIN_SIGNAL);
    debug!(
        saved = saved.len(),
        visible = scan.lines().count(),
        min_signal = MIN_SIGNAL,
        pick = ?pick,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "known Wi-Fi scan"
    );
    Ok(pick)
}

/// Any saved Wi-Fi network (not excluded) in range at all, i.e. NM may still join one by itself.
pub async fn known_wifi_visible(exclude_ids: &[&str], exclude_ssids: &[String]) -> Result<bool> {
    let t = Instant::now();
    let saved = saved_wifi(exclude_ids).await?;
    let scan = scan().await?;
    let pick = pick_known(&saved, &scan, exclude_ssids, 0);
    debug!(
        saved = saved.len(),
        visible = scan.lines().count(),
        pick = ?pick,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "saved Wi-Fi visibility scan"
    );
    trace!(scan = %scan.trim(), "scan result");
    Ok(pick.is_some())
}

const NMCLI_SLOW: Duration = Duration::from_secs(20);

/// (connection id, SSID) of saved Wi-Fi connections.
async fn saved_wifi(exclude_ids: &[&str]) -> Result<Vec<(String, String)>> {
    let mut saved = Vec::new();
    for line in nmcli(&["-t", "-f", "NAME,TYPE", "connection", "show"], NMCLI_SLOW)
        .await?
        .lines()
    {
        let f = split_terse(line);
        if f.len() == 2 && f[1] == "802-11-wireless" && !exclude_ids.contains(&f[0].as_str()) {
            let ssid = nmcli(
                &[
                    "-g",
                    "802-11-wireless.ssid",
                    "connection",
                    "show",
                    "id",
                    &f[0],
                ],
                NMCLI_SLOW,
            )
            .await?;
            saved.push((f[0].clone(), ssid.trim().to_string()));
        }
    }
    Ok(saved)
}

/// Fresh scan (blocks until done), `nmcli -t` SSID:SIGNAL lines.
async fn scan() -> Result<String> {
    nmcli(
        &[
            "-t",
            "-f",
            "SSID,SIGNAL",
            "device",
            "wifi",
            "list",
            "--rescan",
            "yes",
        ],
        NMCLI_SLOW,
    )
    .await
}

const MIN_SIGNAL: u32 = 40;

fn pick_known(
    saved: &[(String, String)],
    scan: &str,
    exclude_ssids: &[String],
    min_signal: u32,
) -> Option<String> {
    let visible: Vec<(String, u32)> = scan
        .lines()
        .filter_map(|l| {
            let f = split_terse(l);
            Some((f.first()?.clone(), f.get(1)?.parse().ok()?))
        })
        .collect();
    saved
        .iter()
        .filter(|(_, ssid)| !ssid.is_empty() && !exclude_ssids.contains(ssid))
        .filter_map(|(id, ssid)| {
            let best = visible
                .iter()
                .filter(|(s, _)| s == ssid)
                .map(|(_, sig)| *sig)
                .max()?;
            (best >= min_signal).then_some((id.clone(), best))
        })
        .max_by_key(|(_, sig)| *sig)
        .map(|(id, _)| id)
}

/// Split one `nmcli -t` line: fields separated by ':', literal ':' and '\' escaped with '\'.
fn split_terse(line: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => fields.last_mut().unwrap().extend(chars.next()),
            ':' => fields.push(String::new()),
            c => fields.last_mut().unwrap().push(c),
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_nm_recognised() {
        use zbus::fdo::Error as Fdo;
        let err = |e: Fdo| anyhow::Error::from(zbus::Error::FDO(Box::new(e)));
        assert!(nm_missing(&err(Fdo::ServiceUnknown("x".into()))));
        assert!(nm_missing(
            &err(Fdo::NameHasNoOwner("x".into())).context("snapshot")
        ));
        assert!(!nm_missing(&err(Fdo::AccessDenied("x".into()))));
        assert!(!nm_missing(&anyhow::anyhow!("ServiceUnknown")));
    }

    #[test]
    fn splits_escaped_fields() {
        assert_eq!(
            split_terse(r"my\:wifi:802-11-wireless"),
            ["my:wifi", "802-11-wireless"]
        );
        assert_eq!(split_terse(r"a\\b:"), ["a\\b", ""]);
    }

    #[test]
    fn finds_connection_by_exact_name() {
        let out = "Home\nPixel 9 hotspot\nmy\\:wifi\n";
        assert!(lists_connection(out, "Pixel 9 hotspot"));
        assert!(lists_connection(out, "my:wifi"));
        assert!(!lists_connection(out, "Pixel 9"));
        assert!(!lists_connection("", "Pixel 9 hotspot"));
    }

    #[test]
    fn parses_v4_default_routes() {
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            enp3s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
            enp3s0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
            wg0\t00000000\t00000000\t0201\t0\t0\t0\t00000000\t0\t0\t0\n\
            docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n";
        assert_eq!(default_ifaces_v4(text), ["enp3s0"]);
        assert!(default_ifaces_v4("Iface\tDestination\n").is_empty());
    }

    #[test]
    fn parses_v6_default_routes() {
        let zero = "00000000000000000000000000000000";
        let text = format!(
            "{zero} 00 {zero} 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 enp3s0\n\
             fe800000000000000000000000000000 40 {zero} 00 {zero} 00000100 00000001 00000000 00000001 enp3s0\n\
             {zero} 00 {zero} 00 {zero} ffffffff 00000001 00000000 00200200 lo\n"
        );
        assert_eq!(default_ifaces_v6(&text), ["enp3s0"]);
    }

    #[test]
    fn device_managed_from_state() {
        assert!(!device_managed(0));
        assert!(!device_managed(DEVICE_STATE_UNMANAGED));
        assert!(device_managed(20));
        assert!(device_managed(100));
    }

    #[test]
    fn picks_strongest_known_not_ignored() {
        let saved = vec![
            ("Home".to_string(), "home".to_string()),
            ("eduroam".to_string(), "eduroam".to_string()),
            ("Train".to_string(), "WiFi in de trein".to_string()),
        ];
        let scan = "home:30\neduroam:70\nWiFi in de trein:90\nother:99\n";
        assert_eq!(
            pick_known(&saved, scan, &["WiFi in de trein".into()], MIN_SIGNAL),
            Some("eduroam".into())
        );
        assert_eq!(pick_known(&saved, "home:20\n", &[], MIN_SIGNAL), None);
        // "visible at all": weak counts, ignored never does.
        assert!(pick_known(&saved, "home:20\n", &[], 0).is_some());
        let train = ["WiFi in de trein".to_string()];
        assert!(pick_known(&saved, "WiFi in de trein:90\nother:99\n", &train, 0).is_none());
    }
}
