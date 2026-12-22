//! `workstation-connect bluetooth-release <MAC>`: asks the phone (via the daemon's link) to drop a
//! Bluetooth device, so the laptop can connect it next. Callers run it before every connect.

use anyhow::{Result, anyhow, bail};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// The daemon waits up to 6 s for the phone's reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, PartialEq, Eq)]
enum Released {
    Released,
    NotConnected,
}

/// `AA:BB:CC:DD:EE:FF` (any case) → bytes in written order.
pub fn parse_mac(mac: &str) -> Result<[u8; 6]> {
    let invalid = || anyhow!("invalid Bluetooth address {mac:?}: expected AA:BB:CC:DD:EE:FF");
    let mut out = [0u8; 6];
    let mut groups = mac.split(':');
    for b in &mut out {
        let g = groups.next().ok_or_else(invalid)?;
        if g.len() != 2 || !g.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        *b = u8::from_str_radix(g, 16).map_err(|_| invalid())?;
    }
    if groups.next().is_some() {
        return Err(invalid());
    }
    Ok(out)
}

fn parse_answer(answer: &str) -> Result<Released> {
    let v: serde_json::Value =
        serde_json::from_str(answer).map_err(|e| anyhow!("daemon answered with bad JSON: {e}"))?;
    if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        bail!("{e}");
    }
    match v.get("status").and_then(|s| s.as_str()) {
        Some("released") => Ok(Released::Released),
        Some("not_connected") => Ok(Released::NotConnected),
        _ => bail!("daemon answered unexpectedly: {answer}"),
    }
}

async fn release(mac: &str) -> Result<Released> {
    let addr = bluer::Address(parse_mac(mac)?);
    let req = serde_json::json!({"cmd": "bluetooth_release", "mac": addr.to_string()}).to_string();
    let answer = tokio::time::timeout(REQUEST_TIMEOUT, crate::ctl::request(&req))
        .await
        .map_err(|_| {
            anyhow!(
                "no answer from the daemon within {} s",
                REQUEST_TIMEOUT.as_secs()
            )
        })??;
    parse_answer(&answer)
}

/// Prints the outcome; any error → stderr, exit code 1.
pub async fn run(mac: &str) -> Result<()> {
    let t = Instant::now();
    match release(mac).await {
        Ok(r) => {
            info!(mac, outcome = ?r, ms = t.elapsed().as_millis() as u64, "bluetooth release");
            println!(
                "{}",
                match r {
                    Released::Released => "released",
                    Released::NotConnected => "not connected on the phone",
                }
            );
            Ok(())
        }
        Err(e) => {
            warn!(
                mac,
                ms = t.elapsed().as_millis() as u64,
                "bluetooth release: {e:#}"
            );
            eprintln!("{e:#}");
            std::process::exit(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mac() {
        assert_eq!(
            parse_mac("AA:BB:CC:DD:EE:FF").unwrap(),
            [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
        );
        assert_eq!(
            parse_mac("01:23:45:67:89:ab").unwrap(),
            [0x01, 0x23, 0x45, 0x67, 0x89, 0xab]
        );
        for bad in [
            "",
            "AA:BB:CC:DD:EE",
            "AA:BB:CC:DD:EE:FF:00",
            "AA:BB:CC:DD:EE:F",
            "AA:BB:CC:DD:EE:FFF",
            "AA-BB-CC-DD-EE-FF",
            "AA:BB:CC:DD:EE:GG",
            "+A:BB:CC:DD:EE:FF",
            "AA:BB:CC:DD:EE:FF:",
        ] {
            let e = parse_mac(bad).unwrap_err().to_string();
            assert!(e.contains("AA:BB:CC:DD:EE:FF"), "{bad}: {e}");
        }
    }

    #[test]
    fn parses_answers() {
        assert_eq!(
            parse_answer(r#"{"status":"released"}"#).unwrap(),
            Released::Released
        );
        assert_eq!(
            parse_answer(r#"{"status":"not_connected"}"#).unwrap(),
            Released::NotConnected
        );
        let e = parse_answer(r#"{"error":"phone not connected over Bluetooth"}"#).unwrap_err();
        assert_eq!(e.to_string(), "phone not connected over Bluetooth");
        assert!(parse_answer(r#"{"status":"maybe"}"#).is_err());
        assert!(parse_answer("status").is_err());
    }
}
