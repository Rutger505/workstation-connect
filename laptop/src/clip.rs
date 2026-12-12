//! What `clip` would send: laptop clipboard type via `wl-paste --list-types` (mime types only,
//! never content). kdeconnectd's `sendClipboard` returns nothing and silently drops packet types
//! the phone doesn't advertise, so we decide ourselves what can really go out.

use anyhow::{Context, Result, bail};
use std::time::Duration;
use tokio::process::Command;
use tracing::debug;

/// Phone handles `kdeconnect.clipboard.file` (images, copied files). Not yet: app issue
/// "Receive images from the laptop clipboard" (Rutger505/workstation-connect-android).
pub const PHONE_RECEIVES_FILES: bool = false;

const LIST_TIMEOUT: Duration = Duration::from_secs(3);

/// Clipboard top element, in kdeconnectd's order (`ClipboardListener`: urls, image, text).
#[derive(Debug, PartialEq)]
pub enum Kind {
    /// Copied files (`text/uri-list`): kdeconnectd sends them as `kdeconnect.clipboard.file`.
    Files,
    /// `image/*` (mime kept for logs): also `kdeconnect.clipboard.file`.
    Image(String),
    Text,
    Empty,
    /// None of the above (mime types kept for logs): kdeconnectd would send an empty text.
    Other(Vec<String>),
}

impl Kind {
    /// Short name for logs/notifications.
    pub fn name(&self) -> &'static str {
        match self {
            Kind::Files => "files",
            Kind::Image(_) => "image",
            Kind::Text => "text",
            Kind::Empty => "empty",
            Kind::Other(_) => "other",
        }
    }

    /// Can really reach the phone.
    pub fn sendable(&self) -> bool {
        match self {
            Kind::Text => true,
            Kind::Files | Kind::Image(_) => PHONE_RECEIVES_FILES,
            Kind::Empty | Kind::Other(_) => false,
        }
    }
}

fn is_text(mime: &str) -> bool {
    mime.starts_with("text/plain") || matches!(mime, "UTF8_STRING" | "STRING" | "TEXT")
}

/// Classifies `wl-paste --list-types` output.
pub fn classify(types: &str) -> Kind {
    let types: Vec<&str> = types
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if types.is_empty() {
        return Kind::Empty;
    }
    if types.contains(&"text/uri-list") {
        return Kind::Files;
    }
    if let Some(m) = types.iter().find(|m| m.starts_with("image/")) {
        return Kind::Image(m.to_string());
    }
    if types.iter().any(|m| is_text(m)) {
        return Kind::Text;
    }
    Kind::Other(types.iter().map(|m| m.to_string()).collect())
}

/// Current laptop clipboard kind. Err = can't tell (no wl-clipboard, no Wayland, timeout).
pub async fn current() -> Result<Kind> {
    if !crate::actions::which("wl-paste") {
        bail!("wl-paste not installed (wl-clipboard)");
    }
    let o = tokio::time::timeout(
        LIST_TIMEOUT,
        Command::new("wl-paste")
            .arg("--list-types")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .with_context(|| {
        format!(
            "wl-paste --list-types: no exit in {} s",
            LIST_TIMEOUT.as_secs()
        )
    })?
    .context("wl-paste --list-types")?;
    let stdout = String::from_utf8_lossy(&o.stdout);
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        // wl-paste exits 1 with "Nothing is copied" on an empty clipboard.
        if err.contains("Nothing is copied") {
            debug!("wl-paste: clipboard empty");
            return Ok(Kind::Empty);
        }
        bail!("wl-paste --list-types: {} ({})", err.trim(), o.status);
    }
    let kind = classify(&stdout);
    debug!(
        kind = kind.name(),
        types = stdout.lines().count(),
        "clipboard type"
    );
    Ok(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_types() {
        assert_eq!(classify(""), Kind::Empty);
        assert_eq!(
            classify("text/plain;charset=utf-8\nUTF8_STRING\nTEXT\n"),
            Kind::Text
        );
        assert_eq!(classify("STRING\n"), Kind::Text);
        assert_eq!(
            classify("image/png\ntext/plain\n"),
            Kind::Image("image/png".into())
        );
        assert_eq!(
            classify("x-special/gnome-copied-files\ntext/uri-list\nimage/png\ntext/plain\n"),
            Kind::Files
        );
        assert_eq!(
            classify("application/x-foo\n"),
            Kind::Other(vec!["application/x-foo".into()])
        );
    }

    #[test]
    fn only_text_sendable_for_now() {
        assert!(Kind::Text.sendable());
        assert!(!Kind::Image("image/png".into()).sendable());
        assert!(!Kind::Files.sendable());
        assert!(!Kind::Empty.sendable());
    }
}
