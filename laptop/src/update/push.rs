//! Push trigger for the update check: a GitHub webhook posts `<ref> <after-sha>` to a public
//! ntfy.sh topic on every push; this thread streams the topic and wakes the check (`pushed`)
//! on a push to main and on every (re)connect (covers pushes missed while disconnected).
//! Blocking ureq in its own thread; the check itself stays in `watch` (one at a time, a wake
//! during a check is kept as one Notify permit).

use anyhow::{Context, Result};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, info, info_span, trace, warn};

/// Public repo: the topic isn't a secret, only a push notice (ref + sha) lands there.
const TOPIC: &str = "rutger505-workstation-connect-570314c7116126bc";
const BRANCH: &str = "refs/heads/main";
/// ntfy sends a keepalive every ~45 s: silence this long = dead link (suspend, network switch).
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const BACKOFF_MIN: Duration = Duration::from_secs(30);
const BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
/// A single line is ~200 bytes; bounds memory on a broken stream.
const MAX_LINE: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Open,
    Keepalive,
    /// Push notice: the ref (first word of the message).
    Message(String),
    /// Unknown event type (e.g. `poll_request`).
    Other(String),
}

/// One line of ntfy's `/json` stream; None: not JSON / no event.
pub fn parse_line(line: &str) -> Option<Event> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    Some(match v["event"].as_str()? {
        "open" => Event::Open,
        "keepalive" => Event::Keepalive,
        "message" => Event::Message(
            v["message"]
                .as_str()
                .and_then(|m| m.split_whitespace().next())
                .unwrap_or_default()
                .to_string(),
        ),
        other => Event::Other(other.to_string()),
    })
}

/// Should this event start an update check?
pub fn triggers(ev: &Event) -> bool {
    match ev {
        Event::Open => true,
        Event::Message(r) => r == BRANCH,
        Event::Keepalive | Event::Other(_) => false,
    }
}

fn next_backoff(cur: Duration) -> Duration {
    cur.saturating_mul(2).min(BACKOFF_MAX)
}

/// Starts the stream thread (lives as long as the daemon).
pub fn spawn(pushed: Arc<Notify>) {
    let res = std::thread::Builder::new()
        .name("update-push".into())
        .spawn(move || {
            let _span = info_span!("update").entered();
            run(&pushed);
        });
    if let Err(e) = res {
        warn!("update push stream: thread not started, polling only: {e:#}");
    }
}

fn run(pushed: &Notify) -> ! {
    let url = format!("https://ntfy.sh/{TOPIC}/json");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(READ_TIMEOUT))
        .user_agent(super::USER_AGENT)
        .build()
        .into();
    let mut backoff = BACKOFF_MIN;
    // Failed attempts since the last open: logs transitions, not every retry.
    let mut fails: u32 = 0;
    loop {
        let t = Instant::now();
        let res = stream(&agent, &url, pushed, &mut fails, &mut backoff);
        let up = t.elapsed().as_secs();
        match res {
            // Only after an open: server closed the stream.
            Ok(()) => info!(up_secs = up, "update push stream closed, reconnecting"),
            Err(e) => {
                fails += 1;
                if fails == 1 {
                    warn!(
                        up_secs = up,
                        "update push stream: {e:#}; retrying in {} s",
                        backoff.as_secs()
                    );
                } else {
                    debug!(
                        fails,
                        "update push stream: {e:#}; retrying in {} s",
                        backoff.as_secs()
                    );
                }
            }
        }
        std::thread::sleep(backoff);
        backoff = next_backoff(backoff);
    }
}

/// One connection: Ok when the server ends the stream, Err on connect/read failure (incl.
/// READ_TIMEOUT silence).
fn stream(
    agent: &ureq::Agent,
    url: &str,
    pushed: &Notify,
    fails: &mut u32,
    backoff: &mut Duration,
) -> Result<()> {
    debug!("update push stream: connecting");
    let res = agent
        .get(url)
        .call()
        .with_context(|| format!("GET {url}"))?;
    let mut reader = BufReader::new(res.into_body().into_reader());
    let mut line = String::new();
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_LINE)
            .read_line(&mut line)
            .context("read stream (silent or dropped)")?;
        if n == 0 {
            return Ok(());
        }
        let Some(ev) = parse_line(&line) else {
            debug!(bytes = n, "update push stream: unparsable line, ignored");
            continue;
        };
        match &ev {
            Event::Open => {
                info!(failed_before = *fails, "update push stream connected");
                *fails = 0;
                *backoff = BACKOFF_MIN;
            }
            Event::Keepalive => trace!("update push stream: keepalive"),
            Event::Message(r) if triggers(&ev) => debug!(git_ref = %r, "push to main"),
            Event::Message(r) => debug!(git_ref = %r, "push not to main: skipped"),
            Event::Other(t) => debug!(event = %t, "update push stream: event ignored"),
        }
        if triggers(&ev) {
            pushed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events() {
        assert_eq!(
            parse_line(r#"{"id":"a","time":1,"event":"open","topic":"t"}"#),
            Some(Event::Open)
        );
        assert_eq!(
            parse_line("{\"event\":\"keepalive\",\"topic\":\"t\"}\n"),
            Some(Event::Keepalive)
        );
        assert_eq!(
            parse_line(r#"{"event":"message","message":"refs/heads/main d3e27d4"}"#),
            Some(Event::Message("refs/heads/main".into()))
        );
        assert_eq!(
            parse_line(r#"{"event":"poll_request"}"#),
            Some(Event::Other("poll_request".into()))
        );
        assert_eq!(parse_line("not json"), None);
        assert_eq!(parse_line(r#"{"message":"x"}"#), None);
        assert_eq!(
            parse_line(r#"{"event":"message"}"#),
            Some(Event::Message(String::new()))
        );
    }

    #[test]
    fn only_open_and_main_trigger() {
        assert!(triggers(&Event::Open));
        assert!(triggers(&Event::Message("refs/heads/main".into())));
        assert!(!triggers(&Event::Message("refs/heads/ntfy-update".into())));
        assert!(!triggers(&Event::Message("refs/tags/v1".into())));
        assert!(!triggers(&Event::Message("refs/heads/main-old".into())));
        assert!(!triggers(&Event::Message(String::new())));
        assert!(!triggers(&Event::Keepalive));
        assert!(!triggers(&Event::Other("poll_request".into())));
    }

    #[test]
    fn backoff_doubles_to_cap() {
        assert_eq!(next_backoff(BACKOFF_MIN), Duration::from_secs(60));
        assert_eq!(next_backoff(Duration::from_secs(240)), BACKOFF_MAX);
        assert_eq!(next_backoff(BACKOFF_MAX), BACKOFF_MAX);
    }
}
