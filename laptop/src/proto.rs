//! Classic Bluetooth (RFCOMM) protocol, keep in sync with
//! workstation-connect-android: workstation-connect/java/com/rutger/workstationconnect/Proto.kt.
//! v5: RFCOMM stream of `[len: u8][payload]` frames instead of BLE GATT; len 0 = keepalive.
//! v6: Tailscale IPv4 both ways (state bytes 4-7, [`Cmd::TailscaleAddr`]) for KDE Connect custom devices.
//! v7: state flag 32, phone's Tailscale app paused (Extreme Battery Saver); address then 0.0.0.0.
//! v8: screen session ([`Cmd::ScreenSession`] → typed frame [`ScreenReply`]); typed frames = first
//! byte with bit 128 set (never a state flag).
//! v9: Bluetooth release ([`Cmd::BluetoothRelease`] → typed frame [`BtReleaseReply`]): the phone
//! disconnects a Bluetooth device (speaker) so the laptop can connect it.
//! v10: the other way around ([`BtReleaseRequest`] → [`Cmd::BluetoothReleaseReply`]).

use serde::Serialize;
use std::net::Ipv4Addr;
use uuid::{Uuid, uuid};

/// RFCOMM service the phone listens on (SDP name "Workstation Connect"); channel via SDP.
pub const SERVICE: Uuid = uuid!("6f2b0010-3c1d-4e8a-9f41-7a5d2c9e0b10");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Off,
    On,
    // 2 (was "Bluetooth tethering off") retired: never reuse.
    /// Laptop's Wi-Fi network changed or dropped: drop your KDE Connect LAN links to me.
    /// Only for phones reporting version >= 2 ([`NET_CHANGED_VERSION`]).
    NetChanged,
    // 4 (was "on, Bluetooth tethering only") retired: never reuse.
    /// Phone answers with a state frame.
    Ping,
    /// Laptop's Tailscale IPv4 for the phone's KDE Connect custom devices; 0.0.0.0 = none
    /// (phone removes it). Only for phones reporting version >= 6 ([`TAILSCALE_VERSION`]).
    TailscaleAddr(Ipv4Addr),
    /// Open (or replace) the phone's screen session; the phone answers with a [`ScreenReply`]
    /// echoing this request id. Only for phones reporting version >= 8 ([`SCREEN_VERSION`]).
    ScreenSession(u8),
    /// Disconnect this Bluetooth device on the phone; the phone answers with a
    /// [`BtReleaseReply`] echoing `req`. MAC in written order (`AA:..:FF` → `[0xAA, .., 0xFF]`).
    /// Only for phones reporting version >= 9 ([`BT_RELEASE_VERSION`]).
    BluetoothRelease {
        req: u8,
        mac: [u8; 6],
    },
    /// Answer to the phone's [`BtReleaseRequest`], echoing its `req`.
    BluetoothReleaseReply {
        req: u8,
        outcome: LaptopRelease,
    },
}

/// What came of disconnecting a device on the laptop; status byte as in [`BtReleaseOutcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaptopRelease {
    Released = 0,
    /// Reason in the laptop's log.
    Failed = 2,
    NotConnected = 3,
}

impl Cmd {
    pub fn code(self) -> u8 {
        match self {
            Cmd::Off => 0,
            Cmd::On => 1,
            Cmd::NetChanged => 3,
            Cmd::Ping => 5,
            Cmd::TailscaleAddr(_) => 6,
            Cmd::ScreenSession(_) => 7,
            Cmd::BluetoothRelease { .. } => 8,
            Cmd::BluetoothReleaseReply { .. } => 9,
        }
    }

    /// `[len][code][args]`.
    pub fn frame(self) -> Vec<u8> {
        let mut payload = vec![self.code()];
        match self {
            Cmd::TailscaleAddr(ip) => payload.extend_from_slice(&ip.octets()),
            Cmd::ScreenSession(req) => payload.push(req),
            Cmd::BluetoothRelease { req, mac } => {
                payload.push(req);
                payload.extend_from_slice(&mac);
            }
            Cmd::BluetoothReleaseReply { req, outcome } => {
                payload.extend_from_slice(&[req, outcome as u8]);
            }
            Cmd::Off | Cmd::On | Cmd::NetChanged | Cmd::Ping => {}
        }
        let mut f = Vec::with_capacity(1 + payload.len());
        f.push(u8::try_from(payload.len()).expect("command payload fits a frame"));
        f.extend_from_slice(&payload);
        f
    }
}

/// First phone protocol version that understands [`Cmd::NetChanged`].
pub const NET_CHANGED_VERSION: u8 = 2;
/// First phone protocol version that understands [`Cmd::TailscaleAddr`] and reports its own.
pub const TAILSCALE_VERSION: u8 = 6;
/// First phone protocol version that understands [`Cmd::ScreenSession`].
pub const SCREEN_VERSION: u8 = 8;
/// First phone protocol version that understands [`Cmd::BluetoothRelease`].
pub const BT_RELEASE_VERSION: u8 = 9;

const FLAG_SHIZUKU: u8 = 1;
// 2 (was "Bluetooth tethered") unused: never reuse.
const FLAG_HOTSPOT: u8 = 4;
const FLAG_WANTED: u8 = 8;
const FLAG_ERROR: u8 = 16;
const FLAG_TAILSCALE_PAUSED: u8 = 32;
/// First byte with this bit = typed frame (type = byte & 127), not state. Never a state flag.
const TYPED: u8 = 128;
const TYPE_SCREEN_REPLY: u8 = 1;
const TYPE_BT_RELEASE_REPLY: u8 = 2;
const TYPE_BT_RELEASE_REQUEST: u8 = 3;
/// Longest failure reason the phone sends in a [`BtReleaseReply`].
const BT_RELEASE_REASON_MAX: usize = 200;

/// Splits a byte stream into frames, whatever chunks the reads return.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Next complete frame's payload; empty for a keepalive.
    pub fn next_frame(&mut self) -> Option<Vec<u8>> {
        let len = usize::from(*self.buf.first()?);
        if self.buf.len() < 1 + len {
            return None;
        }
        let payload = self.buf[1..1 + len].to_vec();
        self.buf.drain(..1 + len);
        Some(payload)
    }
}

/// None for 0.0.0.0 ("none" on the wire).
fn ipv4(b: [u8; 4]) -> Option<Ipv4Addr> {
    let ip = Ipv4Addr::from(b);
    (!ip.is_unspecified()).then_some(ip)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PhoneState {
    pub shizuku: bool,
    pub hotspot: bool,
    pub wanted: bool,
    pub error: bool,
    pub battery: u8,
    /// 0-4, None when unknown
    pub signal: Option<u8>,
    /// Phone app's protocol version.
    pub version: u8,
    /// Phone's Tailscale IPv4 (v6+); None: none, unknown, paused or an older app.
    pub tailscale: Option<Ipv4Addr>,
    /// Phone's Tailscale app is paused (v7+, Extreme Battery Saver): KDE Connect over Tailscale is down.
    pub tailscale_paused: bool,
}

/// A frame from the phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    State(PhoneState),
    ScreenReply(ScreenReply),
    BtReleaseReply(BtReleaseReply),
    BtReleaseRequest(BtReleaseRequest),
    /// Typed frame of a type this laptop doesn't know (newer phone): ignored.
    UnknownTyped(u8),
}

impl Frame {
    /// None: malformed.
    pub fn parse(b: &[u8]) -> Option<Self> {
        let first = *b.first()?;
        if first & TYPED == 0 {
            return PhoneState::parse(b).map(Frame::State);
        }
        match first & !TYPED {
            TYPE_SCREEN_REPLY => ScreenReply::parse(&b[1..]).map(Frame::ScreenReply),
            TYPE_BT_RELEASE_REPLY => BtReleaseReply::parse(&b[1..]).map(Frame::BtReleaseReply),
            TYPE_BT_RELEASE_REQUEST => {
                BtReleaseRequest::parse(&b[1..]).map(Frame::BtReleaseRequest)
            }
            t => Some(Frame::UnknownTyped(t)),
        }
    }
}

/// Phone's answer to [`Cmd::ScreenSession`]:
/// `[129, req, status, port u16, session u32, key 32, n, n × IPv4]`, error replies end after status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenReply {
    /// Request id from [`Cmd::ScreenSession`].
    pub req: u8,
    pub outcome: ScreenOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenOutcome {
    /// Status 0.
    Ok(ScreenOffer),
    /// Status 1: Shizuku helper not running.
    NoHelper,
    /// Status 2: helper failed to open the session (reason in the app log).
    Failed,
    /// Any other status (newer phone).
    Unknown(u8),
}

/// Where and how to reach the phone's screen session. `Debug` redacts the key.
#[derive(Clone, PartialEq, Eq)]
pub struct ScreenOffer {
    /// TCP port the helper listens on (all interfaces).
    pub port: u16,
    /// Session id, not secret.
    pub session: u32,
    /// One-time session key: secret, never log.
    pub key: [u8; 32],
    /// Phone's up, non-loopback IPv4s.
    pub addrs: Vec<Ipv4Addr>,
}

impl std::fmt::Debug for ScreenOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenOffer")
            .field("port", &self.port)
            .field("session", &format_args!("{:08x}", self.session))
            .field("key", &"<redacted>")
            .field("addrs", &self.addrs)
            .finish()
    }
}

impl ScreenReply {
    /// `b` = the frame without its type byte. Extra bytes after the addresses are ignored.
    fn parse(b: &[u8]) -> Option<Self> {
        let [req, status, ref rest @ ..] = *b else {
            return None;
        };
        let outcome = match status {
            0 => {
                let (port, rest) = rest.split_first_chunk::<2>()?;
                let (session, rest) = rest.split_first_chunk::<4>()?;
                let (key, rest) = rest.split_first_chunk::<32>()?;
                let (&n, rest) = rest.split_first()?;
                let addrs = rest
                    .get(..usize::from(n) * 4)?
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&a| Ipv4Addr::from(a))
                    .collect();
                let port = u16::from_be_bytes(*port);
                if port == 0 {
                    return None;
                }
                ScreenOutcome::Ok(ScreenOffer {
                    port,
                    session: u32::from_be_bytes(*session),
                    key: *key,
                    addrs,
                })
            }
            1 => ScreenOutcome::NoHelper,
            2 => ScreenOutcome::Failed,
            s => ScreenOutcome::Unknown(s),
        };
        Some(Self { req, outcome })
    }
}

/// Phone's answer to [`Cmd::BluetoothRelease`]: `[130, req, status]`, status 2 followed by a
/// UTF-8 reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtReleaseReply {
    /// Request id from [`Cmd::BluetoothRelease`].
    pub req: u8,
    pub outcome: BtReleaseOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtReleaseOutcome {
    /// Status 0: the phone disconnected the device.
    Released,
    /// Status 1: Shizuku helper not running.
    NoHelper,
    /// Status 2: disconnecting failed, with the phone's reason.
    Failed(String),
    /// Status 3: the device isn't connected to the phone.
    NotConnected,
    /// Any other status (newer phone).
    Unknown(u8),
}

impl BtReleaseReply {
    /// `b` = the frame without its type byte. Bytes after the status are ignored unless it's 2.
    fn parse(b: &[u8]) -> Option<Self> {
        let [req, status, ref rest @ ..] = *b else {
            return None;
        };
        let outcome = match status {
            0 => BtReleaseOutcome::Released,
            1 => BtReleaseOutcome::NoHelper,
            2 => {
                let reason = &rest[..rest.len().min(BT_RELEASE_REASON_MAX)];
                BtReleaseOutcome::Failed(String::from_utf8_lossy(reason).into_owned())
            }
            3 => BtReleaseOutcome::NotConnected,
            s => BtReleaseOutcome::Unknown(s),
        };
        Some(Self { req, outcome })
    }
}

/// The phone wants to connect a Bluetooth device this laptop may hold: `[131, req, mac (6)]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtReleaseRequest {
    /// Echoed in [`Cmd::BluetoothReleaseReply`].
    pub req: u8,
    /// Written order.
    pub mac: [u8; 6],
}

impl BtReleaseRequest {
    /// `b` = the frame without its type byte. Extra bytes are ignored.
    fn parse(b: &[u8]) -> Option<Self> {
        let (&req, rest) = b.split_first()?;
        let mac = *rest.first_chunk::<6>()?;
        Some(Self { req, mac })
    }
}

impl PhoneState {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let [flags, battery, signal, version, ..] = *b else {
            return None;
        };
        if flags & TYPED != 0 {
            return None;
        }
        Some(Self {
            shizuku: flags & FLAG_SHIZUKU != 0,
            hotspot: flags & FLAG_HOTSPOT != 0,
            wanted: flags & FLAG_WANTED != 0,
            error: flags & FLAG_ERROR != 0,
            tailscale_paused: flags & FLAG_TAILSCALE_PAUSED != 0,
            battery,
            signal: (signal <= 4).then_some(signal),
            version,
            tailscale: match b.get(4..8) {
                Some(&[w, x, y, z]) => ipv4([w, x, y, z]),
                _ => None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_state() {
        let s = PhoneState::parse(&[1 | 4 | 8, 87, 3, 5]).unwrap();
        assert!(s.shizuku && s.hotspot && s.wanted && !s.error && !s.tailscale_paused);
        // Old phones may still set the retired BT flag: ignored.
        let old = PhoneState::parse(&[1 | 2, 50, 2, 3]).unwrap();
        assert!(old.shizuku && !old.hotspot && !old.wanted && !old.error);
        assert_eq!((s.battery, s.signal, s.version), (87, Some(3), 5));
        assert_eq!(PhoneState::parse(&[0, 50, 255, 1]).unwrap().signal, None);
        assert!(PhoneState::parse(&[0, 1]).is_none());
        // Incomplete Tailscale bytes: ignored.
        assert_eq!(PhoneState::parse(&[1 | 4 | 8, 87, 3, 5, 9, 9]), Some(s));
    }

    #[test]
    fn parses_tailscale() {
        let s = PhoneState::parse(&[1, 87, 3, 6, 100, 64, 1, 2]).unwrap();
        assert_eq!(s.version, 6);
        assert_eq!(s.tailscale, Some(Ipv4Addr::new(100, 64, 1, 2)));
        assert_eq!(
            PhoneState::parse(&[1, 87, 3, 6, 0, 0, 0, 0])
                .unwrap()
                .tailscale,
            None
        );
        // v5 phones: 4 bytes.
        assert_eq!(PhoneState::parse(&[1, 87, 3, 5]).unwrap().tailscale, None);
        // Bytes beyond 8 from newer phones: ignored.
        assert_eq!(
            PhoneState::parse(&[1, 87, 3, 6, 100, 64, 1, 2, 7, 7]),
            Some(s)
        );
    }

    #[test]
    fn parses_tailscale_paused() {
        let s = PhoneState::parse(&[4 | 32, 15, 2, 7, 0, 0, 0, 0]).unwrap();
        assert!(s.tailscale_paused && s.hotspot && !s.shizuku);
        assert_eq!((s.version, s.tailscale), (7, None));
        assert!(
            !PhoneState::parse(&[4, 15, 2, 7, 100, 64, 1, 2])
                .unwrap()
                .tailscale_paused
        );
    }

    #[test]
    fn parses_frames() {
        let st = [1 | 4, 87, 3, 8, 100, 64, 1, 2];
        assert_eq!(
            Frame::parse(&st),
            Some(Frame::State(PhoneState::parse(&st).unwrap()))
        );
        // Typed frames are never state.
        assert_eq!(PhoneState::parse(&[129, 9, 1, 0]), None);
        assert_eq!(
            Frame::parse(&[255, 1, 2, 3]),
            Some(Frame::UnknownTyped(127))
        );
        assert_eq!(Frame::parse(&[]), None);
    }

    fn screen_ok(n: u8, addrs: &[[u8; 4]]) -> Vec<u8> {
        let mut f = vec![129, 42, 0, 0x9c, 0x40, 0xde, 0xad, 0xbe, 0xef];
        f.extend(1..=32u8);
        f.push(n);
        for a in addrs {
            f.extend_from_slice(a);
        }
        f
    }

    #[test]
    fn parses_screen_reply() {
        let f = screen_ok(2, &[[192, 168, 1, 1], [100, 64, 1, 2]]);
        let Some(Frame::ScreenReply(r)) = Frame::parse(&f) else {
            panic!("not a screen reply: {f:?}");
        };
        assert_eq!(r.req, 42);
        let ScreenOutcome::Ok(o) = &r.outcome else {
            panic!("{r:?}");
        };
        assert_eq!((o.port, o.session), (40000, 0xdead_beef));
        assert_eq!(o.key.to_vec(), (1..=32u8).collect::<Vec<_>>());
        assert_eq!(
            o.addrs,
            [Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(100, 64, 1, 2)]
        );
        // Max size (8 addresses) fits a frame.
        assert!(screen_ok(8, &[[1, 2, 3, 4]; 8]).len() <= 255);
        // No addresses, extra bytes from newer phones ignored.
        let mut f = screen_ok(0, &[]);
        f.push(7);
        assert!(matches!(
            Frame::parse(&f),
            Some(Frame::ScreenReply(ScreenReply { outcome: ScreenOutcome::Ok(o), .. })) if o.addrs.is_empty()
        ));
    }

    #[test]
    fn parses_screen_errors() {
        let out = |f: &[u8]| match Frame::parse(f) {
            Some(Frame::ScreenReply(r)) => Some((r.req, r.outcome)),
            other => panic!("{other:?}"),
        };
        assert_eq!(out(&[129, 3, 1]), Some((3, ScreenOutcome::NoHelper)));
        assert_eq!(out(&[129, 4, 2]), Some((4, ScreenOutcome::Failed)));
        assert_eq!(out(&[129, 5, 9]), Some((5, ScreenOutcome::Unknown(9))));
        // Truncated: missing addresses, key, port 0, no status.
        assert_eq!(Frame::parse(&screen_ok(3, &[[1, 2, 3, 4]])), None);
        assert_eq!(Frame::parse(&screen_ok(0, &[])[..20]), None);
        let mut zero_port = screen_ok(0, &[]);
        zero_port[3..5].copy_from_slice(&[0, 0]);
        assert_eq!(Frame::parse(&zero_port), None);
        assert_eq!(Frame::parse(&[129, 1]), None);
    }

    #[test]
    fn parses_bt_release_reply() {
        let out = |f: &[u8]| match Frame::parse(f) {
            Some(Frame::BtReleaseReply(r)) => (r.req, r.outcome),
            other => panic!("{other:?}"),
        };
        assert_eq!(out(&[130, 7, 0]), (7, BtReleaseOutcome::Released));
        assert_eq!(out(&[130, 8, 1]), (8, BtReleaseOutcome::NoHelper));
        assert_eq!(out(&[130, 9, 3]), (9, BtReleaseOutcome::NotConnected));
        assert_eq!(out(&[130, 10, 42]), (10, BtReleaseOutcome::Unknown(42)));
        // Extra bytes after a status without a reason: ignored.
        assert_eq!(out(&[130, 11, 0, 5]), (11, BtReleaseOutcome::Released));
    }

    #[test]
    fn parses_bt_release_errors() {
        let out = |f: &[u8]| match Frame::parse(f) {
            Some(Frame::BtReleaseReply(r)) => (r.req, r.outcome),
            other => panic!("{other:?}"),
        };
        let mut f = vec![130, 4, 2];
        f.extend_from_slice("Shizuku denied".as_bytes());
        assert_eq!(
            out(&f),
            (4, BtReleaseOutcome::Failed("Shizuku denied".into()))
        );
        assert_eq!(
            out(&[130, 5, 2]),
            (5, BtReleaseOutcome::Failed(String::new()))
        );
        // Invalid UTF-8: lossy.
        assert_eq!(
            out(&[130, 6, 2, b'a', 0xff, b'b']),
            (6, BtReleaseOutcome::Failed("a\u{fffd}b".into()))
        );
        // Longer than 200 bytes: cut.
        let mut long = vec![130, 1, 2];
        long.extend([b'x'; 250]);
        let (_, BtReleaseOutcome::Failed(r)) = out(&long) else {
            panic!();
        };
        assert_eq!(r.len(), 200);
        // Truncated.
        assert_eq!(Frame::parse(&[130, 1]), None);
        assert_eq!(Frame::parse(&[130]), None);
    }

    #[test]
    fn parses_bt_release_request() {
        let want = BtReleaseRequest {
            req: 7,
            mac: [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff],
        };
        let f = [131, 7, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 1];
        assert_eq!(Frame::parse(&f), Some(Frame::BtReleaseRequest(want)));
        assert_eq!(Frame::parse(&f[..8]), Some(Frame::BtReleaseRequest(want)));
        assert_eq!(Frame::parse(&f[..7]), None);
        assert_eq!(Frame::parse(&[131]), None);
    }

    #[test]
    fn encodes_bt_release_reply() {
        let frame = |outcome| Cmd::BluetoothReleaseReply { req: 7, outcome }.frame();
        assert_eq!(frame(LaptopRelease::Released), [3, 9, 7, 0]);
        assert_eq!(frame(LaptopRelease::Failed), [3, 9, 7, 2]);
        assert_eq!(frame(LaptopRelease::NotConnected), [3, 9, 7, 3]);
    }

    #[test]
    fn screen_offer_debug_hides_key() {
        let Some(Frame::ScreenReply(r)) = Frame::parse(&screen_ok(0, &[])) else {
            panic!();
        };
        let d = format!("{r:?}");
        assert!(d.contains("redacted") && d.contains("deadbeef"), "{d}");
        assert!(!d.contains("[1, 2, 3"), "{d}");
    }

    #[test]
    fn encodes_commands() {
        assert_eq!(Cmd::Off.frame(), [1, 0]);
        assert_eq!(Cmd::On.frame(), [1, 1]);
        assert_eq!(Cmd::NetChanged.frame(), [1, 3]);
        assert_eq!(Cmd::Ping.frame(), [1, 5]);
        assert_eq!(
            Cmd::TailscaleAddr(Ipv4Addr::new(100, 101, 2, 3)).frame(),
            [5, 6, 100, 101, 2, 3]
        );
        assert_eq!(
            Cmd::TailscaleAddr(Ipv4Addr::UNSPECIFIED).frame(),
            [5, 6, 0, 0, 0, 0]
        );
        assert_eq!(Cmd::ScreenSession(200).frame(), [2, 7, 200]);
        assert_eq!(
            Cmd::BluetoothRelease {
                req: 9,
                mac: [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
            }
            .frame(),
            [8, 8, 9, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
        );
    }

    #[test]
    fn decodes_partial_reads() {
        let mut d = Decoder::default();
        d.feed(&[4, 1, 87]);
        assert_eq!(d.next_frame(), None);
        d.feed(&[3]);
        assert_eq!(d.next_frame(), None);
        d.feed(&[5]);
        assert_eq!(d.next_frame(), Some(vec![1, 87, 3, 5]));
        assert_eq!(d.next_frame(), None);
        // Even the length byte alone.
        d.feed(&[]);
        assert_eq!(d.next_frame(), None);
    }

    #[test]
    fn decodes_multiple_frames_and_keepalives() {
        let mut d = Decoder::default();
        d.feed(&[0, 4, 1, 87, 3, 5, 0, 5, 4, 50, 255, 5, 7, 1]);
        assert_eq!(d.next_frame(), Some(vec![]));
        assert_eq!(d.next_frame(), Some(vec![1, 87, 3, 5]));
        assert_eq!(d.next_frame(), Some(vec![]));
        assert_eq!(d.next_frame(), Some(vec![4, 50, 255, 5, 7]));
        assert_eq!(d.next_frame(), None);
        d.feed(&[2]);
        assert_eq!(d.next_frame(), Some(vec![2]));
        assert_eq!(d.next_frame(), None);
    }
}
