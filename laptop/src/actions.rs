//! One-shot actions on the phone (menu, Hyprland binds) via kdeconnectd, plus scrcpy (`screen.rs`).
//! Failures: error in the journal, desktop notification, log upload (daemon, reason `action-fail`).

use crate::config::Config;
use crate::kde::{Kde, file_url};
use anyhow::{Context, Result, bail};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, error, info, warn};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Clipboard,
    SendFiles,
    Browse,
    Screen,
    /// Pause/Resume: menu shows the one matching the daemon's state; Toggle when it's unknown.
    Pause,
    Resume,
    Toggle,
    /// Only in the menu while the daemon reports an update.
    Update,
}

impl Action {
    /// Fixed menu entries; the pause entry ([`pause_action`]) and Update follow.
    pub const MENU: [Action; 4] = [
        Action::SendFiles,
        Action::Clipboard,
        Action::Browse,
        Action::Screen,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Action::SendFiles => "󰁜  Send files to phone",
            Action::Clipboard => "󰅌  Send clipboard to phone",
            Action::Browse => "󰉋  Browse phone files",
            Action::Screen => "󰍹  Phone screen (scrcpy)",
            Action::Pause => "󰏤  Pause everything (hotspot + KDE Connect)",
            Action::Resume => "󰐊  Resume everything (hotspot + KDE Connect)",
            Action::Toggle => "󰏤  Pause / resume everything (hotspot + KDE Connect)",
            Action::Update => "󰚰  Update workstation-connect",
        }
    }

    /// Notification title on failure.
    pub fn failed(self) -> &'static str {
        match self {
            Action::SendFiles => "Sending files to the phone failed",
            Action::Clipboard => "Sending the clipboard to the phone failed",
            Action::Browse => "Browsing phone files failed",
            Action::Screen => "Phone screen failed",
            Action::Pause => "Pausing failed",
            Action::Resume => "Resuming failed",
            Action::Toggle => "Pause / resume failed",
            Action::Update => "Starting the update failed",
        }
    }
}

const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// The failure upload waits at most this long (the daemon keeps going after).
const UPLOAD_WAIT: Duration = Duration::from_secs(15);
/// Notification body cap (notification daemons cut long bodies anyway).
const NOTIFY_MAX: usize = 600;

/// Failed action: error to the journal, desktop notification, log upload. Returns the error.
pub async fn report(title: &str, e: anyhow::Error) -> anyhow::Error {
    let msg = format!("{e:#}");
    error!(title, "action failed: {msg}");
    notify(title, &msg, None).await;
    upload_failure().await;
    e
}

/// Cuts `s` to at most `max` bytes at a char boundary, with "…".
fn shorten(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Notification bodies are markup.
fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// notify-send; missing or failing: logged, the reason is in the journal and on stderr anyway.
/// `show_for`: None = the notification server's default.
pub async fn notify(title: &str, body: &str, show_for: Option<Duration>) {
    if !which("notify-send") {
        warn!("notify-send not installed (libnotify): no desktop notification");
        return;
    }
    let expire = show_for.map_or(-1, |d| d.as_millis() as i64);
    let res = tokio::time::timeout(
        NOTIFY_TIMEOUT,
        Command::new("notify-send")
            .args([
                "--app-name=workstation-connect",
                "--urgency=normal",
                "--icon=phone",
                &format!("--expire-time={expire}"),
                "--",
                title,
                &escape_markup(&shorten(body, NOTIFY_MAX)),
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match res {
        Ok(Ok(o)) if o.status.success() => debug!(title, "notification shown"),
        Ok(Ok(o)) => warn!(
            status = %o.status,
            "notify-send: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Ok(Err(e)) => warn!("notify-send: {e}"),
        Err(_) => warn!("notify-send: no exit in {} s", NOTIFY_TIMEOUT.as_secs()),
    }
}

/// Has the daemon upload the logs now (includes this action's journal lines).
async fn upload_failure() {
    let req = serde_json::json!({"cmd": "upload", "reason": "action-fail"}).to_string();
    match tokio::time::timeout(UPLOAD_WAIT, crate::ctl::request(&req)).await {
        Ok(Ok(answer)) => debug!("failure log upload: {answer}"),
        Ok(Err(e)) => debug!("failure log upload: {e:#}"),
        Err(_) => debug!(
            "failure log upload: no answer in {} s, the daemon continues",
            UPLOAD_WAIT.as_secs()
        ),
    }
}

async fn phone(kde: &Kde) -> Result<String> {
    let want = match Config::load() {
        Ok(c) => c.kdeconnect_device,
        Err(e) => {
            debug!("{e:#}: first paired phone");
            None
        }
    };
    kde.find_phone(want.as_deref()).await
}

/// Runs an action; failures are reported (journal, notification, log upload).
pub async fn run(action: Action, files: Vec<std::path::PathBuf>) -> Result<()> {
    info!(?action, files = files.len(), "action");
    let t = std::time::Instant::now();
    match run_inner(action, files).await {
        Ok(()) => {
            info!(
                ?action,
                elapsed_ms = t.elapsed().as_millis() as u64,
                "action done"
            );
            Ok(())
        }
        Err(e) => Err(report(action.failed(), e).await),
    }
}

async fn run_inner(action: Action, files: Vec<std::path::PathBuf>) -> Result<()> {
    let ctl = match action {
        Action::Pause => Some("pause"),
        Action::Resume => Some("resume"),
        Action::Toggle => Some("toggle"),
        _ => None,
    };
    if let Some(cmd) = ctl {
        println!("{}", crate::ctl::request(cmd).await?);
        return Ok(());
    }
    if action == Action::Screen {
        return crate::screen::run().await;
    }
    if action == Action::Update {
        return update_in_terminal();
    }
    let kde = Kde::connect().await?;
    let id = phone(&kde).await?;
    match action {
        Action::Clipboard => send_clipboard(&kde, &id).await,
        Action::SendFiles => {
            let files = if files.is_empty() {
                pick_files().await?
            } else {
                files
            };
            if files.is_empty() {
                debug!("send files: nothing picked");
                return Ok(()); // picker cancelled
            }
            let urls = files
                .iter()
                .map(|f| file_url(f))
                .collect::<Result<Vec<_>>>()?;
            kde.share(&id, urls).await
        }
        Action::Browse => {
            let dir = kde.mount(&id).await?;
            debug!("xdg-open {dir}");
            Command::new("xdg-open")
                .arg(&dir)
                .spawn()
                .context("xdg-open")?;
            Ok(())
        }
        Action::Screen | Action::Pause | Action::Resume | Action::Toggle | Action::Update => {
            unreachable!()
        }
    }
}

/// Sends the clipboard only if the phone can receive its type; else warn + notification, no
/// failure upload (known limitation, not a bug). Type unreadable: send anyway (old behaviour).
async fn send_clipboard(kde: &Kde, id: &str) -> Result<()> {
    let kind = match crate::clip::current().await {
        Ok(k) => k,
        Err(e) => {
            warn!("clipboard type unknown, sending anyway: {e:#}");
            return kde.send_clipboard(id, "unknown").await;
        }
    };
    if kind.sendable() {
        return kde.send_clipboard(id, kind.name()).await;
    }
    let body = match &kind {
        crate::clip::Kind::Image(mime) => {
            warn!(mime, "clipboard not sent: phone can't receive images yet");
            "The phone can't receive images yet.".to_string()
        }
        crate::clip::Kind::Files => {
            warn!("clipboard not sent: phone can't receive copied files yet (use Send files)");
            "The phone can't receive copied files yet; use Send files.".to_string()
        }
        crate::clip::Kind::Empty => {
            info!("clipboard not sent: empty");
            "The clipboard is empty.".to_string()
        }
        crate::clip::Kind::Other(types) => {
            warn!(?types, "clipboard not sent: no text or image");
            "The clipboard has no text.".to_string()
        }
        crate::clip::Kind::Text => unreachable!("text is always sendable"),
    };
    notify("Clipboard not sent", &body, None).await;
    Ok(())
}

/// One-time kdeconnectd setup for the phone: laptop notifications → phone, Bluetooth link (no shared
/// network needed), incoming files/photos folder. Safe to re-run.
pub async fn setup() -> Result<()> {
    info!("setup");
    let cfg = Config::load()
        .map_err(|e| warn!("{e:#}: setting up without config (share_dir not applied)"))
        .ok();
    let kde = Kde::connect().await?;
    kde_logging(&kde).await?;
    let id = phone(&kde).await?;
    let p = kde.phone(&id).await?;
    println!("phone: {} ({id})", p.name);

    kde.set_plugin(&id, "kdeconnect_sendnotifications", true)
        .await?;
    println!("laptop notifications → phone: on");

    match kde
        .link_providers()
        .await?
        .into_iter()
        .find(|(p, _)| p == "bluetooth")
    {
        Some((_, true)) => println!("bluetooth link: on"),
        Some((_, false)) => {
            kde.set_link_provider("bluetooth", true).await?;
            println!("bluetooth link: turned on");
        }
        None => println!("bluetooth link: not built into this kdeconnect (needs qt6-connectivity)"),
    }

    if let Some(dir) = cfg.and_then(|c| c.share_dir) {
        let dir = expand_home(&dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let conf = crate::config::xdg_config()
            .join("kdeconnect")
            .join(&id)
            .join("kdeconnect_share");
        std::fs::create_dir_all(&conf)?;
        let file = conf.join("config");
        let old = std::fs::read_to_string(&file).unwrap_or_else(|e| {
            debug!("{}: {e}: starting empty", file.display());
            String::new()
        });
        std::fs::write(
            &file,
            crate::kde::set_ini(&old, "incoming_path", &dir.to_string_lossy()),
        )?;
        println!("files/photos from phone → {}", dir.display());
    } else {
        println!(
            "files/photos from phone → kdeconnect default (~/Downloads); set share_dir in config.toml to change"
        );
    }
    Ok(())
}

/// kdeconnectd lifecycle logging (systemd drop-in with QT_LOGGING_RULES). Changed + kdeconnectd
/// running in its unit: restarts it so it applies now, then waits until it answers again.
async fn kde_logging(kde: &Kde) -> Result<()> {
    let path = crate::kde::logging_dropin_path();
    if !crate::kde::ensure_logging_dropin().await? {
        println!("kdeconnectd logging: on ({})", path.display());
        return Ok(());
    }
    println!("kdeconnectd logging: drop-in written ({})", path.display());
    match crate::kde::unit_active().await {
        Ok(true) => {}
        Ok(false) => {
            println!(
                "kdeconnectd logging: applies when {} starts next",
                crate::kde::UNIT
            );
            return Ok(());
        }
        Err(e) => {
            warn!("{e:#}: not restarting kdeconnectd");
            println!("kdeconnectd logging: applies when kdeconnectd restarts next");
            return Ok(());
        }
    }
    crate::kde::restart().await?;
    let t = std::time::Instant::now();
    loop {
        match kde.health().await {
            Ok(crate::kde::Health::Ok) => break,
            r if t.elapsed() > Duration::from_secs(15) => {
                bail!("kdeconnectd not answering 15 s after its restart: {r:?}")
            }
            r => debug!("setup: waiting for kdeconnectd: {r:?}"),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!(
        "kdeconnectd logging: on, kdeconnectd restarted ({} ms)",
        t.elapsed().as_millis()
    );
    Ok(())
}

fn expand_home(p: &str) -> std::path::PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
        }
        None => p.into(),
    }
}

/// Launcher menu (workstation-menu/walker/fuzzel/wofi/rofi in dmenu mode, or config `menu`), then the picked
/// action. Failures of either are reported.
pub async fn menu() -> Result<()> {
    match pick().await {
        Ok(Some(a)) => run(a, vec![]).await,
        Ok(None) => Ok(()),
        Err(e) => Err(report("Phone menu failed", e).await),
    }
}

async fn pick() -> Result<Option<Action>> {
    let configured = match Config::load() {
        Ok(c) => c.menu,
        Err(e) => {
            debug!("{e:#}: detecting the menu program");
            None
        }
    };
    let cmd = match configured {
        Some(c) if !c.is_empty() => c,
        _ => detect_menu()?,
    };
    debug!(menu = ?cmd, "menu");
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {}", cmd[0]))?;
    let view = fresh_status().await;
    let info = info_line(crate::update::VERSION, &view);
    let mut actions = Action::MENU.to_vec();
    actions.push(pause_action(&view));
    if offer_update(&view) {
        actions.push(Action::Update);
    }
    let input = std::iter::once(info.as_str())
        .chain(actions.iter().map(|a| a.label()))
        .collect::<Vec<_>>()
        .join("\n");
    let mut stdin = child.stdin.take().expect("piped");
    stdin.write_all(input.as_bytes()).await?;
    drop(stdin);
    let out = child.wait_with_output().await?;
    let picked = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if picked == info.trim() {
        debug!("menu: info line picked, nothing to do");
        return Ok(None);
    }
    let action = actions.into_iter().find(|a| a.label() == picked);
    if action.is_none() {
        debug!(status = %out.status, "menu: nothing picked"); // cancelled
    }
    Ok(action)
}

/// The menu waits this long for the daemon's update check, then opens without its result.
const CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

const INFO_ICON: &str = "󰋼";

/// Daemon status as the menu sees it when opening.
#[derive(Debug)]
enum MenuStatus {
    NoDaemon,
    /// The update check took longer than CHECK_TIMEOUT; last known status if the daemon gave one.
    CheckTimedOut(Option<serde_json::Value>),
    /// Status right after a fresh update check (or the current one when the daemon couldn't check).
    Checked(serde_json::Value),
}

impl MenuStatus {
    fn status(&self) -> Option<&serde_json::Value> {
        match self {
            MenuStatus::NoDaemon | MenuStatus::CheckTimedOut(None) => None,
            MenuStatus::CheckTimedOut(Some(v)) | MenuStatus::Checked(v) => Some(v),
        }
    }
}

async fn status_request(cmd: &str) -> Result<serde_json::Value> {
    let answer = crate::ctl::request(cmd).await?;
    serde_json::from_str(&answer).with_context(|| format!("daemon answer to {cmd}"))
}

/// Has the daemon check GitHub now (ctl `check`), at most CHECK_TIMEOUT.
async fn fresh_status() -> MenuStatus {
    let t = std::time::Instant::now();
    let view = match tokio::time::timeout(CHECK_TIMEOUT, status_request("check")).await {
        Ok(Ok(v)) => MenuStatus::Checked(v),
        Ok(Err(e)) => {
            // Daemons before `check` close the connection without an answer: plain status.
            debug!("menu: update check: {e:#}; asking for the plain status");
            match status_request("status").await {
                Ok(v) => MenuStatus::Checked(v),
                Err(e) => {
                    debug!("menu: no daemon status: {e:#}");
                    MenuStatus::NoDaemon
                }
            }
        }
        Err(_) => {
            warn!(
                "menu: update check gave no result in {} s, opening with the last known status",
                CHECK_TIMEOUT.as_secs()
            );
            let last = status_request("status")
                .await
                .map_err(|e| debug!("menu: no daemon status: {e:#}"))
                .ok();
            MenuStatus::CheckTimedOut(last)
        }
    };
    debug!(
        elapsed_ms = t.elapsed().as_millis() as u64,
        view = view_name(&view),
        "menu: daemon status"
    );
    view
}

fn view_name(v: &MenuStatus) -> &'static str {
    match v {
        MenuStatus::NoDaemon => "no daemon",
        MenuStatus::CheckTimedOut(_) => "check timed out",
        MenuStatus::Checked(_) => "checked",
    }
}

/// Pause entry matching the daemon's state; Toggle when the status has no `paused`.
fn pause_action(view: &MenuStatus) -> Action {
    let a = match view.status().and_then(|v| v["paused"].as_bool()) {
        Some(true) => Action::Resume,
        Some(false) => Action::Pause,
        None => Action::Toggle,
    };
    debug!(action = ?a, "menu: pause entry");
    a
}

/// Update item in the menu: daemon reports an update, not while an auto-update runs (its lock
/// would refuse anyway).
fn offer_update(view: &MenuStatus) -> bool {
    view.status()
        .is_some_and(|v| v["update"].is_object() && v["update"]["state"] != "updating")
}

/// First menu line: installed version and update state. Picking it does nothing.
fn info_line(installed: &str, view: &MenuStatus) -> String {
    let mut line = format!("{INFO_ICON}  workstation-connect {installed}");
    let status = view.status();
    if let Some(running) = status.and_then(|v| v["version"].as_str())
        && running != installed
    {
        line.push_str(&format!(" (running daemon: {running})"));
    }
    let update = status.map(|v| &v["update"]).filter(|u| u.is_object());
    let latest = |u: &serde_json::Value| u["latest"].as_str().unwrap_or("?").to_string();
    let outcome = status.and_then(|v| v["update_check"]["outcome"].as_str());
    let state = match (view, update) {
        (MenuStatus::NoDaemon, _) => "daemon not running, update state unknown".to_string(),
        (_, Some(u)) if u["state"] == "updating" => {
            "newer version on GitHub, updating…".to_string()
        }
        (MenuStatus::CheckTimedOut(_), _) => format!(
            "update check took over {} s, result unknown",
            CHECK_TIMEOUT.as_secs()
        ),
        (_, _) if outcome == Some("failed") => "update check failed".to_string(),
        (_, Some(u)) if u["state"] == "failed" => {
            format!(
                "newer version on GitHub ({}), last update failed",
                latest(u)
            )
        }
        (_, Some(u)) => format!("newer version on GitHub ({})", latest(u)),
        (_, None) if outcome == Some("up_to_date") => "up to date".to_string(),
        (_, None) if status.is_some_and(|v| v["commit"] == "unknown") => {
            "update check off (build commit unknown)".to_string()
        }
        (_, None) => "update state unknown".to_string(),
    };
    line.push_str(" · ");
    line.push_str(&state);
    if status.is_some_and(|v| v["kde_health"]["state"] == "hung") {
        line.push_str(" · kdeconnectd hung, restarting");
    }
    if status.is_some_and(|v| v["kde_health"]["state"] == "no_providers") {
        line.push_str(" · KDE Connect link providers off, re-enabling");
    }
    if status.is_some_and(|v| v["tailscale"]["phone_paused"] == true) {
        line.push_str(" · ");
        line.push_str(crate::tailscale::PAUSED_MSG);
    }
    line
}

/// `workstation-connect update` in a terminal: xdg-terminal-exec, else $TERMINAL -e.
fn update_in_terminal() -> Result<()> {
    let args = ["workstation-connect", "update", "--pause"];
    let mut cmd = if which("xdg-terminal-exec") {
        std::process::Command::new("xdg-terminal-exec")
    } else {
        let term = std::env::var("TERMINAL")
            .ok()
            .filter(|t| !t.is_empty())
            .context("no terminal: install xdg-terminal-exec or set $TERMINAL")?;
        let mut c = std::process::Command::new(term);
        c.arg("-e");
        c
    };
    debug!(terminal = ?cmd.get_program(), "update in a terminal");
    cmd.args(args).spawn().context("start terminal")?;
    Ok(())
}

pub fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

fn detect_menu() -> Result<Vec<String>> {
    let known: [&[&str]; 5] = [
        &["workstation-menu", "--prompt", "Phone"],
        &["walker", "--dmenu"],
        &["fuzzel", "--dmenu"],
        &["wofi", "--dmenu"],
        &["rofi", "-dmenu"],
    ];
    known
        .iter()
        .find(|c| which(c[0]))
        .map(|c| c.iter().map(|s| s.to_string()).collect())
        .context(
            "no menu program (workstation-menu/walker/fuzzel/wofi/rofi); set `menu` in config.toml",
        )
}

async fn pick_files() -> Result<Vec<std::path::PathBuf>> {
    if !which("zenity") {
        bail!("no file picker: install zenity, or run `workstation-connect send <files>`");
    }
    let out = Command::new("zenity")
        .args([
            "--file-selection",
            "--multiple",
            "--separator=\n",
            "--title=Send to phone",
        ])
        .output()
        .await?;
    // Exit code 1 = cancelled; only the count is logged (file names are private).
    let files: Vec<std::path::PathBuf> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(Into::into)
        .collect();
    debug!(status = %out.status, files = files.len(), "zenity file picker");
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn pause_entry_follows_state() {
        let st = |p: serde_json::Value| MenuStatus::Checked(serde_json::json!({ "paused": p }));
        assert_eq!(pause_action(&st(true.into())), Action::Resume);
        assert_eq!(pause_action(&st(false.into())), Action::Pause);
        assert_eq!(pause_action(&MenuStatus::NoDaemon), Action::Toggle);
        assert_eq!(
            pause_action(&MenuStatus::CheckTimedOut(None)),
            Action::Toggle
        );
    }

    #[test]
    fn menu_labels_unique() {
        let extra = [
            Action::Pause,
            Action::Resume,
            Action::Toggle,
            Action::Update,
        ];
        let mut l: Vec<_> = Action::MENU
            .iter()
            .chain(&extra)
            .map(|a| a.label())
            .collect();
        l.sort();
        l.dedup();
        assert_eq!(l.len(), Action::MENU.len() + extra.len());
        assert!(
            l.iter().all(|a| !a.starts_with(INFO_ICON)),
            "info line looks like an action"
        );
    }

    fn checked(update: Value, check: Value) -> MenuStatus {
        MenuStatus::Checked(
            json!({"version": "v12", "commit": "0123456789012345678901234567890123456789",
            "update": update, "update_check": check}),
        )
    }

    #[test]
    fn info_line_states() {
        let info = |v: &MenuStatus| info_line("v12", v);
        let ok = json!({"at": 1, "outcome": "up_to_date", "latest": "v12", "error": null});
        let out = json!({"at": 1, "outcome": "outdated", "latest": "v13", "error": null});
        let bad = json!({"at": 1, "outcome": "failed", "latest": null, "error": "no network"});
        let upd = |state: &str| json!({"installed": "v12", "latest": "v13", "state": state});

        assert_eq!(
            info(&checked(Value::Null, ok.clone())),
            "󰋼  workstation-connect v12 · up to date"
        );
        assert_eq!(
            info(&checked(upd("available"), out.clone())),
            "󰋼  workstation-connect v12 · newer version on GitHub (v13)"
        );
        assert!(
            info(&checked(upd("updating"), out.clone()))
                .ends_with("· newer version on GitHub, updating…")
        );
        assert!(info(&checked(upd("failed"), out)).ends_with("(v13), last update failed"));
        assert!(info(&checked(Value::Null, bad.clone())).ends_with("· update check failed"));
        // Failed check with an older outdated result: the failure wins, update item stays.
        assert!(info(&checked(upd("available"), bad.clone())).ends_with("· update check failed"));
        assert!(offer_update(&checked(upd("available"), bad)));
        // Daemon before update_check, or no check yet.
        assert!(info(&checked(Value::Null, Value::Null)).ends_with("· update state unknown"));
        assert!(
            info(&MenuStatus::NoDaemon).ends_with("· daemon not running, update state unknown")
        );
        assert!(info(&MenuStatus::CheckTimedOut(None)).ends_with("took over 3 s, result unknown"));
        let unknown =
            MenuStatus::Checked(json!({"version": "unknown", "commit": "unknown", "update": null}));
        assert_eq!(
            info_line("unknown", &unknown),
            "󰋼  workstation-connect unknown · update check off (build commit unknown)"
        );
        let hung = MenuStatus::Checked(json!({"version": "v12", "update": null,
            "update_check": ok, "kde_health": {"state": "hung"}}));
        assert!(info(&hung).ends_with("· up to date · kdeconnectd hung, restarting"));
        let no_providers = MenuStatus::Checked(json!({"version": "v12", "update": null,
            "update_check": ok, "kde_health": {"state": "no_providers"}}));
        assert!(
            info(&no_providers)
                .ends_with("· up to date · KDE Connect link providers off, re-enabling")
        );
        let old_daemon =
            MenuStatus::Checked(json!({"version": "v11", "update": null, "update_check": ok}));
        assert!(info(&old_daemon).contains("v12 (running daemon: v11) · up to date"));
        let ts_paused = MenuStatus::Checked(json!({"version": "v12", "update": null,
            "update_check": ok, "tailscale": {"phone_paused": true}}));
        assert!(
            info(&ts_paused).ends_with(&format!("· up to date · {}", crate::tailscale::PAUSED_MSG))
        );
    }

    #[test]
    fn update_item_only_when_installable() {
        let upd = |state: &str| json!({"installed": "v12", "latest": "v13", "state": state});
        assert!(offer_update(&checked(upd("available"), Value::Null)));
        assert!(offer_update(&checked(upd("failed"), Value::Null)));
        assert!(!offer_update(&checked(upd("updating"), Value::Null)));
        assert!(!offer_update(&checked(Value::Null, Value::Null)));
        assert!(!offer_update(&MenuStatus::NoDaemon));
        let last = json!({"update": upd("available")});
        assert!(offer_update(&MenuStatus::CheckTimedOut(Some(last))));
    }
}
