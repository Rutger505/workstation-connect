//! `workstation-connect selftest`: step-by-step check of daemon, phone link, hotspot and KDE Connect with
//! timings. Phone link + hotspot run inside the daemon (ctl socket) so they don't fight its state
//! machine. Afterwards: report + logs to the bucket, report handed to Rocky as a new T3 Code thread (workstation's
//! `t3-thread`).

use crate::config::Config;
use crate::kde::{KEY_PLUGINS, Kde};
use crate::logs::{self, Reason};
use crate::update::{COMMIT, VERSION, VERSION_LONG};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Res {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub name: String,
    pub res: Res,
    pub ms: Option<u64>,
    pub detail: String,
}

fn ms(since: Instant) -> Option<u64> {
    Some(since.elapsed().as_millis() as u64)
}

impl Step {
    pub fn new(name: &str, res: Res, ms: Option<u64>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            res,
            ms,
            detail: detail.into(),
        }
    }

    pub fn pass(name: &str, since: Option<Instant>, detail: impl Into<String>) -> Self {
        Self::new(name, Res::Pass, since.and_then(ms), detail)
    }

    pub fn fail(name: &str, since: Option<Instant>, detail: impl Into<String>) -> Self {
        Self::new(name, Res::Fail, since.and_then(ms), detail)
    }

    pub fn skip(name: &str, detail: impl Into<String>) -> Self {
        Self::new(name, Res::Skip, None, detail)
    }

    /// Pass with the Ok text, or fail with the full error chain, timed from `since`.
    pub fn timed(name: &str, since: Instant, r: Result<String>) -> Self {
        match r {
            Ok(d) => Self::pass(name, Some(since), d),
            Err(e) => Self::fail(name, Some(since), format!("{e:#}")),
        }
    }
}

pub fn render(title: &str, sections: &[(String, Vec<Step>)]) -> String {
    let mut out = format!("{title}\n");
    let (mut pass, mut fail, mut skip) = (0, 0, 0);
    for (name, steps) in sections {
        out.push_str(&format!("\n== {name} ==\n"));
        for s in steps {
            match s.res {
                Res::Pass => pass += 1,
                Res::Fail => fail += 1,
                Res::Skip => skip += 1,
            }
            let res = serde_json::to_string(&s.res).unwrap_or_default();
            let t = s.ms.map_or("-".to_string(), |m| format!("{m} ms"));
            out.push_str(&format!(
                "{:<4} {:>9}  {}: {}\n",
                res.trim_matches('"'),
                t,
                s.name,
                s.detail
            ));
        }
    }
    out.push_str(&format!(
        "\nsummary: {pass} pass, {fail} fail, {skip} skip\n"
    ));
    out
}

pub fn failures(sections: &[(String, Vec<Step>)]) -> usize {
    sections
        .iter()
        .flat_map(|(_, s)| s)
        .filter(|s| s.res == Res::Fail)
        .count()
}

/// Daemon op over the ctl socket (JSON request); `{"error": …}` becomes Err.
async fn daemon(req: Value) -> Result<Value> {
    let v: Value = serde_json::from_str(&crate::ctl::request(&req.to_string()).await?)?;
    if let Some(e) = v["error"].as_str() {
        bail!("{e}");
    }
    Ok(v)
}

async fn daemon_steps(req: Value) -> Vec<Step> {
    let t = Instant::now();
    match daemon(req).await {
        Ok(v) => serde_json::from_value(v["steps"].clone()).unwrap_or_else(|e| {
            debug!("selftest: unexpected daemon answer: {e}");
            vec![Step::fail("daemon answer", Some(t), e.to_string())]
        }),
        Err(e) => vec![Step::fail("daemon request", Some(t), format!("{e:#}"))],
    }
}

async fn nm_has_connection(name: &str) -> Result<bool> {
    let out = Command::new("nmcli")
        .args(["-t", "-f", "NAME", "connection", "show"])
        .output()
        .await?;
    if !out.status.success() {
        bail!("nmcli: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    // -t escapes ':' and '\' in names.
    let esc = name.replace('\\', "\\\\").replace(':', "\\:");
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l == esc))
}

async fn section_basics(
    cfg: &Option<Config>,
    cfg_err: &str,
    status: &mut Option<Value>,
) -> Vec<Step> {
    let mut steps = vec![Step::pass("workstation-connect", None, VERSION_LONG)];
    let t = Instant::now();
    match crate::ctl::request("status")
        .await
        .and_then(|s| Ok(serde_json::from_str::<Value>(&s)?))
    {
        Ok(v) => {
            let dv = v["version"]
                .as_str()
                .unwrap_or("unknown (older than selftest)");
            steps.push(Step::pass(
                "daemon reachable",
                Some(t),
                format!("daemon {dv}, mode {}", v["mode"].as_str().unwrap_or("?")),
            ));
            // Same v<n> can still be another build (local commits): compare commits when known.
            let stale = match v["commit"].as_str() {
                Some(dc) => dc != COMMIT,
                None => dv != VERSION,
            };
            if stale {
                steps.push(Step::fail(
                    "daemon version",
                    None,
                    format!("daemon runs {dv}, installed is {VERSION_LONG}: systemctl --user restart workstation-connect"),
                ));
            }
            match v["update"]["state"].as_str() {
                None => {}
                Some(s) => steps.push(Step::fail(
                    "up to date",
                    None,
                    format!(
                        "{} → {} ({s})",
                        v["update"]["installed"].as_str().unwrap_or("?"),
                        v["update"]["latest"].as_str().unwrap_or("?")
                    ),
                )),
            }
            *status = Some(v);
        }
        Err(e) => steps.push(Step::fail("daemon reachable", Some(t), format!("{e:#}"))),
    }
    match status
        .as_ref()
        .and_then(|v| v["phone"]["state"]["version"].as_u64())
    {
        Some(pv) => steps.push(Step::pass("phone app protocol", None, format!("v{pv}"))),
        None => steps.push(Step::skip(
            "phone app protocol",
            "phone link not connected yet: see phone state below",
        )),
    }
    match cfg {
        Some(c) => {
            steps.push(Step::pass(
                "config",
                None,
                format!(
                    "phone {}, hotspot_connection {:?}, auto_update {}",
                    c.phone, c.hotspot_connection, c.auto_update
                ),
            ));
            let t = Instant::now();
            steps.push(match nm_has_connection(&c.hotspot_connection).await {
                Ok(true) => Step::pass("hotspot connection in NM", Some(t), &c.hotspot_connection),
                Ok(false) => Step::fail(
                    "hotspot connection in NM",
                    Some(t),
                    format!(
                        "no NetworkManager connection {:?} (README: Setup)",
                        c.hotspot_connection
                    ),
                ),
                Err(e) => Step::fail("hotspot connection in NM", Some(t), format!("{e:#}")),
            });
        }
        None => steps.push(Step::fail("config", None, cfg_err)),
    }
    let env = logs::env_path();
    steps.push(match logs::load_credentials() {
        Ok(Some(_)) => Step::pass("logs.env", None, env.display().to_string()),
        Ok(None) => Step::fail(
            "logs.env",
            None,
            format!(
                "{} missing: log upload off (workstation-connect logs-key <access> <secret>)",
                env.display()
            ),
        ),
        Err(e) => Step::fail("logs.env", None, format!("{e:#}")),
    });
    steps
}

async fn section_kde(want: Option<&str>) -> Vec<Step> {
    let mut steps = Vec::new();
    let t = Instant::now();
    let kde = match Kde::connect().await {
        Ok(k) => k,
        Err(e) => return vec![Step::fail("session bus", Some(t), format!("{e:#}"))],
    };
    // Hung kdeconnectd: every following call would only time out.
    let t = Instant::now();
    match kde.health().await {
        Ok(crate::kde::Health::Hung) => {
            return vec![Step::fail(
                "kdeconnectd answers",
                Some(t),
                format!(
                    "HUNG: on D-Bus but no answer in {} s. The daemon restarts it after 2 hung \
                     checks (2 min apart, at most once per 10 min); now: systemctl --user restart {}",
                    crate::kde::PROBE_TIMEOUT.as_secs(),
                    crate::kde::UNIT
                ),
            )];
        }
        Ok(h) => steps.push(Step::pass(
            "kdeconnectd answers",
            Some(t),
            match h {
                crate::kde::Health::NotRunning => "not running yet: D-Bus activation starts it",
                _ => "yes",
            },
        )),
        Err(e) => steps.push(Step::fail("kdeconnectd answers", Some(t), format!("{e:#}"))),
    }
    steps.push(
        match std::fs::read_to_string(crate::kde::logging_dropin_path()) {
            Ok(s) if s == crate::kde::logging_dropin() => {
                Step::pass("kdeconnectd logging", None, crate::kde::QT_LOGGING_RULES)
            }
            Ok(_) => Step::fail(
                "kdeconnectd logging",
                None,
                "drop-in outdated: workstation-connect setup",
            ),
            Err(_) => Step::fail(
                "kdeconnectd logging",
                None,
                "drop-in missing (kdeconnectd logs almost nothing): workstation-connect setup",
            ),
        },
    );
    let t = Instant::now();
    match kde.paired().await {
        Ok(ids) => steps.push(Step::pass(
            "kdeconnectd on D-Bus",
            Some(t),
            format!("{} paired device(s)", ids.len()),
        )),
        Err(e) => {
            steps.push(Step::fail(
                "kdeconnectd on D-Bus",
                Some(t),
                format!("{e:#}"),
            ));
            return steps;
        }
    }
    let t = Instant::now();
    let id = match kde.find_phone(want).await {
        Ok(id) => id,
        Err(e) => {
            steps.push(Step::fail("phone device", Some(t), format!("{e:#}")));
            return steps;
        }
    };
    let info = match kde.device_info(&id).await {
        Ok(i) => i,
        Err(e) => {
            steps.push(Step::fail("phone device", Some(t), format!("{id}: {e:#}")));
            return steps;
        }
    };
    steps.push(Step::pass(
        "phone device",
        Some(t),
        format!("{} ({id})", info.name),
    ));
    steps.push(if info.paired {
        Step::pass("paired", None, "yes")
    } else {
        Step::fail("paired", None, "no: pair from the phone app")
    });
    let links = format!("links {}", crate::kde::links(&info));
    steps.push(if info.reachable {
        Step::pass("reachable", None, links)
    } else {
        Step::fail("reachable", None, format!("no: {links}"))
    });
    for e in &info.errors {
        steps.push(Step::fail("D-Bus", None, e.clone()));
    }
    for (plugin, what) in KEY_PLUGINS {
        let name = format!(
            "plugin {} ({what})",
            plugin.trim_start_matches("kdeconnect_")
        );
        steps.push(if !info.reachable {
            Step::skip(
                &name,
                "phone not reachable: plugins only load while connected",
            )
        } else if info.plugins.iter().any(|p| p == plugin) {
            Step::pass(&name, None, "loaded")
        } else {
            Step::fail(&name, None, "not loaded (disabled on laptop or phone?)")
        });
    }
    steps.push(Step::pass("loaded plugins", None, info.plugins.join(", ")));
    steps.push(portal_step());
    let t = Instant::now();
    let build = crate::kdebuild::check().await;
    let exe = crate::kde::daemon_exe(&kde).await;
    let (ok, detail) = patch_verdict(&build, &exe, &crate::kdebuild::prefix());
    steps.push(if ok {
        Step::pass("kdeconnect BT patch", Some(t), detail)
    } else {
        Step::fail("kdeconnect BT patch", Some(t), detail)
    });
    let t = Instant::now();
    steps.push(match crate::kdebuild::arch_package().await {
        Ok(None) => Step::pass("Arch kdeconnect package", Some(t), "not installed"),
        Ok(Some(v)) => Step::fail(
            "Arch kdeconnect package",
            Some(t),
            format!(
                "kdeconnect {v} still installed (duplicate daemon/plugins): run \
                 `workstation-connect kdeconnect build` in a terminal, it removes it"
            ),
        ),
        Err(e) => Step::skip("Arch kdeconnect package", format!("{e:#}")),
    });
    if info.reachable {
        let t = Instant::now();
        steps.push(Step::timed(
            "kde connect ping",
            t,
            kde.ping(
                &id,
                &format!("workstation-connect selftest from {}", logs::hostname()),
            )
            .await
            .map(|()| "sent: it should show on the phone".to_string()),
        ));
    } else {
        steps.push(Step::skip("kde connect ping", "phone not reachable"));
    }
    steps
}

/// Trackpad input needs the RemoteDesktop portal routed to luminous (README: Setup).
/// KDE Connect over Tailscale: our address, the phone's (via the daemon), kdeconnectd's custom devices.
async fn section_tailscale(status: &Option<Value>) -> Vec<Step> {
    let iface = crate::tailscale::IFACE;
    let mut steps = vec![match crate::tailscale::own_ipv4() {
        Ok(Some(ip)) => Step::pass("laptop Tailscale address", None, format!("{ip} on {iface}")),
        Ok(None) => Step::fail(
            "laptop Tailscale address",
            None,
            format!("no IPv4 in 100.64.0.0/10 on {iface}: Tailscale up? (sudo tailscale up)"),
        ),
        Err(e) => Step::fail("laptop Tailscale address", None, format!("getifaddrs: {e}")),
    }];
    let Some(v) = status else {
        steps.push(Step::skip(
            "phone Tailscale address",
            "daemon not reachable",
        ));
        return steps;
    };
    let phone = v["tailscale"]["phone"].as_str().map(str::to_string);
    if v["tailscale"]["phone_paused"] == true {
        // The kept address is stale: the custom devices check below would pass for nothing.
        let why = format!(
            "{} (last address: {})",
            crate::tailscale::PAUSED_MSG,
            phone.as_deref().unwrap_or("none")
        );
        steps.push(Step::fail("phone Tailscale address", None, why));
        return steps;
    }
    let app = v["phone"]["state"]["version"].as_u64();
    let Some(phone) = phone else {
        let why = match app {
            Some(pv) if pv < u64::from(crate::proto::TAILSCALE_VERSION) => format!(
                "phone app protocol v{pv} doesn't send it (v{} does): update the app",
                crate::proto::TAILSCALE_VERSION
            ),
            Some(_) => "phone reports none: Tailscale on in the phone's Tailscale app?".into(),
            None => "never reported: phone link not connected yet (section b)".into(),
        };
        steps.push(Step::fail("phone Tailscale address", None, why));
        return steps;
    };
    steps.push(Step::pass("phone Tailscale address", None, &phone));
    let t = Instant::now();
    let custom = async { Kde::connect().await?.custom_devices().await };
    steps.push(match custom.await {
        Ok(list) if list.iter().any(|e| e.trim() == phone) => {
            Step::pass("in kdeconnectd custom devices", Some(t), list.join(", "))
        }
        Ok(list) => Step::fail(
            "in kdeconnectd custom devices",
            Some(t),
            format!(
                "{phone} missing (daemon adds it within 15 s; paused?): [{}]",
                list.join(", ")
            ),
        ),
        Err(e) => Step::fail("in kdeconnectd custom devices", Some(t), format!("{e:#}")),
    });
    steps
}

fn portal_step() -> Step {
    let cfg = crate::config::xdg_config();
    let portals = cfg.join("xdg-desktop-portal/hyprland-portals.conf");
    let whitelist = cfg.join("xdg-desktop-portal-luminous/whitelist.json");
    let read = |p: &std::path::Path| {
        std::fs::read_to_string(p)
            .map_err(|e| debug!("selftest: {}: {e}", p.display()))
            .ok()
    };
    let routed = read(&portals).is_some_and(|t| {
        t.lines()
            .any(|l| l.replace(' ', "") == "org.freedesktop.impl.portal.RemoteDesktop=luminous")
    });
    let listed = read(&whitelist).is_some_and(|t| t.contains("org.kde.kdeconnect.daemon"));
    match (routed, listed) {
        (true, true) => Step::pass(
            "trackpad portal config",
            None,
            "RemoteDesktop → luminous, KDE Connect whitelisted",
        ),
        _ => Step::fail(
            "trackpad portal config",
            None,
            format!(
                "RemoteDesktop=luminous in {}: {routed}; kdeconnect in {}: {listed}",
                portals.display(),
                whitelist.display()
            ),
        ),
    }
}

/// Uploads report + logs: through the daemon (shares its journal cursor), else directly.
async fn upload(report: &str) -> Result<Option<String>> {
    match daemon(json!({"cmd": "upload", "reason": "selftest", "report": report})).await {
        Ok(v) => Ok(v["key"].as_str().map(String::from)),
        Err(e) if crate::ctl::request("status").await.is_err() => {
            eprintln!("daemon not reachable ({e:#}): uploading directly");
            logs::upload(&[Reason::Selftest], Some(report)).await
        }
        Err(e) => Err(e),
    }
}

/// Runs workstation's `t3-thread` (T3 Code CLI on the rocky VM over ssh), `stdin` piped in.
async fn t3_thread(args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut child = Command::new("t3-thread")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("t3-thread: {e} (workstation's bin on PATH?)"))?;
    let mut pipe = child.stdin.take().expect("piped");
    if let Some(text) = stdin {
        pipe.write_all(text.as_bytes()).await?;
    }
    drop(pipe);
    let out = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("t3-thread {}: no answer after 60 s", args[0]))??;
    if !out.status.success() {
        bail!(
            "t3-thread {}: {}: {}",
            args[0],
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Hands the report to Rocky in a new thread of this repo's project. Returns the thread id.
async fn send_to_rocky(text: &str) -> Result<String> {
    let out = t3_thread(
        &[
            "start",
            "--title",
            "workstation-connect selftest",
            "workstation-connect",
            "-",
        ],
        Some(text),
    )
    .await?;
    thread_id(&out)
        .map(String::from)
        .ok_or_else(|| anyhow::anyhow!("t3-thread start: no thread id in its output: {out:?}"))
}

/// `t3 thread start` prints only the new thread's id; the last line, in case anything precedes it.
fn thread_id(out: &str) -> Option<&str> {
    out.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .filter(|l| !l.contains(char::is_whitespace))
}

/// The thread's web link: `t3 thread start` has none, `t3 thread show --json` does.
async fn thread_link(id: &str) -> Result<String> {
    let out = t3_thread(&["show", "--json", id], None).await?;
    link_of(&out).ok_or_else(|| anyhow::anyhow!("t3-thread show: no thread.link in its JSON"))
}

fn link_of(show_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(show_json).ok()?;
    v.pointer("/thread/link")?.as_str().map(String::from)
}

pub async fn run(no_hotspot: bool, no_send: bool) -> Result<()> {
    info!(no_hotspot, no_send, "selftest starting");
    let host = logs::hostname();
    let (cfg, cfg_err) = match Config::load() {
        Ok(c) => (Some(c), String::new()),
        Err(e) => (None, format!("{e:#}")),
    };
    let mut status = None;
    let mut sections: Vec<(String, Vec<Step>)> = Vec::new();

    eprintln!("a. versions, daemon, config…");
    sections.push((
        "a. versions, daemon, config".into(),
        section_basics(&cfg, &cfg_err, &mut status).await,
    ));
    let up = status.is_some();

    eprintln!("b. phone link…");
    sections.push((
        "b. phone link (Bluetooth RFCOMM)".into(),
        if up {
            daemon_steps(json!({"cmd": "selftest_link"})).await
        } else {
            vec![Step::skip("phone link", "daemon not reachable")]
        },
    ));

    eprintln!("c. hotspot (≤ ~90 s)…");
    sections.push((
        "c. hotspot".into(),
        if no_hotspot {
            vec![Step::skip("hotspot", "--no-hotspot")]
        } else if up {
            daemon_steps(json!({"cmd": "selftest_hotspot"})).await
        } else {
            vec![Step::skip("hotspot", "daemon not reachable")]
        },
    ));

    eprintln!("d. KDE Connect…");
    let want = cfg.as_ref().and_then(|c| c.kdeconnect_device.clone());
    sections.push(("d. KDE Connect".into(), section_kde(want.as_deref()).await));

    eprintln!("e. KDE Connect over Tailscale…");
    sections.push((
        "e. KDE Connect over Tailscale".into(),
        section_tailscale(&status).await,
    ));

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let report = render(
        &format!(
            "workstation-connect selftest on {host}, {} ({})",
            VERSION_LONG,
            logs::amz_date(secs)
        ),
        &sections,
    );
    println!("{report}");
    info!(
        failures = failures(&sections),
        bytes = report.len(),
        "selftest report ready"
    );

    let key = match upload(&report).await {
        Ok(Some(k)) => {
            println!("uploaded: s3://workstation-connect-logs/{k}");
            Some(k)
        }
        Ok(None) => {
            println!(
                "not uploaded: log upload off (no {})",
                logs::env_path().display()
            );
            None
        }
        Err(e) => {
            println!("upload failed: {e:#}");
            None
        }
    };

    if no_send {
        println!("--no-send: not handed to Rocky");
    } else {
        let where_ = key.as_deref().map_or("logs not uploaded".to_string(), |k| {
            format!("logs: s3://workstation-connect-logs/{k}")
        });
        let text = format!(
            "workstation-connect selftest from {host}: please analyse and fix failures ({where_})\n\n{report}"
        );
        match send_to_rocky(&text).await {
            Ok(id) => {
                info!(thread = %id, "selftest report handed to Rocky");
                match thread_link(&id).await {
                    Ok(link) => println!("handed to Rocky: {link}"),
                    Err(e) => {
                        warn!("selftest: thread link for {id}: {e:#}");
                        println!("handed to Rocky: T3 thread {id} (no link: {e:#})");
                    }
                }
            }
            Err(e) => {
                warn!("selftest: not handed to Rocky: {e:#}");
                println!("not handed to Rocky: {e:#}");
                match &key {
                    Some(k) => {
                        println!("the report is still in the bucket: s3://workstation-connect-logs/{k}")
                    }
                    None => println!("the report above was not uploaded either"),
                }
            }
        }
    }
    match failures(&sections) {
        0 => Ok(()),
        n => bail!("{n} step(s) failed"),
    }
}

/// "kdeconnect BT patch": our build is current AND the running kdeconnectd (bus name owner) is it.
fn patch_verdict(
    build: &crate::kdebuild::BuildStatus,
    exe: &Result<Option<std::path::PathBuf>>,
    prefix: &std::path::Path,
) -> (bool, String) {
    use crate::kdebuild::BuildStatus as B;
    let current = match build {
        B::Current(m) => m,
        B::NotBuilt(r) => return (false, format!("not built: {r}; {}", crate::kde::PATCH_HINT)),
        B::NeedsRebuild(r) => {
            return (
                false,
                format!(
                    "needs rebuild: {r}; the daemon rebuilds automatically ({}), or {}",
                    crate::kdebuild::BUILD_UNIT,
                    crate::kde::PATCH_HINT
                ),
            );
        }
        B::Unknown(e) => return (false, format!("build status unknown: {e}")),
    };
    match exe {
        Ok(None) => (
            false,
            format!(
                "{current}, but org.kde.kdeconnect has no owner (kdeconnectd not running): \
                 systemctl --user start {}",
                crate::kde::UNIT
            ),
        ),
        Ok(Some(exe)) => {
            let replaced = exe.to_string_lossy().ends_with(" (deleted)");
            if exe.starts_with(prefix) && !replaced {
                (true, format!("{current}, running {}", exe.display()))
            } else {
                (
                    false,
                    format!(
                        "{current}, but the running kdeconnectd is {}, not ours: \
                         systemctl --user restart {}",
                        exe.display(),
                        crate::kde::UNIT
                    ),
                )
            }
        }
        Err(e) => (
            false,
            format!("{current}, running kdeconnectd unknown: {e:#}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tailscale_names_paused_phone() {
        let v = serde_json::json!({"tailscale": {"phone": "100.64.0.2", "phone_paused": true},
            "phone": {"state": {"version": 7}}});
        let steps = section_tailscale(&Some(v)).await;
        let last = steps.last().unwrap();
        assert_eq!(last.name, "phone Tailscale address");
        assert_eq!(last.res, Res::Fail);
        assert!(last.detail.contains(crate::tailscale::PAUSED_MSG));
        assert!(last.detail.contains("100.64.0.2"));
    }

    #[test]
    fn patch_verdict_names_the_wrong_part() {
        use crate::kdebuild::BuildStatus as B;
        let prefix = std::path::Path::new("/h/.local/share/workstation-connect/kdeconnect");
        let cur = B::Current("kdeconnect 26.08.3 current".into());
        let ours = Ok(Some(prefix.join("bin/kdeconnectd")));
        assert!(patch_verdict(&cur, &ours, prefix).0);
        let (ok, d) = patch_verdict(&cur, &Ok(Some("/usr/bin/kdeconnectd".into())), prefix);
        assert!(!ok && d.contains("/usr/bin/kdeconnectd") && d.contains("restart"));
        let deleted = Ok(Some(prefix.join("bin/kdeconnectd (deleted)")));
        assert!(!patch_verdict(&cur, &deleted, prefix).0);
        let old = Ok(Some(std::path::PathBuf::from(format!(
            "{}.old/bin/kdeconnectd",
            prefix.display()
        ))));
        assert!(!patch_verdict(&cur, &old, prefix).0);
        let (ok, d) = patch_verdict(&cur, &Ok(None), prefix);
        assert!(!ok && d.contains("no owner"));
        let (ok, d) = patch_verdict(&B::NeedsRebuild("qt6-base changed".into()), &ours, prefix);
        assert!(!ok && d.contains("needs rebuild: qt6-base changed"));
        let (ok, d) = patch_verdict(&B::NotBuilt("not built (/x)".into()), &ours, prefix);
        assert!(!ok && d.starts_with("not built"));
    }

    #[test]
    fn renders_report() {
        let r = render(
            "t",
            &[(
                "a".into(),
                vec![
                    Step::new("x", Res::Pass, Some(12), "ok"),
                    Step::new("y", Res::Fail, None, "boom"),
                    Step::skip("z", "--no-hotspot"),
                ],
            )],
        );
        assert!(r.contains("PASS     12 ms  x: ok"), "{r}");
        assert!(r.contains("FAIL         -  y: boom"), "{r}");
        assert!(r.contains("SKIP         -  z: --no-hotspot"), "{r}");
        assert!(r.ends_with("summary: 1 pass, 1 fail, 1 skip\n"), "{r}");
    }

    #[test]
    fn steps_roundtrip_json() {
        let s = vec![Step::new("ping", Res::Pass, Some(80), "80 ms")];
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v[0]["res"], "PASS");
        assert_eq!(serde_json::from_value::<Vec<Step>>(v).unwrap(), s);
    }

    #[test]
    fn parses_thread_id() {
        assert_eq!(thread_id("4eff253f-0d9c\n"), Some("4eff253f-0d9c"));
        assert_eq!(thread_id("warming up\n4eff253f-0d9c\n\n"), Some("4eff253f-0d9c"));
        assert_eq!(thread_id(""), None);
        assert_eq!(thread_id("Thread failed to start"), None);
    }

    #[test]
    fn parses_thread_link() {
        let show = r#"{"thread":{"threadId":"t1","link":"https://app.t3.codes/threads/env/t1"},"error":null}"#;
        assert_eq!(link_of(show).as_deref(), Some("https://app.t3.codes/threads/env/t1"));
        assert_eq!(link_of(r#"{"thread":{"threadId":"t1"}}"#), None);
        assert_eq!(link_of("not json"), None);
    }
}
