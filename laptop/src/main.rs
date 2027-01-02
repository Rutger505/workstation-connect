mod actions;
mod adb_shim;
mod bt_release;
mod btsock;
mod clip;
mod config;
mod ctl;
mod daemon;
mod faults;
mod kde;
mod kdebuild;
mod logging;
mod logic;
mod logs;
mod net;
mod notif_trace;
mod phone;
mod proto;
mod screen;
mod screen_session;
mod screenwire;
mod sdp;
mod selftest;
mod sigv4;
mod tailscale;
mod unit;
mod unpair;
mod update;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use tracing::{debug, error};

/// Laptop side of workstation-connect: phone internet on demand over Bluetooth.
#[derive(Parser)]
#[command(version = update::VERSION)]
struct Cli {
    /// Print the full build commit (updater's stale-build guard).
    #[arg(long, hide = true, exclusive = true)]
    build_commit: bool,
    #[command(subcommand)]
    cmd: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon (systemd user service).
    Daemon,
    /// Print the daemon status as JSON.
    Status,
    /// Pause automation (turns the phone off if in use).
    Pause,
    /// Resume automation.
    Resume,
    /// Toggle pause (hotspot + KDE Connect).
    Toggle,
    /// Waybar custom module (exec, return-type json).
    Waybar,
    /// Action menu (walker/fuzzel/wofi/rofi).
    Menu,
    /// Send the laptop clipboard to the phone.
    Clip,
    /// Send files to the phone (file picker without arguments).
    Send { files: Vec<std::path::PathBuf> },
    /// Mount the phone's storage (sftp) and open it.
    Browse,
    /// Phone screen in a window (scrcpy over wireless debugging, else via the app's Shizuku helper).
    Screen,
    /// Ask the phone to disconnect a Bluetooth device (e.g. a speaker) before the laptop connects
    /// it. Prints "released" or "not connected on the phone"; errors: stderr, exit code 1.
    BluetoothRelease {
        /// Device address, AA:BB:CC:DD:EE:FF.
        mac: String,
    },
    /// Fake `adb` for scrcpy on the Shizuku route (also run as a symlink named `adb`).
    #[command(hide = true)]
    AdbShim {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// One-time kdeconnectd setup: notifications to phone, Bluetooth link, share folder.
    Setup,
    /// Check daemon, phone link, hotspot and KDE Connect step by step; upload the report + logs
    /// and hand it to Rocky (new T3 Code thread via `t3-thread`).
    Selftest {
        /// Skip the hotspot test (turns the phone's hotspot on and off).
        #[arg(long)]
        no_hotspot: bool,
        /// Don't hand the report to Rocky.
        #[arg(long)]
        no_send: bool,
    },
    /// Forget the phone: KDE Connect pairing, its Tailscale custom device, the remembered screen
    /// address and the Bluetooth bond. config.toml stays as it is.
    Unpair {
        /// Keep the Bluetooth bond (the daemon keeps its link to this phone).
        #[arg(long)]
        keep_bluetooth: bool,
    },
    /// Our patched kdeconnect build (pinned release + Bluetooth patch, own user unit).
    Kdeconnect {
        #[command(subcommand)]
        action: KdeconnectAction,
    },
    /// Store the write-only key for log uploads (~/.config/workstation-connect/logs.env).
    LogsKey { access: String, secret: String },
    /// Check for updates and install them (systemd user unit workstation-connect-update).
    UpdateListen,
    /// Install the latest GitHub release, restart the daemon.
    Update {
        /// Wait for Enter at the end (menu runs it in a fresh terminal).
        #[arg(long, hide = true)]
        pause: bool,
    },
}

#[derive(Subcommand)]
enum KdeconnectAction {
    /// Build + install in the foreground (prompts for sudo; FORCE=1 rebuilds even if current).
    Build,
    /// Print whether the build is current (exit 0), needs a rebuild (1) or isn't built (2).
    Check,
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Command::Daemon => "daemon",
            Command::Status => "status",
            Command::Pause => "pause",
            Command::Resume => "resume",
            Command::Toggle => "toggle",
            Command::Waybar => "waybar",
            Command::Menu => "menu",
            Command::Clip => "clip",
            Command::Send { .. } => "send",
            Command::Browse => "browse",
            Command::Screen => "screen",
            Command::BluetoothRelease { .. } => "bluetooth-release",
            Command::AdbShim { .. } => "adb-shim",
            Command::Setup => "setup",
            Command::Selftest { .. } => "selftest",
            Command::Unpair { .. } => "unpair",
            Command::Kdeconnect { .. } => "kdeconnect",
            Command::LogsKey { .. } => "logs-key",
            Command::UpdateListen => "update-listen",
            Command::Update { .. } => "update",
        }
    }
}

/// Logging for the fake adb: like an action (journal; stderr only on a terminal), since scrcpy
/// reads its stdout.
fn adb_shim(args: Vec<String>) -> ! {
    let level = config::Config::load().ok().and_then(|c| c.log_level);
    logging::init(logging::Kind::Action, level.as_deref());
    let code = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(adb_shim::main(args)))
        .unwrap_or_else(|e| {
            error!("adb-shim: no tokio runtime: {e}");
            1
        });
    std::process::exit(code)
}

fn lossy_args(skip: usize) -> Vec<String> {
    std::env::args_os()
        .skip(skip)
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn main() -> Result<()> {
    // Busybox style: scrcpy runs us as `adb` (symlink made by `screen`, Shizuku route).
    let argv0 = std::env::args_os().next().unwrap_or_default();
    if std::path::Path::new(&argv0).file_name() == Some(std::ffi::OsStr::new("adb")) {
        adb_shim(lossy_args(1));
    }
    if let Some(cmd) = std::env::args_os().nth(1)
        && cmd == "adb-shim"
    {
        adb_shim(lossy_args(2));
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    // TRANSITIONAL: see update::called_by_updater.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if matches!(&args[..], [a] if a == "--version" || a == "-V") && update::called_by_updater() {
        println!("workstation-connect {}", update::VERSION_LONG);
        return Ok(());
    }
    let cli = Cli::parse();
    if cli.build_commit {
        println!("{}", update::COMMIT);
        return Ok(());
    }
    let Some(cmd) = cli.cmd else {
        Cli::command()
            .error(
                clap::error::ErrorKind::MissingSubcommand,
                "a subcommand is required",
            )
            .exit()
    };
    if let Command::Daemon = cmd {
        // Config first: it may set the log level. Its error is logged right after.
        let cfg = config::Config::load();
        let filter = logging::init(
            logging::Kind::Daemon,
            cfg.as_ref().ok().and_then(|c| c.log_level.as_deref()),
        );
        unit::sync();
        unit::sync_listener();
        logs::migrate_key_names();
        let res = match cfg {
            Ok(cfg) => daemon::run(cfg, &filter).await,
            Err(e) => Err(e),
        };
        if let Err(e) = res {
            error!("daemon stopped: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Command::UpdateListen = cmd {
        let cfg = config::Config::load();
        logging::init(
            logging::Kind::Daemon,
            cfg.as_ref().ok().and_then(|c| c.log_level.as_deref()),
        );
        // A broken config must not stop the update that may fix it.
        let auto = cfg.map(|c| c.auto_update).unwrap_or_else(|e| {
            error!("config: {e:#}: updating automatically");
            true
        });
        return update::listen::run(auto).await;
    }
    let action = matches!(
        cmd,
        Command::Waybar
            | Command::Menu
            | Command::Clip
            | Command::Send { .. }
            | Command::Browse
            | Command::Screen
            | Command::Unpair { .. }
            | Command::BluetoothRelease { .. }
    );
    if action {
        // Started from waybar/binds/menus: stderr goes nowhere, so also log to the journal.
        // Unpair too: what it removed belongs in the uploaded logs. Bluetooth release: run by
        // scripts. Waybar: what the bar showed.
        let level = match config::Config::load() {
            Ok(c) => c.log_level,
            Err(_) => None, // the action itself logs config problems
        };
        logging::init(logging::Kind::Action, level.as_deref());
    } else {
        logging::init(logging::Kind::Cli, None);
    }
    debug!(cmd = cmd.name(), version = update::VERSION, "cli");
    match cmd {
        Command::Daemon | Command::UpdateListen => unreachable!("handled above"),
        Command::Waybar => ctl::waybar().await,
        Command::Menu => actions::menu().await,
        Command::Clip => actions::run(actions::Action::Clipboard, vec![]).await,
        Command::Send { files } => actions::run(actions::Action::SendFiles, files).await,
        Command::Browse => actions::run(actions::Action::Browse, vec![]).await,
        Command::Screen => actions::run(actions::Action::Screen, vec![]).await,
        Command::BluetoothRelease { mac } => bt_release::run(&mac).await,
        Command::AdbShim { .. } => unreachable!("dispatched in main"),
        Command::Setup => actions::setup().await,
        Command::Unpair { keep_bluetooth } => unpair::run(keep_bluetooth).await,
        Command::Update { pause } => update::run(pause).await,
        Command::Selftest {
            no_hotspot,
            no_send,
        } => selftest::run(no_hotspot, no_send).await,
        Command::Kdeconnect { action } => match action {
            KdeconnectAction::Build => kdebuild::cli_build().await,
            KdeconnectAction::Check => kdebuild::cli_check().await,
        },
        Command::LogsKey { access, secret } => logs::write_key(&access, &secret),
        cmd => {
            let req = match cmd {
                Command::Pause => "pause",
                Command::Resume => "resume",
                Command::Toggle => "toggle",
                _ => "status",
            };
            println!("{}", ctl::request(req).await?);
            Ok(())
        }
    }
}
