//! Shizuku route of `screen` (README "Screen session wire format"): asks the daemon for a screen
//! session (protocol cmd 7), connects to the phone's Shizuku helper and relays scrcpy over it.
//!
//! scrcpy runs with `ADB` = an `adb` symlink to this binary (`adb_shim.rs`) and
//! `--tunnel-host 127.0.0.1 --tunnel-port P`: the shim sends push + server start through our unix
//! socket over the one control connection; every socket scrcpy opens on 127.0.0.1:P becomes one
//! encrypted stream connection (index 0, 1, 2 in accept order). The session key stays in this
//! process: never logged, never handed to the shim.

use crate::adb_shim::{SOCK_ENV, ShimMsg, ShimReq};
use crate::screenwire::{self, Conn, KEY_LEN, Kind, MAX_DATA, MAX_PLAIN, rec};
use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Daemon round trip incl. the phone's screen reply over Bluetooth.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// TCP connect + handshake of the control connection, per address.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(4);
/// Stream handshake: the phone retries the scrcpy socket for up to 10 s before its OK.
const STREAM_TIMEOUT: Duration = Duration::from_secs(15);

type TcpConn = Conn<OwnedReadHalf, OwnedWriteHalf>;

/// The daemon's `screen_session` answer.
pub struct SessionInfo {
    pub session: u32,
    pub port: u16,
    key: [u8; KEY_LEN],
    pub addrs: Vec<Ipv4Addr>,
    pub tailscale: Option<Ipv4Addr>,
}

impl std::fmt::Debug for SessionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInfo")
            .field("session", &format_args!("{:08x}", self.session))
            .field("port", &self.port)
            .field("key", &"<secret>")
            .field("addrs", &self.addrs)
            .field("tailscale", &self.tailscale)
            .finish()
    }
}

impl SessionInfo {
    #[cfg(test)]
    pub fn new(session: u32, port: u16, key: [u8; KEY_LEN], addrs: Vec<Ipv4Addr>) -> Self {
        SessionInfo {
            session,
            port,
            key,
            addrs,
            tailscale: None,
        }
    }

    /// Parses the daemon's answer; `{"error": …}` becomes that error.
    pub fn parse(answer: &str) -> Result<Self> {
        let v: serde_json::Value =
            serde_json::from_str(answer).context("daemon answer isn't JSON")?;
        if let Some(e) = v["error"].as_str() {
            bail!("{e}");
        }
        let session = v["session"]
            .as_str()
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .ok_or_else(|| anyhow!("daemon answer without a session id"))?;
        let port = v["port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p != 0)
            .ok_or_else(|| anyhow!("daemon answer without a port"))?;
        let mut key = [0; KEY_LEN];
        v["key"]
            .as_str()
            .and_then(|k| hex::decode_to_slice(k, &mut key).ok())
            .ok_or_else(|| anyhow!("daemon answer without a valid key"))?;
        let addrs = v["addrs"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str()?.parse().ok()).collect())
            .unwrap_or_default();
        let tailscale = v["tailscale"].as_str().and_then(|s| s.parse().ok());
        Ok(SessionInfo {
            session,
            port,
            key,
            addrs,
            tailscale,
        })
    }

    /// Every address to try: the phone's own, then its Tailscale IP (deduplicated).
    pub fn targets(&self) -> Vec<SocketAddr> {
        let mut out: Vec<SocketAddr> = Vec::new();
        for ip in self.addrs.iter().chain(self.tailscale.iter()) {
            let a = SocketAddr::from((*ip, self.port));
            if !out.contains(&a) {
                out.push(a);
            }
        }
        out
    }
}

/// Asks the daemon (→ phone over Bluetooth) for a fresh screen session.
pub async fn request() -> Result<SessionInfo> {
    let t = Instant::now();
    let answer = tokio::time::timeout(
        REQUEST_TIMEOUT,
        crate::ctl::request(r#"{"cmd":"screen_session"}"#),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "no screen session from the phone within {} s",
            REQUEST_TIMEOUT.as_secs()
        )
    })??;
    let info = SessionInfo::parse(&answer)?;
    info!(
        session = format_args!("{:08x}", info.session),
        port = info.port,
        addrs = ?info.addrs,
        tailscale = ?info.tailscale,
        elapsed_ms = t.elapsed().as_millis() as u64,
        "screen: phone opened a screen session"
    );
    Ok(info)
}

async fn dial(addr: SocketAddr, key: &[u8; KEY_LEN], session: u32, kind: Kind) -> Result<TcpConn> {
    let s = TcpStream::connect(addr).await.context("connect")?;
    if let Err(e) = s.set_nodelay(true) {
        debug!(%addr, "screen: TCP_NODELAY: {e}");
    }
    let (r, w) = s.into_split();
    screenwire::client_handshake(r, w, key, session, kind).await
}

/// Control connection: all targets in parallel, first completed handshake wins (the losers are
/// closed before START).
async fn connect_control(info: &SessionInfo) -> Result<(SocketAddr, TcpConn)> {
    let targets = info.targets();
    if targets.is_empty() {
        bail!("phone reported no address for the screen session");
    }
    let t = Instant::now();
    let mut tries: FuturesUnordered<_> = targets
        .iter()
        .map(|&addr| async move {
            let r = tokio::time::timeout(
                CONTROL_TIMEOUT,
                dial(addr, &info.key, info.session, Kind::Control),
            )
            .await
            .unwrap_or_else(|_| Err(anyhow!("no answer in {} s", CONTROL_TIMEOUT.as_secs())));
            (addr, r)
        })
        .collect();
    let mut failed = Vec::new();
    while let Some((addr, r)) = tries.next().await {
        match r {
            Ok(c) => {
                info!(
                    %addr,
                    elapsed_ms = t.elapsed().as_millis() as u64,
                    "screen: connected to the phone's Shizuku helper"
                );
                return Ok((addr, c));
            }
            Err(e) => {
                debug!(%addr, "screen: helper not reachable there: {e:#}");
                failed.push(format!("{addr}: {e:#}"));
            }
        }
    }
    warn!(?failed, "screen: phone's Shizuku helper unreachable");
    bail!(
        "phone unreachable for the screen session (tried {})",
        failed.join("; ")
    )
}

/// Private dir for the `adb` symlink + the shim socket; removed on drop.
struct RuntimeDir(PathBuf);

impl RuntimeDir {
    fn create() -> Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = base.join(format!(
            "workstation-connect-screen-{}-{n}",
            std::process::id()
        ));
        if dir.exists() {
            debug!(dir = %dir.display(), "screen: removing a stale runtime dir");
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("removing stale {}", dir.display()))?;
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        Ok(RuntimeDir(dir))
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            warn!(dir = %self.0.display(), "screen: removing the runtime dir: {e}");
        }
    }
}

/// A live relay: run scrcpy with `scrcpy_args()` + `env()`. Dropping it stops everything.
pub struct Relay {
    _dir: RuntimeDir,
    pub port: u16,
    pub adb: PathBuf,
    pub sock: PathBuf,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Relay {
    /// Connects the control connection, then opens the local tunnel listener + shim socket.
    pub async fn start(info: SessionInfo) -> Result<Self> {
        let (addr, ctrl) = connect_control(&info).await?;
        let exe = std::env::current_exe().context("own executable path")?;
        Self::start_with(info, addr, ctrl, &exe).await
    }

    async fn start_with(
        info: SessionInfo,
        addr: SocketAddr,
        ctrl: TcpConn,
        exe: &Path,
    ) -> Result<Self> {
        let dir = RuntimeDir::create()?;
        let adb = dir.0.join("adb");
        std::os::unix::fs::symlink(exe, &adb)
            .with_context(|| format!("linking {} → {}", adb.display(), exe.display()))?;
        let sock = dir.0.join("shim.sock");
        let shim = UnixListener::bind(&sock)
            .with_context(|| format!("listening on {}", sock.display()))?;
        std::fs::set_permissions(&sock, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .context("shim socket permissions")?;
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context("local tunnel listener")?;
        let port = tcp.local_addr()?.port();
        info!(port, phone = %addr, "screen: relay ready");
        let key = Arc::new(info.key);
        let tasks = vec![
            tokio::spawn(control_loop(ctrl, shim)),
            tokio::spawn(stream_loop(tcp, addr, key, info.session)),
        ];
        Ok(Relay {
            _dir: dir,
            port,
            adb,
            sock,
            tasks,
        })
    }

    /// scrcpy's options for this route (besides the shared ones like `--stay-awake`).
    pub fn scrcpy_args(&self) -> Vec<String> {
        vec![
            "--serial".into(),
            crate::adb_shim::SERIAL.into(),
            "--tunnel-host".into(),
            "127.0.0.1".into(),
            "--tunnel-port".into(),
            self.port.to_string(),
            "--force-adb-forward".into(),
        ]
    }

    pub fn env(&self) -> Vec<(&'static str, OsString)> {
        vec![
            ("ADB", self.adb.clone().into_os_string()),
            (SOCK_ENV, self.sock.clone().into_os_string()),
        ]
    }
}

/// Serves shim requests one at a time over the control connection until the session ends.
async fn control_loop(ctrl: TcpConn, shim: UnixListener) {
    let Conn { mut rx, mut tx } = ctrl;
    loop {
        let s = match shim.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                warn!("screen: shim socket accept: {e}");
                return;
            }
        };
        match serve_shim(s, &mut rx, &mut tx).await {
            Ok(true) => {
                info!("screen: session ended");
                return;
            }
            Ok(false) => {}
            Err(e) => {
                warn!("screen: control connection: {e:#}");
                return;
            }
        }
    }
}

async fn reply(w: &mut tokio::net::unix::OwnedWriteHalf, m: &ShimMsg) -> Result<()> {
    let mut line = serde_json::to_string(m)?;
    line.push('\n');
    w.write_all(line.as_bytes()).await.context("replying to the shim")
}

/// One shim request. Ok(true) = session over (EXIT, STOP, phone gone).
async fn serve_shim(
    s: UnixStream,
    rx: &mut screenwire::RecordReader<OwnedReadHalf>,
    tx: &mut screenwire::RecordWriter<OwnedWriteHalf>,
) -> Result<bool> {
    let (r, mut w) = s.into_split();
    let mut lines = BufReader::new(r).lines();
    let Some(line) = lines.next_line().await.context("reading shim request")? else {
        debug!("screen: shim closed without a request");
        return Ok(false);
    };
    let req: ShimReq = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => {
            warn!("screen: bad shim request: {e}");
            reply(&mut w, &ShimMsg::Error(format!("bad request: {e}"))).await?;
            return Ok(false);
        }
    };
    match req {
        ShimReq::Push { path } => {
            let jar = match read_jar(&path).await {
                Ok(j) => j,
                Err(e) => {
                    warn!("screen: push: {e:#}");
                    reply(&mut w, &ShimMsg::Error(format!("{e:#}"))).await?;
                    return Ok(false);
                }
            };
            let t = Instant::now();
            tx.send(rec::PUSH, &jar).await.context("sending PUSH")?;
            match answer(rx).await? {
                Ok(()) => {
                    info!(
                        bytes = jar.len(),
                        elapsed_ms = t.elapsed().as_millis() as u64,
                        "screen: server pushed"
                    );
                    reply(&mut w, &ShimMsg::Ok).await?;
                    Ok(false)
                }
                Err(why) => {
                    warn!("screen: phone refused the push: {why}");
                    reply(&mut w, &ShimMsg::Error(format!("phone: {why}"))).await?;
                    Ok(false)
                }
            }
        }
        ShimReq::Shell { args } => {
            debug!(?args, "screen: starting the scrcpy server");
            tx.send(rec::START, args.join("\0").as_bytes())
                .await
                .context("sending START")?;
            if let Err(why) = answer(rx).await? {
                warn!("screen: phone refused to start the server: {why}");
                reply(&mut w, &ShimMsg::Error(format!("phone: {why}"))).await?;
                return Ok(false);
            }
            info!("screen: scrcpy server started on the phone");
            reply(&mut w, &ShimMsg::Ok).await?;
            run_server(rx, tx, &mut lines, &mut w).await
        }
    }
}

async fn read_jar(path: &Path) -> Result<Vec<u8>> {
    let jar = tokio::fs::read(path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    if jar.len() > MAX_PLAIN - 1 {
        bail!("{} is {} bytes, more than 4 MiB", path.display(), jar.len());
    }
    Ok(jar)
}

/// OK → Ok(Ok), ERR → Ok(Err(reason)); EOF or other records = error.
async fn answer(
    rx: &mut screenwire::RecordReader<OwnedReadHalf>,
) -> Result<std::result::Result<(), String>> {
    loop {
        match rx.recv().await? {
            Some((rec::OK, _)) => return Ok(Ok(())),
            Some((rec::ERR, why)) => return Ok(Err(String::from_utf8_lossy(&why).into_owned())),
            Some((rec::OUT, _)) => debug!("screen: server output before START's answer: dropped"),
            Some((ty, _)) => bail!("unexpected record {ty} from the phone"),
            None => bail!("phone closed the screen session"),
        }
    }
}

/// Server running: OUT → shim, EXIT ends; the shim going away (scrcpy quit) = STOP.
async fn run_server(
    rx: &mut screenwire::RecordReader<OwnedReadHalf>,
    tx: &mut screenwire::RecordWriter<OwnedWriteHalf>,
    lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    w: &mut tokio::net::unix::OwnedWriteHalf,
) -> Result<bool> {
    let mut shim_gone = false;
    loop {
        tokio::select! {
            r = rx.recv() => match r? {
                Some((rec::OUT, line)) => {
                    let line = String::from_utf8_lossy(&line).into_owned();
                    debug!("scrcpy server: {line}");
                    if !shim_gone && reply(w, &ShimMsg::Out(line)).await.is_err() {
                        debug!("screen: shim gone while the server runs");
                        shim_gone = true;
                    }
                }
                Some((rec::EXIT, code)) => {
                    let code = <[u8; 4]>::try_from(code.as_slice())
                        .map(i32::from_be_bytes)
                        .unwrap_or_else(|_| {
                            warn!(len = code.len(), "screen: malformed EXIT");
                            1
                        });
                    info!(code, "screen: scrcpy server exited");
                    let _ = reply(w, &ShimMsg::Exit(code)).await;
                    return Ok(true);
                }
                Some((ty, _)) => warn!(ty, "screen: unexpected record while the server runs"),
                None => {
                    warn!("screen: phone closed the session without an exit code");
                    let _ = reply(w, &ShimMsg::Error("phone closed the screen session".into())).await;
                    return Ok(true);
                }
            },
            l = lines.next_line(), if !shim_gone => match l {
                Ok(Some(_)) => debug!("screen: extra shim input ignored"),
                Ok(None) | Err(_) => shim_gone = true,
            },
        }
        if shim_gone {
            info!("screen: scrcpy's adb shell ended: stopping the server");
            tx.send(rec::STOP, &[]).await.context("sending STOP")?;
            return Ok(true);
        }
    }
}

/// Every socket scrcpy opens on the tunnel port → one stream connection, strictly in order.
async fn stream_loop(tcp: TcpListener, addr: SocketAddr, key: Arc<[u8; KEY_LEN]>, session: u32) {
    let mut index: u8 = 0;
    loop {
        let local = match tcp.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                warn!("screen: tunnel accept: {e}");
                return;
            }
        };
        let t = Instant::now();
        let conn = tokio::time::timeout(
            STREAM_TIMEOUT,
            dial(addr, &key, session, Kind::Stream(index)),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow!("no OK in {} s", STREAM_TIMEOUT.as_secs())));
        match conn {
            Ok(c) => {
                info!(
                    index,
                    elapsed_ms = t.elapsed().as_millis() as u64,
                    "screen: stream open"
                );
                if let Err(e) = local.set_nodelay(true) {
                    debug!("screen: local TCP_NODELAY: {e}");
                }
                tokio::spawn(pump(local, c, index));
                index = index.wrapping_add(1);
            }
            // scrcpy retries the first socket; drop this one so it sees the failure.
            Err(e) => warn!(index, "screen: stream connection failed: {e:#}"),
        }
    }
}

/// Bytes both ways until both directions hit EOF (TCP close = EOF); an error closes both.
async fn pump(local: TcpStream, conn: TcpConn, index: u8) {
    let (mut lr, mut lw) = local.into_split();
    let Conn { mut rx, mut tx } = conn;
    let (mut up_bytes, mut down_bytes) = (0u64, 0u64);
    let up = async {
        let mut buf = vec![0; MAX_DATA];
        loop {
            let n = lr.read(&mut buf).await.context("reading from scrcpy")?;
            if n == 0 {
                tx.shutdown().await?;
                return anyhow::Ok(());
            }
            tx.send(rec::DATA, &buf[..n]).await?;
            up_bytes += n as u64;
        }
    };
    let down = async {
        loop {
            match rx.recv().await? {
                Some((rec::DATA, b)) => {
                    lw.write_all(&b).await.context("writing to scrcpy")?;
                    down_bytes += b.len() as u64;
                }
                Some((rec::ERR, why)) => bail!("phone: {}", String::from_utf8_lossy(&why)),
                Some((ty, _)) => bail!("unexpected record {ty} on a stream"),
                None => {
                    lw.shutdown().await.context("closing to scrcpy")?;
                    return anyhow::Ok(());
                }
            }
        }
    };
    let res = tokio::try_join!(up, down);
    match res {
        Ok(_) => info!(index, up_bytes, down_bytes, "screen: stream closed"),
        Err(e) => warn!(index, up_bytes, down_bytes, "screen: stream ended: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb_shim;
    use std::sync::Arc;
    use tokio::sync::{Notify, mpsc};

    const KEY: [u8; KEY_LEN] = [7; KEY_LEN];
    const SESSION: u32 = 0x0102_0304;

    #[test]
    fn parses_answer() {
        let key = "00".repeat(31) + "ff";
        let a = format!(
            r#"{{"session":"0a0b0c0d","port":40123,"key":"{key}","addrs":["192.168.1.5","10.0.0.2"],"tailscale":"100.101.102.103"}}"#
        );
        let i = SessionInfo::parse(&a).unwrap();
        assert_eq!(i.session, 0x0a0b_0c0d);
        assert_eq!(i.port, 40123);
        assert_eq!(i.key[31], 0xff);
        assert_eq!(i.addrs.len(), 2);
        assert_eq!(i.targets().len(), 3);
        let dbg = format!("{i:?}");
        assert!(!dbg.contains(&key), "{dbg}");
        assert!(dbg.contains("<secret>"));
        // Tailscale IP equal to a phone address: tried once
        let a = format!(
            r#"{{"session":"0a0b0c0d","port":1,"key":"{key}","addrs":["100.1.2.3"],"tailscale":"100.1.2.3"}}"#
        );
        assert_eq!(SessionInfo::parse(&a).unwrap().targets().len(), 1);
        let e = SessionInfo::parse(r#"{"error":"phone app v7 predates screen sessions (v8): update the app"}"#)
            .unwrap_err();
        assert!(e.to_string().contains("predates"));
        assert!(SessionInfo::parse(r#"{"session":"01","port":5,"key":"00"}"#).is_err());
    }

    /// Fake Shizuku helper: control (PUSH/START/OUT/EXIT/STOP) + echoing streams.
    async fn fake_phone(l: TcpListener, events: mpsc::UnboundedSender<String>, exit: Arc<Notify>) {
        fake_phone_with(l, events, exit, false).await
    }

    /// `dummy`: stream 0 starts with the byte scrcpy's forward tunnel waits for.
    async fn fake_phone_with(
        l: TcpListener,
        events: mpsc::UnboundedSender<String>,
        exit: Arc<Notify>,
        dummy: bool,
    ) {
        loop {
            let (s, _) = l.accept().await.unwrap();
            let (events, exit) = (events.clone(), exit.clone());
            tokio::spawn(async move {
                let (r, w) = s.into_split();
                let Ok((hello, Conn { mut rx, mut tx })) =
                    screenwire::server_handshake(r, w, &KEY, SESSION).await
                else {
                    return;
                };
                tx.send(rec::OK, &[]).await.unwrap();
                match hello.kind {
                    Kind::Control => loop {
                        let next = tokio::select! {
                            r = rx.recv() => r.unwrap(),
                            _ = exit.notified() => {
                                tx.send(rec::EXIT, &7i32.to_be_bytes()).await.unwrap();
                                return;
                            }
                        };
                        match next {
                            Some((rec::PUSH, jar)) => {
                                events.send(format!("push {}", jar.len())).unwrap();
                                tx.send(rec::OK, &[]).await.unwrap();
                            }
                            Some((rec::START, args)) => {
                                events
                                    .send(format!("start {}", String::from_utf8(args).unwrap()))
                                    .unwrap();
                                tx.send(rec::OK, &[]).await.unwrap();
                                tx.send(rec::OUT, b"[server] INFO: Device: fake").await.unwrap();
                            }
                            Some((rec::STOP, _)) | None => {
                                events.send("stop".into()).unwrap();
                                return;
                            }
                            Some((ty, _)) => panic!("record {ty}"),
                        }
                    },
                    Kind::Stream(i) => {
                        events.send(format!("stream {i}")).unwrap();
                        if dummy && i == 0 {
                            tx.send(rec::DATA, &[0]).await.unwrap();
                        }
                        while let Some((ty, b)) = rx.recv().await.unwrap() {
                            assert_eq!(ty, rec::DATA);
                            assert!(b.len() <= MAX_DATA);
                            tx.send(rec::DATA, &b).await.unwrap();
                        }
                        tx.shutdown().await.unwrap();
                    }
                }
            });
        }
    }

    fn args(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    async fn echo(port: u16, data: &[u8]) -> Vec<u8> {
        let s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let (mut r, mut w) = s.into_split();
        let data = data.to_vec();
        let writer = tokio::spawn(async move {
            w.write_all(&data).await.unwrap();
            w.shutdown().await.unwrap();
        });
        let mut back = Vec::new();
        r.read_to_end(&mut back).await.unwrap();
        writer.await.unwrap();
        back
    }

    #[tokio::test]
    async fn shim_and_streams_end_to_end() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (etx, mut ev) = mpsc::unbounded_channel();
        let exit = Arc::new(Notify::new());
        tokio::spawn(fake_phone(l, etx, exit.clone()));
        // 127.0.0.2: nothing listens there (refused), raced against the working address
        let info = SessionInfo::new(
            SESSION,
            port,
            KEY,
            vec![Ipv4Addr::new(127, 0, 0, 2), Ipv4Addr::LOCALHOST],
        );
        let relay = Relay::start(info).await.unwrap();
        assert!(relay.adb.is_symlink());
        let env = relay.env();
        assert_eq!(env[1].0, adb_shim::SOCK_ENV);
        assert!(relay.scrcpy_args().contains(&relay.port.to_string()));

        let jar = std::env::temp_dir().join(format!("wsc-test-jar-{}", std::process::id()));
        std::fs::write(&jar, vec![0x50; 70_000]).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let push = format!(
            "-s workstation-connect push {} /data/local/tmp/scrcpy-server.jar",
            jar.display()
        );
        let code = adb_shim::exec(&args(&push), Some(&relay.sock), &mut out, &mut err).await;
        std::fs::remove_file(&jar).unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(String::from_utf8(out).unwrap().contains("1 file pushed"));
        assert_eq!(ev.recv().await.unwrap(), "push 70000");

        let sock = relay.sock.clone();
        let shell = tokio::spawn(async move {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = adb_shim::exec(
                &args(
                    "-s workstation-connect shell CLASSPATH=/data/local/tmp/scrcpy-server.jar \
                     app_process / com.genymobile.scrcpy.Server 5.0.1 scid=12345678 tunnel_forward=true",
                ),
                Some(&sock),
                &mut out,
                &mut err,
            )
            .await;
            (code, String::from_utf8(out).unwrap())
        });
        assert_eq!(
            ev.recv().await.unwrap(),
            "start 5.0.1\0scid=12345678\0tunnel_forward=true"
        );

        // video: more than one DATA record each way
        let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        assert_eq!(echo(relay.port, &big).await, big);
        assert_eq!(ev.recv().await.unwrap(), "stream 0");
        assert_eq!(echo(relay.port, b"audio").await, b"audio");
        assert_eq!(ev.recv().await.unwrap(), "stream 1");

        exit.notify_one();
        let (code, out) = shell.await.unwrap();
        assert_eq!(code, 7);
        assert!(out.contains("[server] INFO: Device: fake\n"), "{out}");
        let dir = relay.adb.parent().unwrap().to_path_buf();
        drop(relay);
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn scrcpy_quitting_stops_the_server() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (etx, mut ev) = mpsc::unbounded_channel();
        tokio::spawn(fake_phone(l, etx, Arc::new(Notify::new())));
        let relay = Relay::start(SessionInfo::new(SESSION, port, KEY, vec![Ipv4Addr::LOCALHOST]))
            .await
            .unwrap();
        let sock = relay.sock.clone();
        let shell = tokio::spawn(async move {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            adb_shim::exec(
                &args(
                    "-s workstation-connect shell CLASSPATH=/data/local/tmp/scrcpy-server.jar \
                     app_process / com.genymobile.scrcpy.Server 5.0.1 scid=1",
                ),
                Some(&sock),
                &mut out,
                &mut err,
            )
            .await
        });
        assert!(ev.recv().await.unwrap().starts_with("start "));
        shell.abort(); // scrcpy kills its adb shell
        assert_eq!(ev.recv().await.unwrap(), "stop");
    }

    #[tokio::test]
    async fn wrong_key_is_unreachable() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (etx, _ev) = mpsc::unbounded_channel();
        tokio::spawn(fake_phone(l, etx, Arc::new(Notify::new())));
        let e = Relay::start(SessionInfo::new(
            SESSION,
            port,
            [8; KEY_LEN],
            vec![Ipv4Addr::LOCALHOST],
        ))
        .await
        .err()
        .unwrap();
        assert!(e.to_string().contains("phone unreachable"), "{e:#}");
    }

    /// The real scrcpy against the fake phone: its adb usage must stay what the shim answers.
    /// `cargo build && WSC_TEST_BIN=$PWD/target/debug/workstation-connect cargo test real_scrcpy -- --ignored`
    #[tokio::test]
    #[ignore = "needs scrcpy + WSC_TEST_BIN=<built workstation-connect binary>"]
    async fn real_scrcpy() {
        let bin = std::env::var("WSC_TEST_BIN").expect("WSC_TEST_BIN");
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (etx, mut ev) = mpsc::unbounded_channel();
        tokio::spawn(fake_phone_with(l, etx, Arc::new(Notify::new()), true));
        let info = SessionInfo::new(SESSION, port, KEY, vec![Ipv4Addr::LOCALHOST]);
        let (addr, ctrl) = connect_control(&info).await.unwrap();
        let relay = Relay::start_with(info, addr, ctrl, Path::new(&bin)).await.unwrap();
        let rec = std::env::temp_dir().join(format!("wsc-test-{}.mkv", std::process::id()));
        let mut scrcpy = tokio::process::Command::new("scrcpy")
            .args(relay.scrcpy_args())
            // recording keeps the video socket without a display; it never gets that far
            .args(["--no-window", "--no-audio", "--stay-awake"])
            .arg(format!("--record={}", rec.display()))
            .envs(relay.env())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let next = async |ev: &mut mpsc::UnboundedReceiver<String>| {
            tokio::time::timeout(Duration::from_secs(20), ev.recv())
                .await
                .expect("fake phone event")
                .unwrap()
        };
        let jar = std::fs::metadata("/usr/share/scrcpy/scrcpy-server").unwrap().len();
        assert_eq!(next(&mut ev).await, format!("push {jar}"));
        // scrcpy opens the tunnel while `adb shell` starts: START and streams interleave.
        let mut got = Vec::new();
        while got.len() < 3 {
            got.push(next(&mut ev).await);
        }
        let start = got.iter().find(|e| e.starts_with("start ")).expect("START");
        assert!(start.starts_with("start 5.1\0scid="), "{start:?}");
        assert!(start.contains("\0tunnel_forward=true"), "{start:?}");
        assert!(start.contains("\0stay_awake=true"), "{start:?}");
        let streams: Vec<_> = got.iter().filter(|e| e.starts_with("stream ")).collect();
        assert_eq!(streams, ["stream 0", "stream 1"]);
        // graceful quit (SIGKILL would orphan its `adb shell`): scrcpy ends the shim → STOP
        let pid = scrcpy.id().unwrap() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        assert_eq!(next(&mut ev).await, "stop");
        scrcpy.wait().await.unwrap();
        let _ = std::fs::remove_file(&rec);
    }
}
