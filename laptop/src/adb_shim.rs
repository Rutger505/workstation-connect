//! Fake `adb` for scrcpy on the Shizuku route (`screen` without wireless debugging).
//!
//! scrcpy runs `$ADB` (a symlink named `adb` → this binary, busybox style; or the hidden
//! `adb-shim` subcommand by hand) for every adb step. Tested against scrcpy 5.0.1 run with
//! `--serial workstation-connect --tunnel-host 127.0.0.1 --tunnel-port P --force-adb-forward`:
//! `start-server`, `devices -l`, `push <jar> /data/local/tmp/scrcpy-server.jar`, `forward …`,
//! `shell CLASSPATH=… app_process / com.genymobile.scrcpy.Server <version> k=v…`, `forward --remove`.
//! Local answers come from `answer` (pure); push + shell go to the `screen` process over the unix
//! socket in `$WSC_SCREEN_SOCK` (JSON line in, JSON lines out), which holds the phone connection.
//! The shim never sees the session key. Anything unknown: exit 1 + warn (fail loud when scrcpy
//! changes its adb usage).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{debug, info, warn};

/// Serial in our fake `devices -l` (scrcpy selects it with `--serial`).
pub const SERIAL: &str = "workstation-connect";
/// Where scrcpy pushes its server; any other target (drag & drop) is refused.
pub const SERVER_REMOTE: &str = "/data/local/tmp/scrcpy-server.jar";
pub const SERVER_CLASS: &str = "com.genymobile.scrcpy.Server";
/// Env var with the `screen` process's shim socket.
pub const SOCK_ENV: &str = "WSC_SCREEN_SOCK";

/// What to do for one adb invocation.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Answered here: print `stdout`, exit `code`.
    Local { stdout: String, code: i32 },
    /// Upload the scrcpy server jar to the phone.
    Push { local: PathBuf },
    /// Start the scrcpy server with these args (after the class name; first = version).
    Shell { server_args: Vec<String> },
    Unsupported { reason: String },
}

fn local(stdout: &str) -> Plan {
    Plan::Local {
        stdout: stdout.to_string(),
        code: 0,
    }
}

fn unsupported(args: &[String]) -> Plan {
    Plan::Unsupported {
        reason: format!(
            "`{}` not supported on the Shizuku route",
            args.join(" ")
        ),
    }
}

pub fn devices_l() -> String {
    format!(
        "List of devices attached\n{SERIAL}    device product:{SERIAL} model:Phone transport_id:1\n\n"
    )
}

/// The pure part: argv (without argv[0]) → plan.
pub fn answer(args: &[String]) -> Plan {
    let mut rest = args;
    // Global options scrcpy uses: only `-s <serial>`.
    while let [opt, serial, tail @ ..] = rest {
        if opt != "-s" {
            break;
        }
        if serial != SERIAL {
            return Plan::Unsupported {
                reason: format!("device '{serial}' not found (only '{SERIAL}')"),
            };
        }
        rest = tail;
    }
    let s: Vec<&str> = rest.iter().map(String::as_str).collect();
    match s.as_slice() {
        ["start-server"] | ["kill-server"] => local(""),
        ["devices"] | ["devices", "-l"] => local(&devices_l()),
        ["push", from, to] if *to == SERVER_REMOTE => Plan::Push {
            local: PathBuf::from(from),
        },
        // The `screen` process's listener on --tunnel-port is the real tunnel.
        ["forward", "--remove", _] | ["forward", "--remove-all"] => local(""),
        ["forward", l, r] if l.starts_with("tcp:") && r.starts_with("localabstract:scrcpy_") => {
            debug!(local = l, remote = r, "adb-shim: forward (no-op)");
            local("")
        }
        ["shell", cmd @ ..] if !cmd.is_empty() => {
            // adb joins shell args with spaces; scrcpy pre-validates them (no metachars).
            let words: Vec<&str> = cmd.iter().flat_map(|a| a.split_whitespace()).collect();
            match words.iter().position(|w| *w == SERVER_CLASS) {
                Some(i)
                    if i + 1 < words.len()
                        && words[..i].contains(&"app_process")
                        && words[..i].iter().any(|w| w.starts_with("CLASSPATH=")) =>
                {
                    Plan::Shell {
                        server_args: words[i + 1..].iter().map(|w| w.to_string()).collect(),
                    }
                }
                _ => unsupported(args),
            }
        }
        _ => unsupported(args),
    }
}

/// Shim → `screen` process.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ShimReq {
    Push { path: PathBuf },
    Shell { args: Vec<String> },
}

/// `screen` process → shim, one JSON object per line.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShimMsg {
    /// Push done / server started.
    Ok,
    /// One server output line.
    Out(String),
    /// Server ended with this code; last message.
    Exit(i32),
    /// Failed; last message.
    Error(String),
}

/// Entry point for argv[0] == `adb` and `adb-shim`. Returns the exit code.
pub async fn main(args: Vec<String>) -> i32 {
    let sock = std::env::var_os(SOCK_ENV).map(PathBuf::from);
    exec(
        &args,
        sock.as_deref(),
        &mut tokio::io::stdout(),
        &mut tokio::io::stderr(),
    )
    .await
}

/// Runs one adb invocation; output to `out`/`err` (scrcpy's inherited stdout/stderr).
pub async fn exec<O, E>(args: &[String], sock: Option<&Path>, out: &mut O, err: &mut E) -> i32
where
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let plan = answer(args);
    debug!(?args, ?plan, "adb-shim");
    let code = match plan {
        Plan::Local { stdout, code } => {
            let _ = out.write_all(stdout.as_bytes()).await;
            code
        }
        Plan::Unsupported { reason } => {
            warn!(?args, "adb-shim: {reason}");
            let _ = err
                .write_all(format!("workstation-connect adb-shim: {reason}\n").as_bytes())
                .await;
            1
        }
        Plan::Push { local } => match remote(sock, ShimReq::Push { path: local.clone() }, out).await
        {
            Ok(_) => {
                info!(jar = %local.display(), "adb-shim: server pushed");
                let _ = out
                    .write_all(format!("{}: 1 file pushed.\n", local.display()).as_bytes())
                    .await;
                0
            }
            Err(e) => fail(err, "push", e).await,
        },
        Plan::Shell { server_args } => {
            match remote(sock, ShimReq::Shell { args: server_args }, out).await {
                Ok(code) => {
                    info!(code, "adb-shim: server ended");
                    code
                }
                Err(e) => fail(err, "shell", e).await,
            }
        }
    };
    let _ = out.flush().await;
    let _ = err.flush().await;
    code
}

async fn fail<E: AsyncWrite + Unpin>(err: &mut E, what: &str, e: anyhow::Error) -> i32 {
    warn!("adb-shim: {what} failed: {e:#}");
    let _ = err
        .write_all(format!("workstation-connect adb-shim: {what} failed: {e:#}\n").as_bytes())
        .await;
    1
}

/// Sends one request; prints OUT lines to `out`. Push: Ok(0) on OK. Shell: OK, then OUT lines
/// until EXIT (its code); the connection dropping without EXIT is an error.
async fn remote<O: AsyncWrite + Unpin>(sock: Option<&Path>, req: ShimReq, out: &mut O) -> Result<i32> {
    let Some(sock) = sock else {
        bail!("{SOCK_ENV} not set: only `workstation-connect screen` runs this shim");
    };
    let shell = matches!(req, ShimReq::Shell { .. });
    let s = UnixStream::connect(sock)
        .await
        .with_context(|| format!("connecting to the screen process ({})", sock.display()))?;
    let (r, mut w) = s.into_split();
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    w.write_all(line.as_bytes()).await.context("sending request")?;
    let mut lines = BufReader::new(r).lines();
    let mut started = false;
    while let Some(l) = lines.next_line().await.context("reading reply")? {
        match serde_json::from_str::<ShimMsg>(&l).context("bad reply")? {
            ShimMsg::Ok if !shell => return Ok(0),
            ShimMsg::Ok => {
                debug!("adb-shim: server started");
                started = true;
            }
            ShimMsg::Out(o) => {
                out.write_all(o.as_bytes()).await?;
                out.write_all(b"\n").await?;
                out.flush().await?;
            }
            ShimMsg::Exit(code) => return Ok(code),
            ShimMsg::Error(e) => bail!("{e}"),
        }
    }
    if started {
        bail!("screen session ended without an exit code")
    }
    bail!("screen process closed the connection")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn local_commands() {
        assert_eq!(answer(&a("start-server")), local(""));
        assert_eq!(answer(&a("kill-server")), local(""));
        let Plan::Local { stdout, code: 0 } = answer(&a("devices -l")) else {
            panic!()
        };
        assert!(stdout.starts_with("List of devices attached\n"));
        assert!(stdout.contains("workstation-connect    device product:"));
        assert_eq!(
            answer(&a(
                "-s workstation-connect forward tcp:27183 localabstract:scrcpy_1a2b3c4d"
            )),
            local("")
        );
        assert_eq!(
            answer(&a("-s workstation-connect forward --remove tcp:27183")),
            local("")
        );
    }

    #[test]
    fn push_only_the_server() {
        assert_eq!(
            answer(&a(
                "-s workstation-connect push /usr/share/scrcpy/scrcpy-server /data/local/tmp/scrcpy-server.jar"
            )),
            Plan::Push {
                local: "/usr/share/scrcpy/scrcpy-server".into()
            }
        );
        assert!(matches!(
            answer(&a("-s workstation-connect push /home/x/a.png /sdcard/Download/")),
            Plan::Unsupported { .. }
        ));
        assert!(matches!(
            answer(&a("-s workstation-connect install -r x.apk")),
            Plan::Unsupported { .. }
        ));
    }

    #[test]
    fn shell_starts_server() {
        let want = Plan::Shell {
            server_args: a("5.0.1 scid=1a2b3c4d log_level=info tunnel_forward=true stay_awake=true"),
        };
        // scrcpy: separate argv items
        assert_eq!(
            answer(&a(
                "-s workstation-connect shell CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / \
                 com.genymobile.scrcpy.Server 5.0.1 scid=1a2b3c4d log_level=info tunnel_forward=true stay_awake=true"
            )),
            want
        );
        // one joined string works too
        let joined = vec![
            "shell".to_string(),
            "CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server \
             5.0.1 scid=1a2b3c4d log_level=info tunnel_forward=true stay_awake=true"
                .to_string(),
        ];
        assert_eq!(answer(&joined), want);
    }

    #[test]
    fn rest_refused() {
        for cmd in [
            "-s workstation-connect shell getprop ro.product.model",
            "-s workstation-connect shell ip route",
            "-s workstation-connect reverse localabstract:scrcpy_1 tcp:27183",
            "-s workstation-connect tcpip 5555",
            "connect 1.2.3.4:5555",
            "disconnect 1.2.3.4:5555",
            "-s other devices",
            "version",
            "-s workstation-connect shell",
        ] {
            assert!(
                matches!(answer(&a(cmd)), Plan::Unsupported { .. }),
                "{cmd}"
            );
        }
    }

    #[tokio::test]
    async fn unsupported_exits_1_with_reason() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = exec(&a("reverse x y"), None, &mut out, &mut err).await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(String::from_utf8(err).unwrap().contains("not supported"));
    }

    #[tokio::test]
    async fn push_without_screen_process_fails() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = exec(
            &a("-s workstation-connect push /x /data/local/tmp/scrcpy-server.jar"),
            None,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 1);
        assert!(String::from_utf8(err).unwrap().contains(SOCK_ENV));
    }
}
