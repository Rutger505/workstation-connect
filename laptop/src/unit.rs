//! Keeps the installed systemd user unit equal to the one this build ships, at daemon start.
//! Best-effort: a failure is logged, the daemon starts anyway.

use crate::config::xdg_config;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;
use tracing::{debug, info, warn};

const UNIT: &str = "workstation-connect.service";
const UNIT_FILE: &str = include_str!("../dist/workstation-connect.service");

pub fn sync() {
    if let Err(e) = install(&xdg_config().join("systemd/user")) {
        warn!("unit: install {UNIT}: {e:#}");
    }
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

/// Writes the unit when missing or outdated; enables it only when it was missing (a later
/// `systemctl --user disable` stays respected).
fn install(units: &Path) -> Result<()> {
    let path = units.join(UNIT);
    let current = std::fs::read_to_string(&path).ok();
    if current.as_deref() == Some(UNIT_FILE) {
        debug!("unit: {} up to date", path.display());
        return Ok(());
    }
    std::fs::create_dir_all(units)?;
    std::fs::write(&path, UNIT_FILE).with_context(|| format!("write {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    if current.is_none() {
        systemctl(&["enable", UNIT])?;
    }
    info!("unit: installed {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_file_starts_the_daemon() {
        assert!(UNIT_FILE.contains("ExecStart=/usr/bin/env workstation-connect daemon"));
    }
}
