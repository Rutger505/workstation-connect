//! Does every phone notification really become a popup? Follows each one from kdeconnectd's D-Bus
//! signal to the notification server's answer and logs it under the id the phone logs when it
//! sends it ([`trace_id`]), so a lost one shows up in the uploaded logs: sent by the phone but not
//! here = lost on the way, "no popup" here = lost on this machine (WARN → log upload).
//! Reads titles in memory to match a popup; never logs them.

use anyhow::{Context, Result, anyhow};
use futures::StreamExt;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use zbus::message::Type;
use zbus::zvariant::OwnedValue;
use zbus::{MatchRule, Message, MessageStream, Proxy};

const PLUGIN: &str = "org.kde.kdeconnect.device.notifications";
const NOTIFICATION: &str = "org.kde.kdeconnect.device.notifications.notification";
const SERVER: &str = "org.freedesktop.Notifications";
/// Hint kdeconnectd puts on the popups of phone notifications, and only on those.
const PHONE_HINT: &str = "x-kdeconnect-source-device";
/// A popup follows kdeconnectd's signal within milliseconds.
const POPUP_WITHIN: Duration = Duration::from_secs(10);
/// The popup can also come just before the signal.
const POPUP_KEPT: Duration = Duration::from_secs(3);
const PROPERTY_TIMEOUT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_secs(1);
const RECONNECT: Duration = Duration::from_secs(30);

/// Twin: `NotificationTrace.id` in the app. Android's notification key can hold a chat id, so it
/// is only logged hashed.
pub fn trace_id(key: &str) -> String {
    hex::encode(&Sha256::digest(key.as_bytes())[..4])
}

/// Letters and digits only: kdeconnectd escapes HTML and KNotification may strip markup.
fn plain(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// A notification kdeconnectd announced that has to give a popup.
struct Expected {
    id: String,
    app: String,
    title: String,
    at: Instant,
    received_ms: u64,
}

struct Popup {
    summary: String,
    body: String,
    at: Instant,
}

impl Expected {
    /// kdeconnectd's two layouts: title "app", text "title: text", or title and text as they are.
    fn is(&self, popup: &Popup) -> bool {
        let (summary, title) = (plain(&popup.summary), plain(&self.title));
        (!title.is_empty() && summary == title)
            || (summary == plain(&self.app) && plain(&popup.body).starts_with(&title))
    }
}

/// Pairs announced notifications with popups, in either order.
#[derive(Default)]
struct Matcher {
    expected: Vec<Expected>,
    popups: Vec<Popup>,
}

impl Matcher {
    fn announced(&mut self, e: Expected) -> Option<Expected> {
        match self.popups.iter().position(|p| e.is(p)) {
            Some(i) => {
                self.popups.remove(i);
                Some(e)
            }
            None => {
                self.expected.push(e);
                None
            }
        }
    }

    fn shown(&mut self, p: Popup) -> Option<Expected> {
        match self.expected.iter().position(|e| e.is(&p)) {
            Some(i) => Some(self.expected.remove(i)),
            None => {
                self.popups.push(p);
                None
            }
        }
    }

    /// Those that got no popup in time.
    fn overdue(&mut self, now: Instant) -> Vec<Expected> {
        self.popups
            .retain(|p| now.duration_since(p.at) < POPUP_KEPT);
        let (late, waiting) = std::mem::take(&mut self.expected)
            .into_iter()
            .partition(|e| now.duration_since(e.at) >= POPUP_WITHIN);
        self.expected = waiting;
        late
    }
}

fn log_shown(e: &Expected, now: Instant) {
    info!(
        id = %e.id,
        app = %e.app,
        received_ms = e.received_ms,
        after_ms = now.duration_since(e.at).as_millis() as u64,
        "phone notification: popup shown"
    );
}

/// Daemon task.
pub async fn run() {
    let mut last_err = None;
    loop {
        let Err(e) = follow(&mut last_err).await;
        let e = format!("{e:#}");
        if last_err.as_ref() != Some(&e) {
            warn!("phone notifications aren't followed: {e}");
            last_err = Some(e);
        }
        tokio::time::sleep(RECONNECT).await;
    }
}

async fn follow(last_err: &mut Option<String>) -> Result<std::convert::Infallible> {
    let conn = zbus::Connection::session().await.context("session bus")?;
    let signals = |iface: &'static str, member: &'static str| -> Result<MatchRule<'static>> {
        Ok(MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(iface)?
            .member(member)?
            .build())
    };
    // A first notification announces itself on the plugin, an update on the notification object.
    let posted = MessageStream::for_match_rule(signals(PLUGIN, "notificationPosted")?, &conn, None);
    let updated = MessageStream::for_match_rule(signals(NOTIFICATION, "ready")?, &conn, None);
    let mut announced = futures::stream::select(
        posted.await.context("watch notificationPosted")?,
        updated.await.context("watch notification updates")?,
    );
    let mut bus = monitor().await?;
    let mut calls: HashMap<(String, u32), Popup> = HashMap::new();
    let mut matcher = Matcher::default();
    let mut tick = tokio::time::interval(TICK);
    info!("following phone notifications to their popup");
    *last_err = None;
    loop {
        tokio::select! {
            msg = announced.next() => {
                let msg = msg.context("session bus gone")?.context("kdeconnectd signal")?;
                let (at, received_ms) = (Instant::now(), epoch_ms());
                match announced_notification(&conn, &msg, at, received_ms).await {
                    Ok(Some(e)) => {
                        if let Some(e) = matcher.announced(e) {
                            log_shown(&e, at);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => info!("phone notification received, but gone before it was read: {e:#}"),
                }
            }
            msg = bus.next() => {
                let msg = msg.context("session bus monitor ended")?.context("session bus monitor")?;
                if let Some(popup) = answered(&msg, &mut calls)
                    && let Some(e) = matcher.shown(popup)
                {
                    log_shown(&e, Instant::now());
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                calls.retain(|_, p| now.duration_since(p.at) < POPUP_WITHIN);
                for e in matcher.overdue(now) {
                    warn!(
                        id = %e.id,
                        app = %e.app,
                        received_ms = e.received_ms,
                        "phone notification: received but no popup within {} s",
                        POPUP_WITHIN.as_secs()
                    );
                }
            }
        }
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Own connection: after BecomeMonitor it can only listen.
async fn monitor() -> Result<MessageStream> {
    let conn = zbus::Connection::session().await.context("session bus")?;
    let rules = [
        MatchRule::builder()
            .msg_type(Type::MethodCall)
            .interface(SERVER)?
            .member("Notify")?
            .build(),
        MatchRule::builder()
            .msg_type(Type::MethodReturn)
            .sender(SERVER)?
            .build(),
        // No sender: without a notification server the bus itself answers.
        MatchRule::builder().msg_type(Type::Error).build(),
    ];
    let stream = MessageStream::from(&conn);
    zbus::fdo::MonitoringProxy::new(&conn)
        .await
        .context("monitoring proxy")?
        .become_monitor(&rules, 0)
        .await
        .context("BecomeMonitor")?;
    Ok(stream)
}

/// The notification behind a kdeconnectd signal; None: silent, so no popup to wait for.
async fn announced_notification(
    conn: &zbus::Connection,
    signal: &Message,
    at: Instant,
    received_ms: u64,
) -> Result<Option<Expected>> {
    let header = signal.header();
    let sender = header.sender().context("signal without sender")?.to_owned();
    let mut path = header.path().context("signal without path")?.to_string();
    if header.member().is_some_and(|m| m == "notificationPosted") {
        let public_id: String = signal.body().deserialize().context("notificationPosted")?;
        path = format!("{path}/{public_id}");
    }
    let read = async {
        // To the sender's unique name: never D-Bus-activates a kdeconnectd that just went away.
        let n = zbus::proxy::Builder::<Proxy<'static>>::new(conn)
            .destination(sender)?
            .path(path)?
            .interface(NOTIFICATION)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        let key: String = n.get_property("internalId").await?;
        let app: String = n.get_property("appName").await?;
        let title: String = n.get_property("title").await?;
        let silent: bool = n.get_property("silent").await?;
        zbus::Result::Ok((key, app, title, silent))
    };
    let (key, app, title, silent) = tokio::time::timeout(PROPERTY_TIMEOUT, read)
        .await
        .map_err(|_| anyhow!("kdeconnectd doesn't answer"))??;
    let id = trace_id(&key);
    if silent {
        info!(%id, %app, received_ms, "phone notification: received, silent");
        return Ok(None);
    }
    Ok(Some(Expected {
        id,
        app,
        title,
        at,
        received_ms,
    }))
}

type NotifyArgs = (
    String,
    u32,
    String,
    String,
    String,
    Vec<String>,
    HashMap<String, OwnedValue>,
    i32,
);

/// Remembers Notify calls for phone notifications; returns the popup once the server accepted it.
fn answered(msg: &Message, calls: &mut HashMap<(String, u32), Popup>) -> Option<Popup> {
    let header = msg.header();
    match header.message_type() {
        Type::MethodCall => {
            let caller = header.sender()?.to_string();
            let args: NotifyArgs = msg
                .body()
                .deserialize()
                .inspect_err(|e| debug!("Notify call not understood: {e}"))
                .ok()?;
            let (_, _, _, summary, body, _, hints, _) = args;
            if hints.contains_key(PHONE_HINT) {
                let serial = msg.primary_header().serial_num().get();
                let at = Instant::now();
                calls.insert((caller, serial), Popup { summary, body, at });
            }
            None
        }
        kind => {
            let call = (
                header.destination()?.to_string(),
                header.reply_serial()?.get(),
            );
            let popup = calls.remove(&call)?;
            if kind == Type::Error {
                let error = header.error_name().map(|n| n.to_string());
                warn!(error, "notification server refused a phone notification");
                return None;
            }
            Some(popup)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected(id: &str, app: &str, title: &str, at: Instant) -> Expected {
        Expected {
            id: id.into(),
            app: app.into(),
            title: title.into(),
            at,
            received_ms: 0,
        }
    }

    fn popup(summary: &str, body: &str, at: Instant) -> Popup {
        Popup {
            summary: summary.into(),
            body: body.into(),
            at,
        }
    }

    #[test]
    fn same_id_as_the_phone() {
        // Also in the app's NotificationTraceTest.
        assert_eq!(trace_id("0|com.whatsapp|1|abc|10123"), "b3c930b3");
    }

    #[test]
    fn popup_after_or_before_the_signal() {
        let now = Instant::now();
        let mut m = Matcher::default();
        assert!(m.announced(expected("a", "WhatsApp", "Jan", now)).is_none());
        let shown = m.shown(popup("WhatsApp", "Jan: hoi", now));
        assert_eq!(shown.unwrap().id, "a");
        assert!(m.shown(popup("WhatsApp", "Piet: hoi", now)).is_none());
        let shown = m.announced(expected("b", "WhatsApp", "Piet", now));
        assert_eq!(shown.unwrap().id, "b");
        assert!(m.overdue(now + POPUP_WITHIN).is_empty());
    }

    #[test]
    fn another_chats_popup_does_not_count() {
        let now = Instant::now();
        let mut m = Matcher::default();
        m.announced(expected("a", "WhatsApp", "Jan", now));
        assert!(m.shown(popup("WhatsApp", "Piet: hoi", now)).is_none());
        assert!(m.overdue(now + POPUP_WITHIN / 2).is_empty());
        let late = m.overdue(now + POPUP_WITHIN);
        assert_eq!(late.iter().map(|e| &e.id).collect::<Vec<_>>(), ["a"]);
        assert!(m.overdue(now + POPUP_WITHIN * 2).is_empty());
    }

    #[test]
    fn one_popup_covers_one_notification() {
        let now = Instant::now();
        let mut m = Matcher::default();
        m.announced(expected("a", "Gmail", "Jan", now));
        m.announced(expected("a", "Gmail", "Jan", now));
        assert!(m.shown(popup("Gmail", "Jan: 1", now)).is_some());
        assert_eq!(m.overdue(now + POPUP_WITHIN).len(), 1);
    }

    #[test]
    fn every_layout_and_escaped_titles() {
        let now = Instant::now();
        let is = |app: &str, title: &str, summary: &str, body: &str| {
            expected("a", app, title, now).is(&popup(summary, body, now))
        };
        assert!(is("Mail", "A & B <c>", "Mail", "A &amp; B &lt;c&gt;: text"));
        assert!(is("Mail", "Jan", "Jan", "text")); // server with x-kde-display-appname
        assert!(is("Signal", "Signal", "Signal", "text"));
        assert!(is("Mail", "", "Mail", "only text"));
        assert!(!is("Mail", "", "Agenda", "text"));
    }

    #[test]
    fn an_old_popup_does_not_hide_a_lost_one() {
        let now = Instant::now();
        let mut m = Matcher::default();
        m.shown(popup("Gmail", "Jan: 1", now));
        let later = now + POPUP_KEPT;
        m.overdue(later);
        assert!(m.announced(expected("a", "Gmail", "Jan", later)).is_none());
    }

    /// On the real session bus with a fake kdeconnectd and notification server: run by hand on a
    /// machine without either (dbus-broker), or under `dbus-run-session` (dbus-daemon).
    mod bus {
        use super::*;
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        struct FakeNotification;
        #[zbus::interface(name = "org.kde.kdeconnect.device.notifications.notification")]
        impl FakeNotification {
            #[zbus(property, name = "internalId")]
            fn internal_id(&self) -> String {
                "key".into()
            }
            #[zbus(property, name = "appName")]
            fn app_name(&self) -> String {
                "WhatsApp".into()
            }
            #[zbus(property, name = "title")]
            fn title(&self) -> String {
                "Jan secret".into()
            }
            #[zbus(property, name = "silent")]
            fn silent(&self) -> bool {
                false
            }
        }

        struct FakeServer;
        #[zbus::interface(name = "org.freedesktop.Notifications")]
        impl FakeServer {
            #[allow(clippy::too_many_arguments)]
            fn notify(
                &self,
                _app: String,
                _replaces: u32,
                _icon: String,
                _summary: String,
                _body: String,
                _actions: Vec<String>,
                _hints: HashMap<String, OwnedValue>,
                _timeout: i32,
            ) -> u32 {
                7
            }
        }

        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl Write for Log {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        const PATH: &str = "/modules/kdeconnect/devices/x/notifications";

        async fn notify(kde: &zbus::Connection) -> zbus::Result<Message> {
            let hints = HashMap::from([(PHONE_HINT, zbus::zvariant::Value::from("Pixel"))]);
            let actions: Vec<String> = vec![];
            let args = (
                "KDE Connect",
                0u32,
                "",
                "WhatsApp",
                "Jan secret: hi",
                actions,
                hints,
                -1i32,
            );
            kde.call_method(
                Some(SERVER),
                "/org/freedesktop/Notifications",
                Some(SERVER),
                "Notify",
                &args,
            )
            .await
        }

        #[tokio::test]
        #[ignore = "claims org.freedesktop.Notifications on the session bus"]
        async fn real_bus() {
            let log = Log::default();
            let writer = log.clone();
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish(),
            );
            let text = || String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            let count = |what: &str| text().matches(what).count();
            let pause = || tokio::time::sleep(Duration::from_millis(500));

            let kde = zbus::connection::Builder::session()
                .unwrap()
                .serve_at(format!("{PATH}/1"), FakeNotification)
                .unwrap()
                .build()
                .await
                .unwrap();
            tokio::spawn(run());
            pause().await;
            let posted =
                || kde.emit_signal(None::<&str>, PATH, PLUGIN, "notificationPosted", &("1",));

            // No notification server yet: refused.
            posted().await.unwrap();
            assert!(notify(&kde).await.is_err());
            pause().await;
            assert_eq!(count("refused a phone notification"), 1, "{}", text());

            let _server = zbus::connection::Builder::session()
                .unwrap()
                .name(SERVER)
                .unwrap()
                .serve_at("/org/freedesktop/Notifications", FakeServer)
                .unwrap()
                .build()
                .await
                .unwrap();
            tokio::time::sleep(POPUP_WITHIN + TICK).await;
            assert_eq!(count("received but no popup"), 1, "{}", text());

            posted().await.unwrap();
            notify(&kde).await.unwrap();
            pause().await;
            assert_eq!(count("popup shown"), 1, "{}", text());

            // An update, popup first.
            notify(&kde).await.unwrap();
            kde.emit_signal(
                None::<&str>,
                format!("{PATH}/1"),
                NOTIFICATION,
                "ready",
                &(),
            )
            .await
            .unwrap();
            pause().await;
            assert_eq!(count("popup shown"), 2, "{}", text());
            assert!(!text().contains("secret"), "{}", text());
            assert!(text().contains(&trace_id("key")), "{}", text());
            println!("{}", text());
        }
    }
}
