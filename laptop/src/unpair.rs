//! `workstation-connect unpair`: forget the phone on the laptop side. Each step is best-effort;
//! the summary says what happened, exit code 1 when any step failed. config.toml stays as it is
//! (read-only by design): the final message says what to change for another phone.

use crate::config::Config;
use crate::kde::Kde;
use crate::phone::call;
use anyhow::{Context, Result, anyhow, bail};
use bluer::{Address, Session};
use tracing::{debug, info, warn};

enum Outcome {
    Done(String),
    Skipped(String),
}

pub async fn run(keep_bluetooth: bool) -> Result<()> {
    info!(keep_bluetooth, "unpair");
    let cfg = Config::load()
        .map_err(|e| warn!("unpair: {e:#}: Bluetooth address and KDE Connect device unknown"))
        .ok();
    let kde = Kde::connect().await;
    let want = cfg.as_ref().and_then(|c| c.kdeconnect_device.as_deref());
    let steps = [
        ("KDE Connect pairing", kde_pairing(&kde, want).await),
        ("Tailscale custom device", custom_device(&kde).await),
        ("remembered screen address", screen_address()),
        (
            "Bluetooth bond",
            if keep_bluetooth {
                Ok(Outcome::Skipped("kept (--keep-bluetooth)".into()))
            } else {
                bluetooth(cfg.as_ref()).await
            },
        ),
    ];
    let mut failed = 0;
    for (name, res) in steps {
        match res {
            Ok(Outcome::Done(m)) => {
                info!(step = name, "unpair: {m}");
                println!("OK    {name}: {m}");
            }
            Ok(Outcome::Skipped(m)) => {
                debug!(step = name, "unpair: skipped: {m}");
                println!("SKIP  {name}: {m}");
            }
            Err(e) => {
                warn!(step = name, "unpair: {e:#}");
                println!("FAIL  {name}: {e:#}");
                failed += 1;
            }
        }
    }
    println!();
    if keep_bluetooth {
        println!(
            "The Bluetooth bond stays, so the daemon keeps its link to this phone (automatic \
             hotspot). Pair KDE Connect again from the phone app to get KDE Connect back."
        );
    }
    match &cfg {
        Some(c) => println!(
            "config.toml still points to this phone (phone = \"{}\"). Another phone: pair it over \
             Bluetooth, put its address in `phone` (and its name in `kdeconnect_device`, if set) in \
             {}, run `systemctl --user restart workstation-connect`, pair the laptop in the phone \
             app, then run `workstation-connect setup`. Same phone again: pair it over Bluetooth \
             and in the app, config.toml stays as it is.",
            c.phone,
            crate::config::dir().join("config.toml").display()
        ),
        None => println!(
            "config.toml couldn't be read: fix it, then pair a phone as described in the README \
             (Setup)."
        ),
    }
    if failed > 0 {
        bail!("unpair: {failed} step(s) failed");
    }
    Ok(())
}

fn kde_of(kde: &Result<Kde>) -> Result<&Kde> {
    kde.as_ref()
        .map_err(|e| anyhow!("{e:#}").context("kdeconnectd unreachable"))
}

async fn kde_pairing(kde: &Result<Kde>, want: Option<&str>) -> Result<Outcome> {
    let kde = kde_of(kde)?;
    let Some(id) = kde.paired_phone(want).await? else {
        return Ok(Outcome::Skipped(match want {
            Some(w) => format!("no paired device '{w}' (kdeconnect_device)"),
            None => "no paired phone".into(),
        }));
    };
    let reachable = kde.reachable(&id).await.unwrap_or_else(|e| {
        debug!("unpair: {id}: reachable unknown: {e:#}");
        false
    });
    kde.unpair(&id).await.map_err(|e| {
        if crate::kde::timed_out(&e) {
            e.context("kdeconnectd not answering (hung? the daemon restarts it)")
        } else {
            e
        }
    })?;
    Ok(Outcome::Done(if reachable {
        format!("unpaired {id}, the phone app drops the pairing too")
    } else {
        format!(
            "unpaired {id}; the phone wasn't reachable, so also remove the laptop in the phone app"
        )
    }))
}

async fn custom_device(kde: &Result<Kde>) -> Result<Outcome> {
    let Some(ip) = crate::tailscale::load_managed() else {
        return Ok(Outcome::Skipped("none added by the daemon".into()));
    };
    let kde = kde_of(kde)?;
    let current = kde.custom_devices().await?;
    let list = crate::tailscale::without(&current, ip);
    let removed = list != current;
    if removed {
        kde.set_custom_devices(&list).await?;
    } else {
        debug!(%ip, "unpair: managed custom device already gone from kdeconnectd");
    }
    crate::tailscale::forget_managed()?;
    Ok(Outcome::Done(if removed {
        format!("removed the phone's address {ip}")
    } else {
        format!("the phone's address {ip} was already gone, forgot it")
    }))
}

fn screen_address() -> Result<Outcome> {
    let path = crate::screen::state_path();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(Outcome::Done(format!("deleted {}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(Outcome::Skipped("none remembered".into()))
        }
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

async fn bluetooth(cfg: Option<&Config>) -> Result<Outcome> {
    let cfg = cfg.context("config.toml unreadable: phone's Bluetooth address unknown")?;
    let addr: Address = cfg.phone.parse().with_context(|| {
        format!(
            "config.toml phone = {:?}: not a Bluetooth address",
            cfg.phone
        )
    })?;
    let (_session, adapter) = call("open session", async {
        let session = Session::new().await?;
        let adapter = session.default_adapter().await?;
        bluer::Result::Ok((session, adapter))
    })
    .await?;
    let known = call("known devices", adapter.device_addresses()).await?;
    if !known.contains(&addr) {
        return Ok(Outcome::Skipped(format!("{addr} not known to bluetoothd")));
    }
    call("remove device", adapter.remove_device(addr)).await?;
    Ok(Outcome::Done(format!("removed {addr} and its link keys")))
}
