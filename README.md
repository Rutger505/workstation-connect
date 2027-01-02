# workstation-connect

Phone ↔ laptop link for a Pixel 9 and an Arch/Hyprland laptop.

- Phone app: [Rutger505/workstation-connect-android](https://github.com/Rutger505/workstation-connect-android),
  a KDE Connect Android fork (GPL) with its own home screen, auto hotspot (Bluetooth RFCOMM server +
  Shizuku tethering) and a trackpad with volume keys as mouse buttons plus a keyboard button (phone keyboard types into the focused laptop field).
- `laptop/`: `workstation-connect`, Rust daemon (Wi-Fi through iwd, Bluetooth trigger) + CLI + waybar module +
  action menu. Uses headless `kdeconnectd` over D-Bus as the engine for notifications, clipboard,
  files and pairing.
- `spike/`: phase 0 experiments (tethering via Shizuku, timing script).

## How it works

1. Laptop has no internet (no Wi-Fi, or Wi-Fi with captive portal/no internet). Wi-Fi scan: no saved
   network in range → ask the phone at once; else iwd gets `offline_secs` (15 s) to join it.
   Wi-Fi = iwd (D-Bus `net.connman.iwd`) with systemd-networkd for DHCP; nothing else is supported.
   Internet = a default route, and one of `http://ping.archlinux.org/nm-check.txt` and
   `http://connectivitycheck.gstatic.com/generate_204` answers as it should (a portal answers something
   else). Checked when the default routes or the Wi-Fi change and after resume, every 5 min while it
   works (one failure doesn't count, the next one 2 s later does), after 2 s doubling up to 30 s while it doesn't.
   Never asks: without a system battery (a desktop is wired; logged at start), without a Wi-Fi device in
   iwd, while `hotspot_connection` isn't saved in iwd (warned once, re-checked every 30 s while offline),
   or while a cable without internet goes before Wi-Fi (lower route metric: the hotspot would get no traffic).
   iwd not running, hanging or refusing access: status `wifi_error`, a fault (Faults, below), also while online.
2. Daemon sends "on" over Bluetooth; the phone starts its Wi-Fi hotspot. The daemon waits (≤10 s) for the
   phone's hotspot flag, then scans until iwd sees `hotspot_connection` and connects (retries, ~45 s
   total); a Wi-Fi without internet stays connected until that moment. A Wi-Fi with internet that came
   up meanwhile wins: phone off. No hotspot: phone off, 60 s cooldown, try again. Bluetooth tethering is gone (BT PAN on the MT7921 had 2-60 s
   RTT): the hotspot is the only way online, Bluetooth only carries on/off and state.
3. Hotspot connection drops: iwd gets 5 s to rejoin it (not when the phone says it's off or iwd took
   another network), then phone off, back to step 1.
4. Every 60 s the laptop checks for a saved Wi-Fi in range. Each one gets one try per session; if it
   has internet the phone is turned off, otherwise back to the hotspot.
5. Suspend or pause (menu): phone off. Laptop gone for 3 min (Bluetooth link lost): the phone turns
   itself off.

**KDE Connect over Tailscale**: without a shared LAN (eduroam client isolation, school Wi-Fi with the
hotspot off) KDE Connect's UDP broadcast never reaches the phone. Both run Tailscale, so each side
puts the other's Tailscale IPv4 in its KDE Connect custom devices (exchanged over Bluetooth, protocol
v6). Laptop: own address = IPv4 in 100.64.0.0/10 on `tailscale0` (checked every 15 s and on network
changes); the phone's (only if it's a peer in `tailscale status --json`; unchecked when Tailscale
isn't running) goes into kdeconnectd's `customDevices` (D-Bus property), merged: entries added
by hand stay, the daemon's own entry (`~/.local/state/workstation-connect/kdeconnect-custom-device`)
is replaced when the phone's IP changes. Then `forceOnNetworkChange`; again after every laptop
network change and kdeconnectd restart, and every 60 s while the phone's KDE Connect device has no
LAN link (phone switched networks). Re-checked every 5 min. Paused, or no phone paired in KDE
Connect (`kdeconnect_device`, else the first paired phone; checked every 15 s while there is none, so
`unpair` sticks): left alone, the phone's own custom device entry is enough to pair over Tailscale. Status `tailscale`:
`laptop`, `phone`, `phone_paused`. Phone's Tailscale app paused (v7 flag 32, Extreme Battery Saver; only
known while the Bluetooth link is up): `phone_paused` true, the kept phone address (still in the custom
devices) is dead: fault `tailscale-paused` (Faults, below), selftest e. fails with it.

Protocol v10 (both sides: `Proto.kt` in the app, `proto.rs`): classic Bluetooth (BR/EDR) RFCOMM,
service UUID `6f2b0010-3c1d-4e8a-9f41-7a5d2c9e0b10`, SDP name "Workstation Connect", channel via SDP
(laptop does its own SDP lookup, cached until a connect fails; not BlueZ ConnectProfile, which
browses a device once per bluetoothd run and then misses a service added later).
The phone listens (secure, bonded devices only); the laptop pages the bonded phone and keeps the
link up while awake, reconnecting when it drops. Several laptops may be connected at once.
- Framing, both directions: `[len: u8][payload: len bytes]`; `len` 0 = keepalive, ignored.
- Laptop → phone, 1 byte command: `0` off, `1` on (hotspot), `3` laptop's Wi-Fi changed/dropped:
  drop KDE Connect LAN links to it (sent on every change away from a Wi-Fi connection; else the dead
  TCP link stays "connected" ~15 min), `5` ping (phone answers with a state frame). `2` and `4`
  retired, never reuse.
- Laptop → phone, `6` Tailscale address (v6+ phones only): `[5, 6, a, b, c, d]`, the laptop's
  Tailscale IPv4 in network order; `0.0.0.0` = none (phone removes it). Sent after every connect once
  the phone's version is known, and whenever the laptop's `tailscale0` IPv4 changes. The phone
  keeps it as KDE Connect custom device (discovery without a shared LAN).
- Laptop → phone, `7` screen session (v8+ phones only): `[2, 7, req]`, `req` = request id (u8, laptop
  picks, echoed in the reply). The phone's Shizuku helper opens a TCP listener for one scrcpy session
  and the phone answers on that link with a screen reply (below). A new request (from any laptop)
  replaces the previous session. Used by `screen` when wireless debugging can't reach the phone
  ("Screen session wire format" below).
- Laptop → phone, `8` Bluetooth release (v9+ phones only): `[8, 8, req, a, b, c, d, e, f]`, `req` =
  request id (u8, laptop picks, echoed in the reply), then the device's MAC in written order
  (`AA:BB:CC:DD:EE:FF` → `0xAA … 0xFF`). The phone disconnects that Bluetooth device (a speaker it
  holds) through its Shizuku helper, waits up to 4 s for it to drop and answers with a Bluetooth
  release reply (below). Used by `bluetooth-release` before the laptop connects the device itself.
- Laptop → phone, `9` Bluetooth release reply (v10, only as answer to frame `131`): `[3, 9, req, status]`,
  status 0 released, 2 failed (reason in the laptop's log), 3 the device isn't connected to the laptop.
- Phone → laptop, state (>= 4 bytes, extra ignored): `[flags, battery %, signal 0-4|255, version,
  tailscale a, b, c, d]` (version 10), flags: 1 Shizuku ready, 4 hotspot on, 8 wanted, 16 last
  command failed, 32 Tailscale app paused (v7: Extreme Battery Saver; its VPN keeps a dead address,
  so the address is sent as `0.0.0.0`) (2 retired). Tailscale: the phone's Tailscale IPv4 (its VPN
  network only, never the carrier's CGNAT 100.64/10 address on mobile data), `0.0.0.0`
  or missing (v5 and older send 4 bytes) = none/unknown. Sent right after accept and on every change.
  Flag 128 never exists: it marks typed frames.
- Phone → laptop, typed frames (v8): first byte has bit 128 set, type = byte & 127; never state, unknown
  types ignored. `129` screen reply: `[129, req, status, port (u16), session (u32), key (32 bytes), n,
  n × IPv4 (4 bytes)]`, all integers network order. Status 0 ok, 1 no Shizuku helper, 2 failed (reason
  in the app log); error replies end after `status`. Port: the helper's TCP listener (all interfaces,
  only while the session lives, never 0). Session: random u32, not secret. Key: 32 random bytes,
  one-time secret of that session (only sent over this encrypted, bonded link; never logged). Addrs:
  the phone's up, non-loopback IPv4s (hotspot gateway, Wi-Fi, Tailscale), n ≤ 8 (frame ≤ 74 bytes).
  Extra bytes after the addresses are ignored.
  `130` Bluetooth release reply (v9): `[130, req, status]`, status 0 released, 1 no Shizuku helper,
  2 failed, followed by a UTF-8 reason (≤ 200 bytes; parsed lossily), 3 the device isn't connected
  to the phone; other statuses = unknown (newer phone).
  `131` Bluetooth release request (v10): `[131, req, a, b, c, d, e, f]`, MAC in written order. The phone
  tries to connect a Bluetooth audio device and it doesn't come up, so every connected laptop is asked
  to disconnect it (BlueZ `Disconnect`) and answers with command `9`; then the phone connects it.

**Screen session wire format** v1 (laptop `screenwire.rs`, app `ScreenWire.kt`): the laptop connects
to `addr:port` from the screen reply over plain TCP (tries all addrs + the phone's Tailscale IP in
parallel, first handshake wins), one connection per byte stream: 1 control connection, then 1 stream
connection per scrcpy socket (index 0 video, 1 audio, 2 control, opened in that order).
- Client hello, plain, 27 bytes: `"WSCS"`, version `1`, session (u32 BE), kind (`0` control, `1`
  stream), stream index (u8, `0` for control), client nonce (16 random bytes).
- Server: closes at once if the session isn't the live one; else sends its nonce (16 random bytes,
  plain). Nothing else before the client proved the key.
- Keys: `HKDF-SHA256(ikm = session key, salt = client nonce ‖ server nonce, info = "wsc-screen 1 c2s"`
  resp. `"wsc-screen 1 s2c")`, 32 bytes each.
- Records, both ways: `[len u32 BE][AES-256-GCM ciphertext ‖ 16-byte tag]`, `len` = ciphertext + tag
  (17 ..= 4 MiB + 17); nonce = 4 zero bytes ‖ u64 BE record counter (per direction, from 0); AAD = the
  27-byte hello. Plaintext = `[type][body]`: `0` AUTH (empty), `1` OK (empty), `2` ERR (UTF-8 reason),
  `3` PUSH (jar ≤ 4 MiB), `4` START (server args after the class name, `\0`-joined, first = scrcpy
  version), `5` STOP (empty), `6` OUT (one UTF-8 output line, no newline), `7` EXIT (i32 BE), `8` DATA
  (1 ..= 64 KiB stream bytes).
- First client record = AUTH; the server accepts only a 17-byte record there; fails to decrypt or no
  AUTH within 5 s = close (5 failed auths end the session). Control: server answers OK. Stream: server
  connects `localabstract:scrcpy_<scid>` (scid from START; retry 100 ms, ≤ 10 s), then OK, or ERR +
  close; then DATA both ways, TCP close = EOF. The laptop opens stream i+1 only after stream i's OK.
- Control, laptop → phone: PUSH (→ OK/ERR), START (→ OK/ERR), STOP; phone → laptop: OUT, EXIT (session
  ends). EOF on control = STOP. STOP/EOF only acts on the control connection that sent START: the
  laptop closes the losers of its parallel connect right after their handshake (no-op for the phone).
- Test vector (both sides assert it): key `00 01 … 1f`, session `01020304`, control, client nonce
  `a0 a1 … af`, server nonce `b0 b1 … bf`:
  - hello `5753435301010203040000a0a1a2a3a4a5a6a7a8a9aaabacadaeaf`
  - c2s key `346cb6dfb0b516ee54a0e16e59b4e63b837b710570103ed390b0f941bf3a0620`
  - s2c key `e67ad696efc17695dfacb82d8c1b326959c0235fb059a02656dd0d962f315331`
  - c2s record 0, AUTH: `000000114babdf2e63ec83d8f952f4b4497b94055d`
  - s2c record 0, OK: `00000011ce40654f45ec4d3edda908bdfa454a71e7`
  - c2s record 1, START `5.0.1\0scid=12345678\0tunnel_forward=true`:
    `00000038d51ab91c67280e5ac87f1fa903b09b220c36383fa7b79dd2d51861fd8ee5376b7c8934713f42744051c66bca27974779ae402c9f6a66aa4c`

## Setup

**Phone**
1. Install Shizuku (Play Store), start it via wireless debugging (again after every reboot).
2. Install the app ([APK](https://cdn.rutgerpronk.com/artifacts/workstation-connect/workstation-connect.apk)),
   work through **Nog instellen**, pair the laptop, turn on **Internet delen → Automatisch**.
3. Hotspot settings: note SSID + password.

**Laptop**
```
sudo pacman -S wl-clipboard scrcpy android-tools zenity   # optional actions
mkdir -p ~/.cargo/bin   # any dir on the user manager's PATH works
curl -fL https://github.com/Rutger505/workstation-connect/releases/latest/download/workstation-connect -o ~/.cargo/bin/workstation-connect
chmod +x ~/.cargo/bin/workstation-connect
workstation-connect kdeconnect build   # engine: our patched kdeconnect, see "kdeconnect patch" (removes Arch's kdeconnect)
mkdir -p ~/.config/workstation-connect ~/.config/systemd/user
cp laptop/dist/config.example.toml ~/.config/workstation-connect/config.toml   # edit
cp laptop/dist/workstation-connect.service ~/.config/systemd/user/

# pair the phone once via normal Bluetooth (desktop Bluetooth menu, or phone: Settings → Connected
# devices → Pair new device; bluetoothctl pair <phone MAC> works too). No BlueZ config changes needed.

# hotspot (config: hotspot_connection = its SSID, required): turn the hotspot on by hand once
# (app: "Nu aanzetten"), then
iwctl station <wlan> connect "<SSID>"   # saves it in iwd; the daemon runs as your user, who must be in group wheel or network
# Old configs: `bt_connection` and `hotspot` are obsolete, ignored (daemon logs a warning): remove them

# trackpad: kdeconnectd injects input via the RemoteDesktop portal, which xdg-desktop-portal-hyprland
# lacks. Route it to luminous and whitelist only KDE Connect, so it skips luminous' permission
# dialog. First use asks once which screen the cursor lives on.
sudo pacman -S xdg-desktop-portal-luminous   # chaotic-aur
mkdir -p ~/.config/xdg-desktop-portal ~/.config/xdg-desktop-portal-luminous ~/.local/share/dbus-1/services
printf '[preferred]\ndefault=hyprland;gtk\norg.freedesktop.impl.portal.RemoteDesktop=luminous\n' \
  > ~/.config/xdg-desktop-portal/hyprland-portals.conf
echo '{"remote": ["org.kde.kdeconnect.daemon"]}' > ~/.config/xdg-desktop-portal-luminous/whitelist.json
# kdeconnectd runs in its app unit app-org.kde.kdeconnect.daemon@workstationconnect.service (portal app ID),
# also when D-Bus activates it: `kdeconnect build` writes the unit + D-Bus activation file and links
# org.kde.kdeconnect.daemon.desktop into ~/.local/share/applications (the portal needs it to keep the app ID)

# KDE Connect over a shared LAN, or over Tailscale without one (Tailscale up on both): ufw (default deny
# incoming) must let KDE Connect in on every interface (workstation's optional group workstation-connect does this):
sudo ufw allow 1714:1764/tcp
sudo ufw allow 1714:1764/udp

workstation-connect setup   # once, after pairing in the app: laptop notifications → phone, Bluetooth link, share_dir,
                            # kdeconnectd logging drop-in (restarts kdeconnectd when it changed)
systemctl --user enable --now workstation-connect
journalctl --user -fu workstation-connect

# another phone: `workstation-connect unpair` (KDE Connect, Bluetooth bond, the daemon's state), set
# `phone` (and `kdeconnect_device`, if set) in config.toml, restart the daemon, then pair as above
```

**Waybar**
```jsonc
"custom/phone": {
  "exec": "workstation-connect waybar",
  "return-type": "json",
  "on-click": "workstation-connect menu"
}
```
Phone battery comes from the Bluetooth link when in reach, else from KDE Connect (no signal icon: Rutger dropped it). Battery icon = Nerd Font
battery icons (charging set only when KDE Connect reports charging; the Bluetooth frame has no flag).
CSS classes: `idle`, `nophone`, `offline`, `activating` (also during a selftest), `tethered`, `paused`, `down`
(extra flag classes below, e.g. `tailscale-paused`: see How it works). Every warning sign `󰀦` in the text comes with
class `warning`: colour the bar by that one. Each class change is logged to the journal
(`journalctl --user -t workstation-connect-cli`) and uploaded with the logs.
Outdated install (a newer GitHub release than the installed `v<n>`): text gets `󰚰`, tooltip shows `installed → latest`,
class becomes `["<class>", "outdated"]`. Checking and updating is its own systemd user unit, `workstation-connect-update`
(`workstation-connect update-listen`, same setup as fastui's `fastui-update`); the daemon shows what it reports over the
socket. It checks at start (failed checks retried after 5 s, doubling up to 5 min, until one succeeds: boot without DNS
yet), on every published release (GitHub webhook → ntfy.rutgerpronk.com topic; also on each stream (re)connect), when the daemon asks
with SIGUSR1 (daemon start, network reconnect, menu opens) and every 30 min as fallback, by reading the latest release's
`update.json` (no API quota).
- `auto_update = true` (default): installs at once, no click: `workstation-connect update` in the transient user unit
  `workstation-connect-update-run` (`systemd-run --user --wait`), then the listener re-execs the new binary. Class adds
  `updating` meanwhile. Failed: class adds `update-failed`, that commit is retried after 30 min (a newer commit at once;
  state in `~/.local/state/workstation-connect/update.failed`), menu gets **Update workstation-connect**. Logs:
  `journalctl --user -u workstation-connect-update` (listener), `-u workstation-connect-update-run` (update).
- `auto_update = false`: only the marker; menu gets **Update workstation-connect**. The listener reads the config at its
  start: `systemctl --user restart workstation-connect-update` after a change.
After an update the running `workstation-connect waybar` re-execs the new binary (same pid + stdout) once the
daemon restart ends its watch: new bar output without restarting the bar.
Something wrong (Faults, below): text gets `󰀦`, class `warning` plus the fault's own, tooltip says what.
Connect sequence in the journal (`phone link: …`): connecting → SDP: RFCOMM channel N in X ms
(pages the phone; skipped with a cached channel) → RFCOMM connected in X ms → `phone connected:
first state X ms after RFCOMM connect`. Status says connected only after the
first state frame. Idle link: ping every 60 s (15 s to answer); after resume a ping with 5 s to
answer, else reconnect (every 1 s for 20 s, then 2/5/10/30/60 s backoff).

**Log upload** (private S3 bucket `workstation-connect-logs` on `https://cdn.rutgerpronk.com`, SeaweedFS,
path-style, SigV4, region us-east-1): `workstation-connect logs-key <access> <secret>` writes the write-only
key to `~/.config/workstation-connect/logs.env` (mode 600, never in the repo; lines
`WORKSTATION_CONNECT_LOGS_ACCESS_KEY=…`, `WORKSTATION_CONNECT_LOGS_SECRET_KEY=…`; the old
`WSCONNECT_LOGS_*` names are rewritten at daemon start), used from the next upload on, no restart. No file: upload off (one info line).
- Object: `laptop/<hostname>/<YYYY-MM-DD>/<HHMMSS>-<reason>.log` (UTC), text/plain. Header (host,
  version, kernel, reason, time), then the user journal of `workstation-connect`, `workstation-connect-update`, `workstation-connect-update-run`,
  `workstation-connect-kdeconnect-build` and
  `app-org.kde.kdeconnect.daemon@*` since the last successful upload (cursor in
  `~/.local/state/workstation-connect/upload.cursor`; first time: last hour), the CLI action lines
  (journal identifier `workstation-connect-cli`, own cursor), plus best effort the system
  journal of `bluetooth.service` and Bluetooth kernel lines (needs journal read access). Newest
  ~1 MB.
- Reasons: `kde-restart` (kdeconnectd restarted or restart failed: watchdog or Bluetooth adapter back, below), `start` (daemon start, so also after an update), `link-ok` / `link-fail` (phone link
  connected / 3 connects failed in a row outside the 20 s after resume), `hotspot-ok` /
  `hotspot-fail` (hotspot join outcome), `update` (auto-update failed), `warn` (the daemon logged a
  WARN/ERROR line, `logs::WarnTrigger`; not the uploader's own, else a failed upload causes the next one), `periodic` (every 30 min
  while online, only with new lines: DEBUG/TRACE and the uploader's own lines don't count), `selftest`, `action-fail` (menu/CLI action failed).
- Limits, like Fastify's: triggers within 5 s become one upload, then min 5 min between counted attempts (failed ones too), max 12
  successful uploads per rolling 24 h (failed attempts don't count: offline they would use up the day; times in
  `~/.local/state/workstation-connect/upload-recent`, so a restart doesn't reset the cap);
  still limited when the timer fires → it waits again. `periodic` has its own clock, doesn't count and never waits for these limits: it sends every line so far, so a waiting upload is done with it too;
  `selftest`, `action-fail` and `upload` requests over the socket go out right away, no limits.
- Failed upload: cursor stays, reason kept, retried at the next trigger or network reconnect (within the limits).
- The daemon logs KDE Connect changes (reachable, link types, loaded plugins, D-Bus errors) and its
  own KDE Connect actions, so input/notification/clipboard problems show up there too.
- Phone notifications: one line each under an id (hash of Android's notification key), the same one the app logs when it
  sends it: `popup shown`, `received, silent`, or the warning `received but no popup within 10 s` (so it uploads). App
  names only, never titles or text. Needs no setup: the daemon listens on the session bus (`BecomeMonitor`).
- kdeconnectd itself logs almost nothing by default. The daemon (at start) and `setup` write
  `~/.config/systemd/user/app-org.kde.kdeconnect.daemon@.service.d/workstation-connect-logging.conf`
  (`Environment=QT_LOGGING_RULES=kdeconnect.core.debug=true`): discovery, link up/down, pairing,
  plugin loading. No `kdeconnect.plugin.*` (clipboard/notification content). When it
  changed, a running kdeconnectd is restarted once; Qt debug lines are journal priority 7, the upload takes all priorities. Its constant
  `Converting IPv6 QHostAddress` lines are left out of the upload.

**Faults**: one list, decided in `laptop/src/faults.rs`. The daemon puts it in the status (`faults`), bar and menu show
exactly that; a fault that lasts also gives a desktop notification (`notify-send`, 30 s), again every 15 min.

| Fault | Bar class | In the bar after | Notification after |
|---|---|---|---|
| iwd unusable (`wifi_error`) | `wifi-error` | at once | 2 min |
| phone's hotspot not saved in iwd (`hotspot_saved` false, checked every 5 min, also while online) | `wifi-error` | at once | at once |
| `error` (hotspot failed or can't be joined, Shizuku not running, socket…), not for a phone out of reach or Wi-Fi switched off | | at once | at once |
| phone not paired over classic Bluetooth, or bond lost: pair it in the Bluetooth menu | `not-paired` | at once | 2 min |
| phone paged fine, but its RFCOMM service didn't answer 3 tries in a row (app not running, no Bluetooth permission) | `service-missing` | at once | 2 min |
| phone on Bluetooth but KDE Connect not connected (`kde_connected` false), not while activating | `kde-disconnected` | 30 s | 2 min |
| Tailscale paused on the phone | `tailscale-paused` | at once | 2 min, only while KDE Connect isn't connected (then instead of the one above) |
| kdeconnectd hung (watchdog, below) | `kde-hung` | at once | 5 min |
| kdeconnectd without link providers | `kde-no-providers` | 30 s | 5 min |
| auto-update failed (not while offline) | (`update-failed`) | at once | at once |
| kdeconnect rebuild needed or failed | | at once | at once |

Paused: only the last two. Selftest: none. No notification server (before login): shown once it runs. Changes are
logged as `faults changed`, notifications as `fault notification`. A crashing daemon isn't covered here: workstation's
`workstation-crash-watch` does that.

**kdeconnectd watchdog**: kdeconnectd can hang with its name still on D-Bus (main thread stuck,
every call times out, pairing silently fails). Every kdeconnectd call has a 30 s timeout. The daemon
probes it every 2 min (`selfId`, 5 s timeout; sooner, ≥30 s apart, when a KDE Connect call timed
out), also while paused. Not on the bus = fine (D-Bus activation starts it, or the graphical session). 2 hung probes in a row:
logs its threads' kernel wait channels, `systemctl --user restart app-org.kde.kdeconnect.daemon@workstationconnect.service`,
log upload; at most one restart per 10 min (skip logged once). Running outside that unit: no
restart, error in the status. Answers and not paused: also checks some link provider besides
`loopback` is on; none (e.g. turned off by hand) → warns, state `no_providers`, re-enables them like `resume`. Status `kde_health`: `state` =
`unknown | ok | not_running | hung | no_providers`, `last_restart` (unix s), `restart_error`.

**Bluetooth adapter back**: kdeconnectd's Bluetooth backend looks for an adapter only at start
and resume, never again (`No local bluetooth adapter found`). On this laptop btusb is unloaded on
every suspend (`/usr/lib/systemd/system-sleep/btusb-workaround`, MT7921) and hci0 needs ~2.5 s
after resume, so kdeconnectd lost Bluetooth after every suspend. The daemon watches bluez (adapter
removed/added, Powered) and when the adapter comes back after a gap: 3 s settle, then restarts the
kdeconnectd unit (same status fields + `kde-restart` upload). Skipped when its unit isn't active
or its `bluetooth` link provider is off (pause); at most one per 30 s.

**Selftest**: `workstation-connect selftest [--no-hotspot] [--no-send]` prints PASS/FAIL/SKIP per step with
timings (exit code 1 on any FAIL):
- a. versions (CLI, daemon, phone app protocol), daemon reachable, up to date, config,
  `hotspot_connection` saved in iwd (laptop), `logs.env`.
- b. phone link (in the daemon): connects now if needed (timed), ping round trip over RFCOMM, phone
  state (battery, signal, Shizuku, hotspot flags).
- c. hotspot (in the daemon, auto logic on hold, mode `selftest`, waybar class `activating`; ≤60 s +
  restore; skipped on a desktop): phone on → hotspot flag → join `hotspot_connection` → internet
  check (How it works, 1) → phone off → previous Wi-Fi back (also on error/timeout).
  Already on the hotspot: left on.
- d. KDE Connect: kdeconnectd answers (hung: FAIL, rest skipped), logging drop-in, kdeconnectd on D-Bus, phone device, paired, reachable + link types, key plugins
  (mousepad, notifications, sendnotifications, clipboard, ping; no remotekeyboard/remotecontrol: app drops those receivers),
  trackpad portal config, KDE Connect ping to the phone. D-Bus errors verbatim.
- e. KDE Connect over Tailscale: laptop has a `tailscale0` IPv4, phone reported its Tailscale IP
  (v6 app) and its Tailscale app isn't paused (v7), it's in kdeconnectd's custom devices.
- Then: report + logs uploaded (reason `selftest`), report handed to Rocky in a new T3 Code thread
  (workstation's `t3-thread start --title "workstation-connect selftest" workstation-connect -`); prints
  the thread link (`t3-thread show --json`), else its id. Fails: says so, report stays in the bucket.

Daemon socket `$XDG_RUNTIME_DIR/workstation-connect.sock`, one request line, one JSON answer line:
`status | pause | resume | toggle`, `check` (update check now, answers with the status once it's
done; at once while an auto-update runs or without a running update listener), `watch` (status line on every change), or JSON
`{"cmd": "selftest_link"}`, `{"cmd": "selftest_hotspot"}` (→ `{"steps": [{name, res, ms, detail}]}`),
`{"cmd": "upload", "reason": "<reason>", "report": "…"}` (→ `{"key": …}`, null when upload off),
`{"cmd": "screen_session"}` (phone opens a screen session, protocol cmd 7; → `{"session": "<8 hex>",
"port": n, "key": "<64 hex>", "addrs": ["a.b.c.d", …], "tailscale": "<phone Tailscale IPv4>"|null}`,
the key is secret: never log it; errors when the link is down, the app predates v8 or Shizuku is off),
`{"cmd": "bluetooth_release", "mac": "AA:BB:CC:DD:EE:FF"}` (phone disconnects that device, protocol
cmd 8; → `{"status": "released" | "not_connected"}`; errors for a malformed MAC, link down, app
older than v9, Shizuku off, or the phone's failure reason; waits ≤ 6 s for the phone);
`{"cmd": "update_report", "check": {…}, "update": {…}|null}` (from the update listener: fills the status fields below; → `{}`);
errors `{"error": "…"}`. Status has `version` (the running daemon's, `v<n>`) and `commit` (its full build commit),
`update` (only when outdated: `installed`, `latest`, `state` = `available | updating | failed`) and
`update_check` (last finished check: `at` unix seconds, `outcome` = `up_to_date | outdated | failed`,
`latest` release version, `error`; null before the first check or with an unknown build commit),
`wifi_error` (why iwd can't be used, null when it can; laptop only), `hotspot_saved` (iwd has the phone's hotspot; laptop only, null: not checked yet; false = a fault, like `wifi_error`), `faults` (list of `key`, `class` (string or null), `title`, `body`: see Faults), `kde_connected` (phone connected in KDE Connect; null: unknown), `kde_health` (kdeconnectd watchdog, see above), `tailscale` (`laptop`, `phone`: Tailscale IPv4s or null; `phone_paused`; see How it works).

CLI: `workstation-connect status | pause | resume | toggle | menu | clip | send [files] | browse | screen | bluetooth-release <MAC> | setup | unpair [--keep-bluetooth] | update | logs-key | selftest | kdeconnect build | kdeconnect check`.
- `unpair`: forgets the phone on the laptop, each step best-effort, summary per step (`OK`/`SKIP`/`FAIL`),
  exit code 1 on any failure: KDE Connect `unpair` on the phone's device (`kdeconnect_device`, else the
  first paired phone; kdeconnectd sends `pair: false`, so a reachable phone's app drops the pairing too,
  otherwise remove the laptop in the app), the phone's Tailscale IP the daemon put in kdeconnectd's
  custom devices (+ `~/.local/state/workstation-connect/kdeconnect-custom-device`), the remembered
  `screen` address (`screen.json`; adb's own pairing stays), and the Bluetooth bond (link keys) of
  `phone`, unless `--keep-bluetooth`. config.toml isn't touched: it prints what to change for another
  phone. The running daemon manages the phone's custom device only while KDE Connect has a paired phone
  (checked every 15 s while there is none), so it doesn't re-add it; without the bond its link shows
  `not-paired` and never starts a Bluetooth pairing itself. Logs to the journal like the actions.
- `bluetooth-release <MAC>`: asks the phone to disconnect a Bluetooth device (e.g. a speaker) so the
  laptop can connect it; connecting is the caller's job (a workstation script runs this, then
  `bluetoothctl connect`). Prints `released` or `not connected on the phone`, exit 0; anything else
  (daemon not running, link down, old app, Shizuku off, phone failed) → reason on stderr, exit 1, at
  once when the daemon or link is down. Logs to the journal like the actions.
- `pause`: auto hotspot off and KDE Connect fully off (all link providers); `resume` restores them.
  The disabled list lives in `~/.local/state/workstation-connect/kde-paused-providers` (kdeconnectd
  keeps them off across reboots, so the list must survive them too); no list on resume → `lan` +
  `bluetooth`. The daemon doesn't stay paused across its restarts or reboots: the watchdog then turns
  them back on.
- `menu`: workstation-menu/walker/fuzzel/wofi/rofi (dmenu mode), first found; override with `menu = [...]` in config.
  First line: installed version + update state from a fresh check (socket `check`, waits at most
  3 s, usually under 1 s), e.g.
  `workstation-connect v12 · up to date` / `· newer version on GitHub (v13)` / `· update check failed`
  / `· daemon not running, update state unknown`. Current faults follow it by title. Picking it does nothing.
- `screen`: scrcpy over wireless debugging (on anyway for Shizuku; Android keeps it on only while
  the phone is on Wi-Fi, not while it runs the hotspot). Finding the phone, first that works: ready
  adb device (stale/offline network entries dropped) → mDNS (same network) → last working ip:port
  (`~/.local/state/workstation-connect/screen.json`) → phone's Tailscale IP (from the daemon) + last
  port (no shared LAN; port only known after one working connection, e.g. on the same Wi-Fi). mDNS =
  `adb mdns services` (adb's own backend, no avahi). Each address gets a 2 s TCP probe before `adb connect`. First time: `adb pair <ip:port> <code>`.
  None of that works (or no adb installed): **Shizuku route**, needs only the app (v8+) with Shizuku
  running and the daemon's link. `screen` asks the daemon for a session (`screen_session`), connects
  to the phone's helper (all addrs + Tailscale IP in parallel, first handshake wins; streams then use
  that address), and runs `scrcpy --serial workstation-connect --tunnel-host 127.0.0.1 --tunnel-port
  P --force-adb-forward --stay-awake` with `ADB` = an `adb` symlink to this binary (fake adb,
  `adb_shim.rs`; also `workstation-connect adb-shim …`, hidden) and `WSC_SCREEN_SOCK` = a unix socket
  of the `screen` process, both in a private dir `$XDG_RUNTIME_DIR/workstation-connect-screen-<pid>-<n>`
  (removed when scrcpy closes). The shim answers `start-server`, `devices -l`, `forward` (no-op: P
  is `screen`'s own listener) locally, sends push (server jar only) + `shell … app_process …
  com.genymobile.scrcpy.Server` as PUSH/START over the control connection (server output → its
  stdout, exit code from EXIT), anything else exit 1 + warn. Each socket scrcpy opens on P = one
  stream connection, in order. The key stays in the `screen` process (never in the shim, never
  logged). Both routes fail: one notification with both reasons (app too old, Shizuku off,
  unreachable / phone not found). Never `--turn-screen-off` (Rutger wants the screen on).
- Actions (`menu`, `clip`, `send`, `browse`, `screen`) log to the journal (`workstation-connect-cli`)
  as well as a terminal. Failure: error line, desktop notification (notify-send) with the reason,
  log upload `action-fail` via the daemon.
- `clip`: checks the clipboard type first (`wl-paste --list-types`, wl-clipboard; mime types only). Sends text; image/copied files/empty: not sent (phone can't receive files from the clipboard yet), warn with the mime type + notification. Type unreadable: sends anyway.
- `browse`: mounts the phone over sftp (kdeconnectd) and opens it with xdg-open.
- `update`: downloads the latest GitHub release (`update.json`: `version`, `commit`, `url`, `sha256`, `size`) next to
  the `workstation-connect` on PATH, checks size + sha256, runs it (hidden `--build-commit` must be the release's
  commit, which also proves it loads on this system), renames it into place, then restarts the daemon if active.
  Anything wrong: the installed one stays. One at a time (lock `~/.cache/workstation-connect/update.lock`). Test
  override: `WORKSTATION_CONNECT_UPDATE_URL` (manifest URL). Releases: `.github/workflows/release.yml` tests, builds
  and publishes `v<n>` (binary for x86_64, glibc >= 2.39) for every push to main touching `laptop/`; a red build
  publishes nothing. A local build with the same or a higher `v<n>` isn't auto-replaced, `update` does. Menu runs it
  via `xdg-terminal-exec`, else `$TERMINAL -e`. `--version` shows `v<n>`: first-parent commits
  touching `laptop/` since the base in `laptop/build.rs` (v1 = first one after it). Without git
  history (shallow clone): `unknown`, and an unknown commit means no update check. Selftest and
  log uploads add the short commit: `v3 (abc1234)`. Updaters before v1 need the commit in
  `--version` (TRANSITIONAL: printed when the parent is `workstation-connect update`).
- `daemon` start keeps the user units equal to the shipped `dist/workstation-connect.service` and
  `dist/workstation-connect-update.service` (`laptop/src/unit.rs`): written when missing or outdated, enabled only when
  missing, the update listener also (re)started.

## Build

```
cd laptop && cargo test && cargo build --release   # release builds and publishing: CI (release.yml)
```
Real scrcpy (installed) against the fake phone, checks its adb usage still matches the shim:
`cargo build && WSC_TEST_BIN=$PWD/target/debug/workstation-connect cargo test real_scrcpy -- --ignored`.
`src/net.rs` against a real iwd on simulated radios (two access points, captive portal; own network
namespaces and D-Bus, needs sudo; packages in the script's header), from `laptop/`:
`test/iwd-rig "$(ls -t $PWD/target/debug/deps/workstation_connect-* | grep -v '\.' | head -1)" real_iwd --ignored --nocapture`.
Phone: see `WORKSTATION-CONNECT.md` in the app repo.

## Phase 0 spike

`spike/hotspot`: minimal app that starts tethering via Shizuku and logs timings.
`spike/measure <nm-connection>` (NetworkManager, from before iwd): time to link, time to internet, download speed.

**kdeconnect patch** (`laptop/kdeconnect/`): stock kdeconnectd runs a Bluetooth inquiry + SDP
paging every 30 s even while the phone is linked over BT; on the MT7921 that steals radio time
from the link (trackpad p90 ~0.5 s late). The patch skips discovery while any BT peer is linked
(fine for one phone; a second BT peer isn't found meanwhile). More patches: `mousepad-eis-modifiers.patch`
(Shift/AltGr for phone typing), `clipboard-image-data.patch` (phone clipboard images land as image/png data
instead of a /tmp file URL, so cliphist keeps them; temp files deleted), `device-link-teardown.patch` (crash on
suspend, issue #9: a BT link freed on its worker thread stayed in the device's link list until a queued signal,
so a send in between used freed memory; now dropped under a lock from the link's destructor),
`payload-connection-failed.patch` (backport of upstream 78fd50bd: a notification waits for its icon, and a failed icon
download never ended, so neither that popup nor later ones with the same icon came up; now shown without icon;
drop it once the pinned release has it). `build` compiles the pinned
kdeconnect-kde release (`pin`) + patches into `~/.local/share/workstation-connect/kdeconnect` (no pacman
package, so Arch upgrades can't replace it; issue #3), writes the user unit
`app-org.kde.kdeconnect.daemon@workstationconnect.service` + D-Bus activation file, removes Arch's
`kdeconnect`. That unit is `PartOf=workstation-connect.service`: `systemctl --user restart workstation-connect`
(also auto-update, crash restart) restarts kdeconnectd too, a stop stops it; D-Bus activation starts it again
when the daemon calls it. It only runs within a graphical session (`Requisite=graphical-session.target`:
a GUI app, it aborts without a display); on a text console the daemon doesn't call it and logs one
`waiting: no graphical session`, then picks it up within 15 s of the session coming up. The recipe (pin, patch, deps, build, unit template) is embedded in `workstation-connect` and
run from `~/.cache/workstation-connect/kdeconnect/recipe`, so a pin bump arrives with the auto-update.
- `workstation-connect kdeconnect build`: foreground, prompts for sudo (missing deps, removing Arch's
  package). Current → exits right away, `FORCE=1` rebuilds. `kdeconnect check`: exit 0 current, 1 needs
  rebuild (recipe or qt6-base changed, unresolved library; or only unit/D-Bus file outdated: the no-op
  build rewrites them, no compile), 2 not built.
- Daemon: checks at start + hourly; not current → warns, rebuilds in the transient user unit
  `workstation-connect-kdeconnect-build` (Nice 15, idle IO, never prompts; log:
  `journalctl --user -u workstation-connect-kdeconnect-build`), tooltip `kdeconnect build: …`. Failed (exit 3 =
  sudo needed: run `kdeconnect build` in a terminal): retried after 24 h or when the reason changes (state
  `~/.local/state/workstation-connect/kdeconnect-build.failed`).
- `selftest` "kdeconnect BT patch": build current AND the bus owner of `org.kde.kdeconnect` runs from the
  prefix; "Arch kdeconnect package" fails while Arch's is still installed.
- Compiles go through ccache (`~/.cache/workstation-connect/kdeconnect`), unchanged files are reused
  across versions.
