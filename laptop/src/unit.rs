//! Keeps the installed systemd user units equal to the ones this build ships, at daemon start.
//! Best-effort: a failure is logged, the daemon starts anyway.

use crate::config::xdg_config;
use crate::update::listen;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tracing::{debug, info, warn};

const UNIT: &str = "workstation-connect.service";
const UNIT_FILE: &str = include_str!("../dist/workstation-connect.service");
const LISTENER_FILE: &str = include_str!("../dist/workstation-connect-update.service");

pub fn sync() {
    if let Err(e) = install(&xdg_config().join("systemd/user"), UNIT, UNIT_FILE) {
        warn!("unit: install {UNIT}: {e:#}");
    }
}

/// Installs the update listener's unit and starts it when it's new. In a thread: it may have to
/// wait for an older updater.
pub fn sync_listener() {
    std::thread::spawn(|| {
        let unit = format!("{}.service", listen::UNIT);
        wait_for_old_updater(&unit);
        let res = install(&xdg_config().join("systemd/user"), &unit, LISTENER_FILE).and_then(
            |changed| match changed {
                // Also starts a new one; a disabled one stays off.
                Change::New => systemctl(&["restart", &unit]),
                Change::Changed => systemctl(&["try-restart", &unit]),
                Change::None => Ok(()),
            },
        );
        if let Err(e) = res {
            warn!("unit: install {unit}: {e:#}");
        }
    });
}

/// TRANSITIONAL (Dec 2026): before the listener had its own unit, updates ran in a transient unit
/// of the same name, and such an update is what starts this build for the first time. Remove once
/// every laptop has the listener.
fn wait_for_old_updater(unit: &str) {
    for _ in 0..150 {
        let out = Command::new("systemctl")
            .args(["--user", "show", "--value", "-p", "Transient", unit])
            .output();
        if !out.is_ok_and(|o| o.stdout.trim_ascii() == b"yes") {
            return;
        }
        debug!("unit: older updater still running as {unit}, waiting");
        std::thread::sleep(Duration::from_secs(2));
    }
    warn!("unit: older updater still running as {unit}");
}

fn systemctl(args: &[&str]) -> Result<()> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("start systemctl")?;
    if !out.status.success() {
        bail!(
            "systemctl --user {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

enum Change {
    None,
    Changed,
    New,
}

/// Writes the unit when missing or outdated; enables it only when it was missing (a later
/// `systemctl --user disable` stays respected).
fn install(units: &Path, unit: &str, text: &str) -> Result<Change> {
    let path = units.join(unit);
    let current = std::fs::read_to_string(&path).ok();
    if current.as_deref() == Some(text) {
        debug!("unit: {} up to date", path.display());
        return Ok(Change::None);
    }
    std::fs::create_dir_all(units)?;
    std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    info!("unit: installed {}", path.display());
    if current.is_some() {
        return Ok(Change::Changed);
    }
    systemctl(&["enable", unit])?;
    Ok(Change::New)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_files_start_our_commands() {
        assert!(UNIT_FILE.contains("ExecStart=/usr/bin/env workstation-connect daemon\n"));
        assert!(
            LISTENER_FILE.contains("ExecStart=/usr/bin/env workstation-connect update-listen\n")
        );
    }
}
