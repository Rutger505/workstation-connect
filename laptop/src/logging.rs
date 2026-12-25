//! tracing setup. Daemon: stdout → journal; CLI: stderr; actions: journal (CLI_IDENTIFIER) +
//! stderr on a terminal. Under systemd (JOURNAL_STREAM set) every line gets a `<N>` syslog
//! priority prefix, so `journalctl -p warning` works.
//! Filter: RUST_LOG, else config `log_level` (daemon, action journal), else the default (daemon and
//! action journal `info`, CLI `warn`, CLI under systemd e.g. the update unit `info`).

use std::io::IsTerminal;
use tracing::{Level, error, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::fmt::{self, FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Daemon,
    Cli,
    /// One-shot phone action (menu, clip, send, browse, screen): also logs to the journal.
    Action,
}

const LEVELS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "off"];

/// Bare level ("debug") → only our crate at that level; anything else is EnvFilter syntax as-is.
pub fn expand(level: &str) -> String {
    let l = level.trim();
    if LEVELS.contains(&l.to_ascii_lowercase().as_str()) {
        format!("workstation_connect={}", l.to_ascii_lowercase())
    } else {
        l.to_string()
    }
}

/// (directives, where they came from): RUST_LOG > config `log_level` > `default`.
pub fn directives(
    env: Option<&str>,
    config: Option<&str>,
    default: &str,
) -> (String, &'static str) {
    match (
        env.filter(|s| !s.trim().is_empty()),
        config.filter(|s| !s.trim().is_empty()),
    ) {
        (Some(e), _) => (e.trim().to_string(), "RUST_LOG"),
        (None, Some(c)) => (expand(c), "config log_level"),
        (None, None) => (default.to_string(), "default"),
    }
}

fn priority(level: Level) -> u8 {
    match level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        _ => 7,
    }
}

/// Wraps a formatter with the sd-daemon `<N>` priority prefix when writing to the journal.
struct Priority<F> {
    inner: F,
    journal: bool,
}

impl<S, N, F> FormatEvent<S, N> for Priority<F>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        if self.journal {
            write!(writer, "<{}>", priority(*event.metadata().level()))?;
        }
        self.inner.format_event(ctx, writer, event)
    }
}

/// Identifier of CLI action lines in the journal (`journalctl --user -t workstation-connect-cli`);
/// the log upload reads them too.
pub const CLI_IDENTIFIER: &str = "workstation-connect-cli";

const JOURNAL_STDOUT: &str = "/run/systemd/journal/stdout";

/// A journald stream like a unit's stdout (sd_journal_stream_fd(3) protocol): `<N>` level prefixes
/// on, default priority info.
fn journal_stream(identifier: &str) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::io::Write;
    let s = std::os::unix::net::UnixStream::connect(JOURNAL_STDOUT)?;
    s.shutdown(std::net::Shutdown::Read)?;
    // A stuck journald must not hang the action.
    s.set_write_timeout(Some(std::time::Duration::from_secs(1)))?;
    (&s).write_all(format!("{identifier}\n\n6\n1\n0\n0\n0\n").as_bytes())?;
    Ok(s)
}

/// EnvFilter from (directives, source), falling back to `default`: (filter, description, problem).
fn build_filter(
    (wanted, source): (String, &'static str),
    default: &str,
) -> (EnvFilter, String, Option<String>) {
    match EnvFilter::try_new(&wanted) {
        Ok(f) => (f, format!("{wanted} ({source})"), None),
        Err(e) => (
            EnvFilter::new(default),
            format!("{default} (default)"),
            Some(format!("{source} {wanted:?}: {e}")),
        ),
    }
}

/// Installs the global subscriber and a panic hook that logs through it. Returns the active
/// filter (daemon: stdout; action: the journal one).
///
/// Action (menu, clip, send, browse, screen: started from waybar, binds, menus, so stderr goes
/// nowhere): also into the journal as CLI_IDENTIFIER at `info` (RUST_LOG, config `log_level`);
/// stderr only on a terminal (or when journald is unreachable), at the CLI default.
pub fn init(kind: Kind, config_level: Option<&str>) -> String {
    let env = std::env::var("RUST_LOG").ok();
    let mut problems = Vec::new();
    let journal = match kind {
        Kind::Action => match journal_stream(CLI_IDENTIFIER) {
            Ok(s) => Some(std::sync::Arc::new(s)),
            Err(e) => {
                problems.push(format!(
                    "journal ({JOURNAL_STDOUT}) unreachable, stderr only: {e}"
                ));
                None
            }
        },
        _ => None,
    };
    let stdio_terminal = match kind {
        Kind::Daemon => std::io::stdout().is_terminal(),
        Kind::Cli | Kind::Action => std::io::stderr().is_terminal(),
    };
    let stdio_journal = std::env::var_os("JOURNAL_STREAM").is_some() && !stdio_terminal;
    let stdio_default = match kind {
        Kind::Cli | Kind::Action if !stdio_journal => "workstation_connect=warn",
        _ => "workstation_connect=info",
    };
    let stdio_config = config_level.filter(|_| kind == Kind::Daemon);
    let want_stdio = kind != Kind::Action || stdio_terminal || journal.is_none();
    let mut active = String::new();
    let stdio = want_stdio.then(|| {
        let (filter, desc, bad) = build_filter(
            directives(env.as_deref(), stdio_config, stdio_default),
            stdio_default,
        );
        problems.extend(bad);
        active = desc;
        let writer = match kind {
            Kind::Daemon => BoxMakeWriter::new(std::io::stdout),
            Kind::Cli | Kind::Action => BoxMakeWriter::new(std::io::stderr),
        };
        fmt::layer()
            .with_writer(writer)
            .with_ansi(stdio_terminal)
            .event_format(Priority {
                // journald adds timestamps; the CLI doesn't need them
                inner: fmt::format().without_time(),
                journal: stdio_journal,
            })
            .with_filter(filter)
    });
    let journal = journal.map(|stream| {
        let default = "workstation_connect=info";
        let (filter, desc, bad) =
            build_filter(directives(env.as_deref(), config_level, default), default);
        problems.extend(bad);
        active = desc;
        fmt::layer()
            .with_writer(stream)
            .with_ansi(false)
            .event_format(Priority {
                inner: fmt::format().without_time(),
                journal: true,
            })
            .with_filter(filter)
    });
    tracing_subscriber::registry()
        .with(stdio)
        .with(journal)
        // Own level filter: unfiltered, it would enable every trace/debug callsite of every crate.
        .with((kind == Kind::Daemon).then(|| {
            crate::logs::WarnTrigger.with_filter(tracing_subscriber::filter::LevelFilter::WARN)
        }))
        .init();
    for p in problems {
        warn!("logging: {p}");
    }
    std::panic::set_hook(Box::new(|info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(non-string payload)".into());
        let location = info.location().map(|l| l.to_string()).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        let bt = std::backtrace::Backtrace::capture();
        if bt.status() == std::backtrace::BacktraceStatus::Captured {
            error!(%location, %thread, "panic: {msg}\n{bt}");
        } else {
            error!(%location, %thread, "panic: {msg}");
        }
    }));
    active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_filter_source() {
        assert_eq!(
            directives(
                Some("workstation_connect=trace"),
                Some("debug"),
                "workstation_connect=info"
            ),
            ("workstation_connect=trace".into(), "RUST_LOG")
        );
        assert_eq!(
            directives(Some(" "), Some("DEBUG"), "workstation_connect=info"),
            ("workstation_connect=debug".into(), "config log_level")
        );
        assert_eq!(
            directives(
                None,
                Some("workstation_connect=debug,zbus=info"),
                "workstation_connect=info"
            ),
            (
                "workstation_connect=debug,zbus=info".into(),
                "config log_level"
            )
        );
        assert_eq!(
            directives(None, None, "workstation_connect=info"),
            ("workstation_connect=info".into(), "default")
        );
    }

    #[test]
    fn priorities() {
        assert_eq!(priority(Level::ERROR), 3);
        assert_eq!(priority(Level::WARN), 4);
        assert_eq!(priority(Level::INFO), 6);
        assert_eq!(priority(Level::TRACE), 7);
    }
}
