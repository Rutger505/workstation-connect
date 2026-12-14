# workstation-connect

Phone ↔ laptop link: Pixel 9 ↔ Arch/Hyprland laptop. Auto hotspot when the laptop is offline, KDE Connect (notifications, clipboard, files, trackpad) under Rutger's own UI.
README = how it works, **link protocol** (single source, the app repo points here), setup, waybar, log upload, selftest, socket, CLI.
Phone app: Rutger505/workstation-connect-android (KDE Connect fork, its own AGENTS.md).

## Rules

- **Git**: no PRs, never commit on `main` itself: branch in a worktree `../workstation-connect-<name>`, commit there, then in the main checkout `git pull --ff-only && git merge --no-ff <branch> && git push` (PR only for big renames). Public repo, MIT.
- `laptop/`: Rust `workstation-connect` (daemon, waybar, menu, clip/send/browse/screen, setup, update, selftest). bluer 0.17 + zbus 5 + nmcli + ureq. `spike/`: phase 0 experiments.
- Check: `cd laptop && cargo test && cargo clippy` (clean), `cargo build --release`.
- **Logging**: every change ships with `tracing` lines (setup `logging.rs`, config `log_level`/RUST_LOG): state changes `info`, decisions/skips/timings `debug`, failures `warn`/`error` with context (`{e:#}`), no silently swallowed errors, changes not repeats in loops. Never secrets or content (clipboard, notifications, keys).
- **Protocol** change: README section + `proto.rs` + app's `Proto.kt` together; bump `VERSION` in `Proto.kt` (phone reports it). Cmds 2/4 and flag 2 retired: never reuse.
- `build.rs` embeds the git commit; the update check only counts `laptop/` changes. Triggered by pushes (GitHub webhook → ntfy topic, `update/push.rs`), 30 min poll = fallback only.
- KDE Connect via D-Bus in `laptop/src/kde.rs`; API = kdeconnect-kde `core/*.h`, `plugins/*plugin.h` (Q_SCRIPTABLE/Q_PROPERTY).
- Rename `wsconnect` → `workstation-connect` is TRANSITIONAL (shim `src/bin/wsconnect.rs`, `src/migrate.rs`): remove once the laptop runs `workstation-connect.service` (README CLI section).
- Laptop install for real: dev-env optional group `workstation-connect` (`install/optional/workstation-connect.sh`). Pairing, nmcli hotspot connection, `workstation-connect setup` stay manual.

## Design decisions (Rutger)

- Own UI on everything; KDE Connect (headless kdeconnectd / the fork) only as engine. Reused as is: scrcpy (phone screen), Firefox Sync (tabs).
- Trigger: no known Wi-Fi in range OR Wi-Fi without internet (captive portal). Off on known Wi-Fi with internet, suspend, pause.
- Must work without a shared LAN (eduroam client isolation, train without Wi-Fi). Bluetooth = control channel only, never data.
- **Hotspot only** (2026-11-23): BT PAN on the laptop's MT7921 unusable (phone-gateway RTT 2-60 s, Wi-Fi off 2-6 s, kernel NETDEV WATCHDOG tx timeouts on the PAN iface). Want BT tethering back: git history (c150355 era) + newer kernel/firmware or a USB BT dongle.
- Switch networks exactly once, never flap: each saved Wi-Fi one try per session, `ignore_ssids` for train Wi-Fi. Open connections (Discord, websockets) drop + reconnect: accepted.
- Typing via phone: trackpad keyboard button (phone IME → kdeconnectd mousepad, injected via luminous like the pointer).
- Out of scope: answering calls, ring phone/laptop, own laptop notification popups.

## Pitfalls

- **Classic BT RFCOMM**, not BLE (v4 and older were BLE GATT; phone LOW_POWER adverts missed by MT7921 after resume). Laptop pages the bonded phone; phone only listens.
- Own SDP over L2CAP PSM 1 (`sdp.rs`) + direct RFCOMM connect, security Medium. Never BlueZ ConnectProfile: browses once per bluetoothd run, then `NotAvailable` forever.
- bluer 0.17 `connect` resolves while still paging (first send `ENOTCONN` <1 ms): keep `btsock::settled` after every bluer connect.
- Every bluetoothd D-Bus call needs a timeout (`phone.rs` `CALL`): after S4 resume bluetoothd can stop answering; bluer then waits 120 s, zbus forever.
- bluetoothd 5.87 segfaulted (SEGV_ACCERR) repeatedly while the daemon ran (2026-11-15); trigger unknown, not reported upstream.
- Never hold a tokio `watch` `borrow()` guard across `send`/`send_replace` on the same channel: deadlock (00509d3).
- Never `cargo install --git` with a kept `--target-dir`: git sources aren't content-fingerprinted, it reinstalls the old build. `update` clones + `cargo install --path`.
- kdeconnectd can hang for days with its name on the bus (every call times out, pairing silently fails): every kdeconnectd call needs a timeout (`kde.rs` `CALL`); watchdog in `daemon.rs` restarts its unit. kdeconnectd never re-finds a Bluetooth adapter that was gone (suspend unloads btusb): `bt_adapter_watch` restarts it when the adapter is back. Its own logs: QT_LOGGING_RULES drop-in from `setup`, never `kdeconnect.plugin.*` (content).
- No shared LAN (eduroam): KDE Connect only finds the phone via custom devices = Tailscale IPs (protocol v6, `tailscale.rs`). kdeconnectd's `customDevices` is a real D-Bus property but Qt never emits PropertiesChanged: read it uncached.
- `NetChanged` (cmd 3) exists because a dead TCP KDE Connect link stays "connected" ~15 min after the laptop leaves a Wi-Fi.
- udev renames `bnep0` (e.g. `enp5s0f3u4`): never match a PAN iface by name.
- Captive-portal Wi-Fi is downed first, else it keeps the default route.
- Hotspot connection is set `802-11-wireless.hidden yes` by the daemon: NM probes the SSID instead of waiting for a scan.
- Trackpad on Hyprland: xdph has no RemoteDesktop portal → luminous for RemoteDesktop only, whitelist only `org.kde.kdeconnect.daemon` (never `remote_permission_check = false`); kdeconnectd must run in `app-org.kde.kdeconnect.daemon@workstationconnect.service` (instance alnum only: xdg-desktop-portal regex `@[[:alnum:]]*`, a `-` folds into the id → empty id; own build's unit + D-Bus activation, `laptop/kdeconnect/build`; `PartOf=workstation-connect.service`, so its restart takes kdeconnectd along), never bare/exec-once, else empty app ID and a hanging session. The portal also drops that id unless `org.kde.kdeconnect.daemon.desktop` is in its own XDG_DATA_DIRS: build links it into ~/.local/share/applications (empty id = luminous asks every session, AlwaysAllow greyed out). Setup in README.
- Phone typing: kdeconnectd sends text as keysyms; over EIS (luminous ≥0.1.15) it maps them to keycodes itself and upstream drops the modifier (`@` typed `2`): `laptop/kdeconnect/mousepad-eis-modifiers.patch` holds Shift/AltGr. Chars not on the active layout (é on plain `us`, emoji) are dropped; no fix laptop-side.
- Bluetooth `DeviceLink`s live on the BT provider's worker thread, `Device` on main: upstream removes a link via queued `destroyed` → sends in between hit freed memory (suspend segfault, #9). `device-link-teardown.patch`: link emits `aboutToBeDestroyed` (direct) from its destructor, `Device` drops it under `m_linksLock`. New link types on other threads must emit it too.
- Phone clipboard images: upstream kdeconnectd sets only a file:// URL (cliphist skips it): `clipboard-image-data.patch` sets image/png data; echo guard = `m_currentContent` holds the image decoded from the offered PNG (QImage compare also checks format).

- Shizuku `screen` route: scrcpy opens its tunnel sockets while `adb shell` (START) is still starting: stream connections can reach the phone before START (its ≤10 s socket retry covers it). Bump the `real_scrcpy` test (fake adb's command list) on every scrcpy upgrade.

## Hardware status

- Laptop: Acer A715-42G, MT7921 (Wi-Fi + BT). Also tested on Rutger's desktop (Omarchy, Realtek USB BT).
- Protocol v6 (Tailscale exchange), v7 (Tailscale paused flag), v8 (screen session + Shizuku `screen` route, laptop side only; real scrcpy 5.0.1 vs fake phone passes, `real_scrcpy` test): untested on hardware. Phone typing (trackpad keyboard button, Shift patch): works on the laptop (2026-12-07). v5 RFCOMM link: untested since the `btsock::settled` fix (e166f98). Auto hotspot flow untested since BT tethering was dropped.
