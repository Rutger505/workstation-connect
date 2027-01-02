# workstation-connect: agent notes

Phone ↔ laptop link: Pixel 9 ↔ Arch/Hyprland laptop. Auto hotspot when the laptop is offline, KDE Connect (notifications, clipboard, files, trackpad) under Rutger's own UI. One Rust binary in `laptop/`; `spike/` = phase 0 experiments, unmaintained.
README = spec: behaviour, **link protocol** (single source, the app repo points here), screen session wire format, socket, setup, waybar, CLI. This file = where and how to change things.
Phone app: Rutger505/workstation-connect-android (KDE Connect fork, its own AGENTS.md + WORKSTATION-CONNECT.md).

## Commands

```bash
cd laptop
cargo clippy -q --all-targets --message-format=short --color=never   # must be clean
cargo test -q                          # inline #[cfg(test)] modules, no phone/iwd/BT needed
cargo test -q logic::                  # one module or name substring
cargo build -q && WSC_TEST_BIN=$PWD/target/debug/workstation-connect cargo test -q real_scrcpy -- --ignored   # real scrcpy vs fake phone
test/iwd-rig "$(ls -t $PWD/target/debug/deps/workstation_connect-* | grep -v '\.' | head -1)" real_iwd --ignored --nocapture   # net.rs vs real iwd (hwsim, ~1 min, sudo)
bash -n kdeconnect/build               # after editing the kdeconnect build script
```

- `cargo fmt` is fine (code is rustfmt-formatted, a few hunks of drift in `screen*.rs`/`update.rs`): keep unrelated reformatting out of commits.

## Map (`laptop/src/`)

- `main.rs`: clap `Command` → module; `adb` argv0 / hidden `adb-shim` dispatched before clap. `build.rs`: `WORKSTATION_CONNECT_COMMIT`, version `v<n>` = first-parent commits touching `laptop/` since `VERSION_BASE`.
- `daemon.rs`: `Ctx` (watch channels `status`/`paused`/`hold`/`resumes`, `epoch`, uploader, pokes), `Status`/`Mode`, main loop `idle` → `activate` → `on_phone` → cooldown; watcher tasks spawned in `run`; ctl socket `serve_socket`/`client` (text `status|watch|check|pause|resume|toggle`, JSON `CtlReq`), selftest steps run here.
- `logic.rs`: pure decisions (`OfflineTimer`, `HotspotGate`, `InternetCheck`, `KdeWatchdog`, `BtAdapterWatch`, timing consts), unit-tested.
- `phone.rs` `Phone`: RFCOMM link actor (`Link`, `LinkEvent`, `send`, `ping`, `screen_session`, `bluetooth_release`; typed replies via `Pending` slots); `sdp.rs` own SDP lookup; `btsock.rs` `settled`.
- `proto.rs`: `Cmd`, `Decoder`, `Frame`, `PhoneState`, `ScreenReply`, `BtReleaseReply`, `*_VERSION` gates. Twin: app `workstation-connect/java/com/rutger/workstationconnect/Proto.kt`.
- `net.rs` `Net`: iwd over zbus: `wifi` (`Wifi`/`Station`), `known_wifi`, `is_known`, `join`, `scan`; `internet`/`online` (`default_routes` + `probe`, timing in `logic::InternetCheck`); `is_laptop`. `test/iwd-rig`: real iwd + two hwsim access points for `real_iwd` or any command.
- `kde.rs` `Kde`: kdeconnectd D-Bus calls, `Watched` (connection + change signals; `kde_watch`, waybar), `UNIT`, `pause_sync` + `PROVIDER_LOCK`, `systemctl`. `kdebuild.rs`: our kdeconnect build, recipe `laptop/kdeconnect/*` embedded via `FILES`, auto-rebuild unit `BUILD_UNIT`.
- `notif_trace.rs` `run`: follows each phone notification (kdeconnectd signal → `Notify` call seen by a D-Bus monitor → server's answer), logs it under `trace_id`; twin app `NotificationTrace.kt`. Real bus test: `cargo test notif_trace::tests::bus -- --ignored` (no notification server running; also under `dbus-run-session`).
- `tailscale.rs`: Tailscale IP checks, managed custom-device entry (`merge`, `without`, `load_managed`/`save_managed`/`forget_managed`; daemon manages it only while KDE Connect has a paired phone).
- `ctl.rs`: socket client `request`, `waybar` (re-reads KDE Connect on its signals via `kde::Watched`, 120 s fallback; polling every 5 s cost battery) + pure `format_waybar` (shared by waybar and workstation's quickshell bar via its `workstation-connect-status`). `actions.rs`: `Action`, `menu`, `run` (clip/send/browse/screen), `setup`, `report` (failure → notification + upload). `clip.rs`: clipboard type → `Kind` (what the phone can receive).
- `faults.rs`: the one list of faults: `faults` (`Status` → what's wrong, pure; per fault bar class, `settle` for the bar, `notify` grace), `watch` (daemon task → status `faults`), `remind` (daemon task, `Reminder` → `actions::notify`), `of` (list from a status line, for `format_waybar` and the menu).
- Screen: `screen.rs` `run` (adb candidates: device → mDNS → remembered → Tailscale, else Shizuku route), `screen_session.rs` (`request` via daemon, `Relay`, fake-phone e2e tests), `screenwire.rs` (wire crypto; twin app `scrcpy/ScreenWire.kt`), `adb_shim.rs` (fake adb, pure `answer`).
- `bt_release.rs` `run`: `bluetooth-release` subcommand (ctl `bluetooth_release` → `Cmd::BluetoothRelease`), `parse_mac`; `for_phone`: the phone's `BtReleaseRequest` → BlueZ disconnect → `Cmd::BluetoothReleaseReply`.
- `unpair.rs` `run`: `unpair` subcommand, best-effort steps (KDE Connect, Tailscale custom device, `screen.json`, Bluetooth bond) + summary.
- `update.rs`: shared types (`Update`, `Check`, `Failed`), `run` (`update` CLI); `update/listen.rs` `update-listen` = own user unit (checks, schedule, transient `RUN_UNIT`, re-exec; reports to the daemon via ctl `update_report`, `poke` = SIGUSR1); `update/release.rs` manifest `Release` + download/verify/replace; `update/push.rs` ntfy stream. Same setup as fastui's `src/update/`: keep them alike. `.github/workflows/release.yml` + `.github/publish`: push touching `laptop/` → test, build, GitHub release.
- `logs.rs` `Uploader`/`Reason`/`upload` (journal → S3 bucket), `WarnTrigger` (tracing layer, daemon only), `upload_delay` (limits) + `sigv4.rs`; `selftest.rs` `run`/`Step`/`render`; `logging.rs` `init`/`Kind`; `config.rs` `Config` (`config.toml`, `deny_unknown_fields`).
- `unit.rs` `sync`/`sync_listener`: installs/updates the shipped systemd user units at daemon start.
- TRANSITIONAL: `logs::migrate_key_names` (+ `OLD_*_VAR`), `update::called_by_updater`, `update::remove_build_leftovers`, `unit::wait_for_old_updater`.
- `laptop/dist/`: unit + example config; `laptop/kdeconnect/`: pin, deps, patches, `build`, `kdeconnectd.service`.

## Data flow

- Offline: `Net::wifi` + `Net::online` → `idle` (`OfflineTimer`, `hotspot_block`) → `activate` (`Cmd::On`, `Net::join` hotspot) → `on_phone` (watch link, try known Wi-Fi) → error: `Cmd::Off` + 60 s cooldown.
- Pause/sleep/selftest bump `epoch`; flows call `check(ctx, epoch)` between steps → `Aborted` (logged, not a failure).
- Phone frames: `Phone` actor → `watch<Link>` → `ctx.set(status)`; every state lands in the one `Status` → socket → `waybar`/`menu`/`status`/selftest.
- KDE Connect: `kde_watch`/`kde_watchdog`/`bt_adapter_watch` probe and restart kdeconnectd; `tailscale_watch` exchanges IPs (`Cmd::TailscaleAddr` ↔ `PhoneState.tailscale`) into `customDevices`; `wifi_guard` → `Cmd::NetChanged`.
- Screen (Shizuku): CLI → ctl `screen_session` → `Cmd::ScreenSession` → `ScreenReply` (key) → `Relay` ↔ phone helper; scrcpy talks to `adb_shim` over `$WSC_SCREEN_SOCK`.
- Bluetooth release: CLI → ctl `bluetooth_release` → `Cmd::BluetoothRelease` → `BtReleaseReply` (phone's Shizuku helper disconnects the device); caller connects it afterwards. Other way: `BtReleaseRequest` frame → `LinkEvent::ReleaseRequested` → `link_events` → `bt_release::for_phone`; the phone connects it afterwards.
- Update: release published (ntfy) / daemon poke (start, reconnect, menu) / poll → `update-listen` → `systemd-run` `workstation-connect update` → daemon restart, listener re-exec.

## Recipes

- **Protocol change**: README section + `proto.rs` + app `Proto.kt` together; new `*_VERSION` const, send only to phones reporting it (old apps keep working); typed frames = first byte bit 128. Parse first (+ `proto.rs` tests), then surface it (status/waybar/menu/selftest) in a separate commit.
- **New status field shown to Rutger**: `Status` + `Status::new` (+ `TailscaleStatus` etc.) in daemon.rs → set via `ctx.set` → a fault he can act on: only `faults` in faults.rs (+ test) and the README Faults table, bar + menu + notification follow → anything else shown: `format_waybar` / `info_line` → selftest step → README status.
- **kdeconnectd behaviour (patch)**: `laptop/kdeconnect/<name>.patch` → `patches=(…)` in `kdeconnect/build` + `FILES` in kdebuild.rs (array length) → README + Pitfall here. `embeds_whole_recipe` test checks both lists. Pin bump: `KDECONNECT_VERSION` + `KDECONNECT_SHA256` in `pin`. Ships with auto-update, daemon rebuilds.
- **kdeconnectd unit change**: `laptop/kdeconnect/kdeconnectd.service` only (not in the recipe hash: the daemon's `--check` sees it outdated and rewrites it, no recompile; touching `build` does recompile).
- **New D-Bus call to kdeconnectd**: method on `Kde` (has `CALL` timeout), proxy via `proxy`/`daemon_uncached` (`ensure_startable`: `NoSession` instead of activating it without a graphical session); on timeout `kde_poke` so the watchdog probes early. API from kdeconnect-kde `core/*.h`, `plugins/*plugin.h` (Q_SCRIPTABLE/Q_PROPERTY).
- **Daemon decision/timing**: logic in `logic.rs` (pure, unit test) → wiring in a daemon.rs watcher/flow → `ctx.set` for anything visible. New flow with side effects: `check(ctx, epoch)` between steps.
- **Menu action / CLI subcommand**: `Command` variant + `name()` + `run` arm in main.rs (actions also in the `action` logging match) → `Action` (+ `label`, `failed`, `MENU`) + `actions::run` arm → README CLI.
- **Config key**: field + doc comment in `Config` with serde default (`deny_unknown_fields`: removed keys stay as obsolete `IgnoredAny` + `obsolete_keys`) → `dist/config.example.toml` → README.
- **Log upload trigger**: a failure worth logs is a `warn!`/`error!`: `logs::WarnTrigger` uploads it (debounce/limits in `logs::upload_delay`). Other event: `Reason` variant + `ALL` (length) + `as_str` → `uploader.trigger(..)`.
- **Update path** (`update.rs`, `update/`, `build.rs`): keep old installs able to update to the new one; `update.json` keys and the asset name stay; tests in `update/release.rs`.

## Rules

- **Git**: no PRs, never commit on `main` itself: branch in a worktree `../workstation-connect-<name>`, commit there, then in the main checkout `git pull --ff-only && git merge --no-ff <branch> && git push` (PR only for big renames). Public repo, MIT.
- Every merge touching `laptop/` is a release: CI builds and publishes it, laptops auto-update once it is up (webhook → ntfy, `update/push.rs`; 30 min poll = fallback only). Merge only checked builds, then check that the release run is green; a broken daemon start or `update` breaks the update path.
- **Check**: clippy `--all-targets` clean + `cargo test` (Commands).
- **Logging**: every change ships with `tracing` lines (setup `logging.rs`, config `log_level`/RUST_LOG): state changes `info`, decisions/skips/timings `debug`, failures `warn`/`error` with context (`{e:#}`), no silently swallowed errors, changes not repeats in loops. Never secrets or content (clipboard, notifications, keys, screen session key).
- **Protocol**: README + `proto.rs` + `Proto.kt` together, `screenwire.rs` ↔ `ScreenWire.kt` likewise (README test vector asserted on both sides); bump `VERSION` in `Proto.kt` (phone reports it). Cmds 2/4 and flag 2 retired: never reuse.
- Name: always `workstation-connect`, never `wsconnect` (code, env vars, files, bucket). Left on purpose: `spike/` (history), the old key names in `logs.rs` (TRANSITIONAL).
- Laptop install for real: Rutger505/workstation optional group `workstation-connect` (`install/optional/workstation-connect{,.arch,.fedora}.sh`: release binary, unit, config, portal, Tailscale + ufw). Pairing, joining the hotspot once, `workstation-connect setup` stay manual.
- **Docs**: behaviour change → README. Moving/renaming a module, file or key type → update the Map/Recipes here in the same change.
- Text (UI, docs, commits) English.

## Design decisions (Rutger)

- Own UI on everything; KDE Connect (headless kdeconnectd / the fork) only as engine. Reused as is: scrcpy (phone screen), Firefox Sync (tabs).
- Network = iwd + systemd-networkd only (2026-12-25), his setup: no NetworkManager, no backend abstraction or fallback.
- Trigger: no known Wi-Fi in range OR Wi-Fi without internet (captive portal). Off on known Wi-Fi with internet, suspend, pause. Never asks for the hotspot on a desktop (no system battery, like workstation's `workstation-machine`).
- Must work without a shared LAN (eduroam client isolation, train without Wi-Fi). Bluetooth = control channel only, never data.
- **Hotspot only** (2026-11-23): BT PAN on the laptop's MT7921 unusable (phone-gateway RTT 2-60 s, Wi-Fi off 2-6 s, NETDEV WATCHDOG tx timeouts). Want BT tethering back: git history (c150355 era) + newer kernel/firmware or a USB BT dongle.
- Switch networks exactly once, never flap: each saved Wi-Fi one try per session, `ignore_ssids` for train Wi-Fi. Open connections drop + reconnect: accepted.
- Typing via phone: trackpad keyboard button (phone IME → kdeconnectd mousepad, injected via luminous like the pointer).
- Bar: no signal icon; colours only in workstation's quickshell bar (`Bar.qml`, by class): grey = no phone, red = class `warning`, set exactly when the text has `󰀦` = any fault in the list (2026-12-26: bar, menu and notifications never disagree). Out of scope: answering calls, ring phone/laptop, notification popups for the phone's own notifications. In scope (2026-12-25): every fault as a desktop notification, repeated while it lasts, a bar icon alone goes unnoticed.

## Testing

- Unit tests per module; pure logic in `logic.rs`, `format_waybar`, `adb_shim::answer`, parsers. Screen route e2e: `screen_session.rs` tests against `fake_phone` (TCP); `real_scrcpy` (ignored) with installed scrcpy: bump its fake adb command list on every scrcpy upgrade.
- Hardware (laptop BT, hotspot flow, trackpad, typing): Rutger. Logs land in the bucket (`logs.rs`); `workstation-connect selftest` = his report.
- Status: protocol v6/v7/v8 (+ Shizuku `screen` route) and v10 (phone takes a Bluetooth device) untested on hardware; v9 Bluetooth release works (2026-12-22). Phone typing works (2026-12-07). v5 RFCOMM link untested since `btsock::settled` (e166f98). Auto hotspot flow on iwd (2026-12-25) untested on hardware, `net.rs` and the way back to known Wi-Fi tested with `test/iwd-rig`. Laptop: Acer A715-42G, MT7921; also Rutger's desktop (workstation, Realtek USB BT).

## Pitfalls

- **Classic BT RFCOMM**, not BLE (v4 and older were BLE GATT; phone LOW_POWER adverts missed by MT7921 after resume). Laptop pages the bonded phone; phone only listens.
- Own SDP over L2CAP PSM 1 (`sdp.rs`) + direct RFCOMM connect, security Medium. Never BlueZ ConnectProfile: browses once per bluetoothd run, then `NotAvailable` forever.
- bluer 0.17 `connect` resolves while still paging (first send `ENOTCONN` <1 ms): keep `btsock::settled` after every bluer connect.
- Every bluetoothd D-Bus call needs a timeout (`phone.rs` `CALL`): after S4 resume bluetoothd can stop answering; bluer then waits 120 s, zbus forever.
- bluetoothd 5.87 segfaulted (SEGV_ACCERR) repeatedly while the daemon ran (2026-11-15); trigger unknown, not reported upstream.
- Never hold a tokio `watch` `borrow()` guard across `send`/`send_replace` on the same channel or an await: deadlock (00509d3). Copy the value first.
- kdeconnectd can hang for days with its name on the bus (every call times out, pairing silently fails): every call needs a timeout (`kde.rs` `CALL`); `kde_watchdog` restarts its unit. It never re-finds a Bluetooth adapter that was gone (suspend unloads btusb): `bt_adapter_watch` restarts it. Its logs: QT_LOGGING_RULES drop-in from `setup`, never `kdeconnect.plugin.*` (content).
- No shared LAN (eduroam): KDE Connect only finds the phone via custom devices = Tailscale IPs (v6, `tailscale.rs`); non-tailnet phone addresses are ignored. `customDevices` is a real D-Bus property but Qt never emits PropertiesChanged: read it uncached.
- `NetChanged` (cmd 3) exists because a dead TCP KDE Connect link stays "connected" ~15 min after the laptop leaves a Wi-Fi.
- kdeconnectd aborts (core dump) without a display, and any D-Bus call activates it: unit has `Requisite=graphical-session.target`, `kde.rs` returns `NoSession` first (normal state: `info`/`debug`, never warn). The daemon runs before/without the session.
- udev renames `bnep0` (e.g. `enp5s0f3u4`): never match a PAN iface by name.
- iwd `Station.Disconnect` turns its autoconnect off until the next successful connect: never call it, `Network.Connect` leaves the current network itself (also a captive portal).
- iwd's station path and interface name change over a resume (`wlan4`): `Net::station` looks them up again, never keep them elsewhere.
- iwd's `ConnectHiddenNetwork` refuses saved networks (`AlreadyProvisioned`) and `Connect` needs the network in the scan results: `Net::join` scans until it's listed (per band, so before the scan ends). Networks that are gone stay listed ~30 s.
- iwd joins the hotspot by itself too when it's on: `idle` takes over then. networkd's `OnlineState` says nothing about internet.
- Trackpad on Hyprland: xdph has no RemoteDesktop portal → luminous for RemoteDesktop only, whitelist only `org.kde.kdeconnect.daemon` (never `remote_permission_check = false`); kdeconnectd must run in `app-org.kde.kdeconnect.daemon@workstationconnect.service` (`kde::UNIT`; instance alnum only: xdg-desktop-portal regex `@[[:alnum:]]*`, a `-` folds into the id → empty id; own build's unit + D-Bus activation, `laptop/kdeconnect/build`; `PartOf=workstation-connect.service`), never bare/exec-once, else empty app ID and a hanging session. The portal also drops that id unless `org.kde.kdeconnect.daemon.desktop` is in its XDG_DATA_DIRS: build links it into ~/.local/share/applications (empty id = luminous asks every session, AlwaysAllow greyed out).
- Phone typing: kdeconnectd sends text as keysyms; over EIS (luminous ≥0.1.15) upstream drops the modifier (`@` typed `2`): `mousepad-eis-modifiers.patch` holds Shift/AltGr. Chars not on the active layout (é on plain `us`, emoji) are dropped; no fix laptop-side.
- Bluetooth `DeviceLink`s live on the BT provider's worker thread, `Device` on main: upstream removes a link via queued `destroyed` → sends in between hit freed memory (suspend segfault, #9). `device-link-teardown.patch`: link emits `aboutToBeDestroyed` (direct) from its destructor, `Device` drops it under `m_linksLock`. New link types on other threads must emit it too.
- Phone clipboard images: upstream sets only a file:// URL (cliphist skips it): `clipboard-image-data.patch` sets image/png data; echo guard = `m_currentContent` holds the image decoded from the offered PNG (QImage compare also checks format). The PNG encode runs on the main thread: keep quality 80, Qt's default takes 14-28 s on a 24-45 MP photo. Laptop → phone: kdeconnectd's `sendClipboard` silently drops types the phone doesn't take: `clip.rs` decides.
- A phone notification is missing: compare the phone's `notif: sent: id=…` with `phone notification: …` here (same id): not here = lost on the way, `no popup` = kdeconnectd or the notification server. An icon download that never ends gives no line here either.
- Missing phone notification popups: kdeconnectd shows a popup only once its icon download (`FileTransferJob`) ends; upstream ≤26.12.0 never ends it when the connection fails before the first byte, later notifications with that icon hang on the same job until a restart. `payload-connection-failed.patch` = backport of upstream 78fd50bd, drop it at the first pin that has it. App log "The other end didn't fetch the payload" alone is no proof: icons already in /tmp/kdeconnect_$USER aren't fetched either.
- Shizuku `screen` route: scrcpy opens its tunnel sockets while `adb shell` (START) is still starting: stream connections can reach the phone before START (its ≤10 s socket retry covers it). The session key never leaves the `screen` process (not logged, not to the shim).
- Auto-update (own unit) and kdeconnect rebuild (transient `systemd-run --user` unit) run outside the daemon: a daemon restart kills its children.
