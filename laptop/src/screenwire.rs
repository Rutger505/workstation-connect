//! Screen session wire format v1 (README "Screen session wire format"): the TCP connections between
//! the `screen` CLI (client) and the phone's Shizuku helper (server). Authenticated + encrypted with
//! the one-time session key from the phone's screen reply (protocol v8, sent over the bonded RFCOMM
//! link): plain hello + server nonce, HKDF-SHA256 per-direction keys, AES-256-GCM records.
//! Never log keys, nonces or record content. Client: `screen_session.rs`; server side only for tests.

use anyhow::{Context, Result, anyhow, bail, ensure};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{debug, trace};

pub const MAGIC: [u8; 4] = *b"WSCS";
pub const VERSION: u8 = 1;
pub const HELLO_LEN: usize = 27;
pub const NONCE_LEN: usize = 16;
pub const KEY_LEN: usize = 32;
pub const TAG_LEN: usize = 16;
/// Largest record plaintext: PUSH type byte + a jar of up to 4 MiB.
pub const MAX_PLAIN: usize = 1 + 4 * 1024 * 1024;
/// Largest DATA body on stream connections.
pub const MAX_DATA: usize = 64 * 1024;
const INFO_C2S: &[u8] = b"wsc-screen 1 c2s";
const INFO_S2C: &[u8] = b"wsc-screen 1 s2c";

/// Record types: first plaintext byte of every record.
pub mod rec {
    /// L→P, first client record on every connection, empty body.
    pub const AUTH: u8 = 0;
    /// P→L, empty body: auth ok (control) / scrcpy socket connected (stream) / command done.
    pub const OK: u8 = 1;
    /// P→L, UTF-8 reason.
    pub const ERR: u8 = 2;
    /// L→P control: scrcpy-server jar bytes (≤ 4 MiB). Reply OK/ERR.
    pub const PUSH: u8 = 3;
    /// L→P control: server args after the class name, `\0`-joined (first = scrcpy version). Reply OK/ERR.
    pub const START: u8 = 4;
    /// L→P control, empty body: stop the server, end the session. EOF on control = STOP.
    pub const STOP: u8 = 5;
    /// P→L control: one UTF-8 line of the server's output, no newline.
    pub const OUT: u8 = 6;
    /// P→L control: server exit code, i32 BE; the session ends.
    pub const EXIT: u8 = 7;
    /// Both ways on stream connections: raw scrcpy socket bytes (1..=64 KiB).
    pub const DATA: u8 = 8;
}

/// Connection kind in the hello.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Control,
    /// scrcpy socket index: 0 video, 1 audio, 2 control (in the order the server accepts them).
    Stream(u8),
}

/// Client hello, plain: `"WSCS", version, session u32 BE, kind (0 control, 1 stream), stream index,
/// client nonce (16)` = 27 bytes; also the AAD of every record on that connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Hello {
    pub session: u32,
    pub kind: Kind,
    pub nonce: [u8; NONCE_LEN],
}

impl std::fmt::Debug for Hello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hello")
            .field("session", &format_args!("{:08x}", self.session))
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Hello {
    pub fn encode(&self) -> [u8; HELLO_LEN] {
        let mut b = [0; HELLO_LEN];
        b[..4].copy_from_slice(&MAGIC);
        b[4] = VERSION;
        b[5..9].copy_from_slice(&self.session.to_be_bytes());
        (b[9], b[10]) = match self.kind {
            Kind::Control => (0, 0),
            Kind::Stream(i) => (1, i),
        };
        b[11..].copy_from_slice(&self.nonce);
        b
    }

    #[cfg(test)]
    pub fn parse(b: &[u8; HELLO_LEN]) -> Result<Self> {
        ensure!(b[..4] == MAGIC, "not a screen session hello");
        ensure!(b[4] == VERSION, "unsupported wire version {}", b[4]);
        let kind = match (b[9], b[10]) {
            (0, 0) => Kind::Control,
            (1, i) => Kind::Stream(i),
            (k, i) => bail!("bad connection kind {k}/{i}"),
        };
        Ok(Self {
            session: u32::from_be_bytes(b[5..9].try_into().expect("4 bytes")),
            kind,
            nonce: b[11..].try_into().expect("16 bytes"),
        })
    }
}

pub fn random_nonce() -> Result<[u8; NONCE_LEN]> {
    let mut n = [0; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut n)
        .map_err(|_| anyhow!("system RNG failed"))?;
    Ok(n)
}

struct Len32;

impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        KEY_LEN
    }
}

/// Raw per-direction keys: (client→server, server→client).
fn derive_raw(
    key: &[u8; KEY_LEN],
    client: &[u8; NONCE_LEN],
    server: &[u8; NONCE_LEN],
) -> ([u8; KEY_LEN], [u8; KEY_LEN]) {
    let mut salt = [0; 2 * NONCE_LEN];
    salt[..NONCE_LEN].copy_from_slice(client);
    salt[NONCE_LEN..].copy_from_slice(server);
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(key);
    let expand = |info: &[u8]| {
        let mut out = [0; KEY_LEN];
        prk.expand(&[info], Len32)
            .and_then(|okm| okm.fill(&mut out))
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        out
    };
    (expand(INFO_C2S), expand(INFO_S2C))
}

/// One direction's AEAD state.
struct Cipher {
    key: LessSafeKey,
    counter: u64,
    aad: [u8; HELLO_LEN],
}

impl Cipher {
    fn new(raw: &[u8; KEY_LEN], aad: [u8; HELLO_LEN]) -> Self {
        let key = UnboundKey::new(&AES_256_GCM, raw).expect("32-byte AES-256 key");
        Self {
            key: LessSafeKey::new(key),
            counter: 0,
            aad,
        }
    }

    /// 4 zero bytes ‖ record counter u64 BE; never reused within a key.
    fn next_nonce(&mut self) -> Result<Nonce> {
        let mut n = [0; 12];
        n[4..].copy_from_slice(&self.counter.to_be_bytes());
        self.counter = self
            .counter
            .checked_add(1)
            .context("record counter exhausted")?;
        Ok(Nonce::assume_unique_for_key(n))
    }

    /// `[len u32 BE][ciphertext ‖ tag]` of `[ty][body]`.
    fn seal(&mut self, ty: u8, body: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            body.len() < MAX_PLAIN,
            "record too big ({} bytes)",
            body.len()
        );
        let nonce = self.next_nonce()?;
        let mut sealed = Vec::with_capacity(1 + body.len() + TAG_LEN);
        sealed.push(ty);
        sealed.extend_from_slice(body);
        self.key
            .seal_in_place_append_tag(nonce, Aad::from(self.aad), &mut sealed)
            .map_err(|_| anyhow!("encrypting a record failed"))?;
        let len = u32::try_from(sealed.len()).expect("record length fits u32");
        let mut out = Vec::with_capacity(4 + sealed.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    /// `ct` = ciphertext ‖ tag (without the length prefix) → (type, body).
    fn open(&mut self, mut ct: Vec<u8>) -> Result<(u8, Vec<u8>)> {
        let nonce = self.next_nonce()?;
        let plain_len = self
            .key
            .open_in_place(nonce, Aad::from(self.aad), &mut ct)
            .map_err(|_| anyhow!("record failed authentication (wrong key or tampered)"))?
            .len();
        ct.truncate(plain_len);
        let Some((&ty, _)) = ct.split_first() else {
            bail!("empty record");
        };
        ct.remove(0);
        Ok((ty, ct))
    }
}

/// Valid record length (ciphertext + tag) for a reader limited to `max_plain`.
fn check_len(len: u32, max_plain: usize) -> Result<usize> {
    let len = usize::try_from(len).context("record length")?;
    ensure!(
        (1 + TAG_LEN..=max_plain + TAG_LEN).contains(&len),
        "bad record length {len} (max {})",
        max_plain + TAG_LEN
    );
    Ok(len)
}

/// Receiving half of an authenticated connection.
pub struct RecordReader<R> {
    inner: R,
    cipher: Cipher,
}

impl<R: AsyncRead + Unpin> RecordReader<R> {
    /// Next record as (type, body); None on EOF at a record boundary.
    pub async fn recv(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        self.recv_max(MAX_PLAIN).await
    }

    async fn recv_max(&mut self, max_plain: usize) -> Result<Option<(u8, Vec<u8>)>> {
        let mut len = [0; 4];
        match self.inner.read_exact(&mut len).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e).context("reading a record"),
        }
        let len = check_len(u32::from_be_bytes(len), max_plain)?;
        let mut ct = vec![0; len];
        self.inner
            .read_exact(&mut ct)
            .await
            .context("record cut off")?;
        let (ty, body) = self.cipher.open(ct)?;
        trace!(ty, len = body.len(), "record in");
        Ok(Some((ty, body)))
    }
}

/// Sending half of an authenticated connection.
pub struct RecordWriter<W> {
    inner: W,
    cipher: Cipher,
}

impl<W: AsyncWrite + Unpin> RecordWriter<W> {
    pub async fn send(&mut self, ty: u8, body: &[u8]) -> Result<()> {
        let rec = self.cipher.seal(ty, body)?;
        self.inner
            .write_all(&rec)
            .await
            .context("writing a record")?;
        self.inner.flush().await.context("flushing a record")?;
        trace!(ty, len = body.len(), "record out");
        Ok(())
    }

    /// TCP half-close: the peer reads EOF after the last record.
    pub async fn shutdown(&mut self) -> Result<()> {
        self.inner.shutdown().await.context("closing the connection")
    }
}

/// An authenticated connection (both halves share the hello as AAD).
pub struct Conn<R, W> {
    pub rx: RecordReader<R>,
    pub tx: RecordWriter<W>,
}

fn conn<R, W>(
    rd: R,
    wr: W,
    raw_rx: &[u8; 32],
    raw_tx: &[u8; 32],
    aad: [u8; HELLO_LEN],
) -> Conn<R, W> {
    Conn {
        rx: RecordReader {
            inner: rd,
            cipher: Cipher::new(raw_rx, aad),
        },
        tx: RecordWriter {
            inner: wr,
            cipher: Cipher::new(raw_tx, aad),
        },
    }
}

/// Client (laptop) side: hello, server nonce, AUTH, then wait for the phone's OK (for a stream:
/// sent once the phone reached the scrcpy socket). The caller applies the timeouts.
pub async fn client_handshake<R, W>(
    mut rd: R,
    mut wr: W,
    key: &[u8; KEY_LEN],
    session: u32,
    kind: Kind,
) -> Result<Conn<R, W>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let hello = Hello {
        session,
        kind,
        nonce: random_nonce()?,
    };
    let aad = hello.encode();
    wr.write_all(&aad).await.context("sending hello")?;
    wr.flush().await.context("sending hello")?;
    let mut server = [0; NONCE_LEN];
    match rd.read_exact(&mut server).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            bail!("phone closed the connection after hello (session {session:08x} no longer open?)")
        }
        Err(e) => return Err(e).context("reading server nonce"),
    }
    let (c2s, s2c) = derive_raw(key, &hello.nonce, &server);
    let mut c = conn(rd, wr, &s2c, &c2s, aad);
    c.tx.send(rec::AUTH, &[]).await?;
    match c.rx.recv_max(MAX_DATA).await? {
        Some((rec::OK, _)) => {
            debug!(?kind, "screen wire: handshake done");
            Ok(c)
        }
        Some((rec::ERR, why)) => bail!("phone: {}", String::from_utf8_lossy(&why)),
        Some((ty, _)) => bail!("unexpected record type {ty} instead of OK"),
        None => bail!("phone closed the connection after AUTH"),
    }
}

/// Server (phone) side, for tests and the fake phone: reads the hello, closes (Err) on a foreign
/// session id, sends the nonce, checks AUTH. The caller answers OK/ERR.
#[cfg(test)]
pub async fn server_handshake<R, W>(
    mut rd: R,
    mut wr: W,
    key: &[u8; KEY_LEN],
    session: u32,
) -> Result<(Hello, Conn<R, W>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut raw = [0; HELLO_LEN];
    rd.read_exact(&mut raw).await.context("reading hello")?;
    let hello = Hello::parse(&raw)?;
    ensure!(
        hello.session == session,
        "hello for session {:08x}, live one is {session:08x}",
        hello.session
    );
    let server = random_nonce()?;
    wr.write_all(&server).await.context("sending nonce")?;
    wr.flush().await.context("sending nonce")?;
    let (c2s, s2c) = derive_raw(key, &hello.nonce, &server);
    let mut c = conn(rd, wr, &c2s, &s2c, raw);
    // AUTH is the only record before auth: refuse anything bigger before decrypting.
    match c.rx.recv_max(1).await.context("auth")? {
        Some((rec::AUTH, _)) => Ok((hello, c)),
        Some((ty, _)) => bail!("first record type {ty}, expected AUTH"),
        None => bail!("client closed before AUTH"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // README "Screen session wire format" test vector (generated independently with Python
    // `cryptography`); the app's ScreenWire test asserts the same bytes.
    const KEY: [u8; 32] = {
        let mut k = [0; 32];
        let mut i = 0;
        while i < 32 {
            k[i] = i as u8;
            i += 1;
        }
        k
    };
    const SESSION: u32 = 0x0102_0304;
    const CLIENT_NONCE: [u8; 16] = [
        0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae,
        0xaf,
    ];
    const SERVER_NONCE: [u8; 16] = [
        0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xbb, 0xbc, 0xbd, 0xbe,
        0xbf,
    ];
    const V_HELLO: &str = "5753435301010203040000a0a1a2a3a4a5a6a7a8a9aaabacadaeaf";
    const V_C2S: &str = "346cb6dfb0b516ee54a0e16e59b4e63b837b710570103ed390b0f941bf3a0620";
    const V_S2C: &str = "e67ad696efc17695dfacb82d8c1b326959c0235fb059a02656dd0d962f315331";
    const V_AUTH: &str = "000000114babdf2e63ec83d8f952f4b4497b94055d";
    const V_OK: &str = "00000011ce40654f45ec4d3edda908bdfa454a71e7";
    const V_START: &str = "00000038d51ab91c67280e5ac87f1fa903b09b220c36383fa7b79dd2d51861fd8ee5376b7c8934713f42744051c66bca27974779ae402c9f6a66aa4c";
    const START_BODY: &[u8] = b"5.0.1\0scid=12345678\0tunnel_forward=true";

    fn vector_hello() -> Hello {
        Hello {
            session: SESSION,
            kind: Kind::Control,
            nonce: CLIENT_NONCE,
        }
    }

    #[test]
    fn test_vector() {
        let aad = vector_hello().encode();
        assert_eq!(hex::encode(aad), V_HELLO);
        assert_eq!(Hello::parse(&aad).unwrap(), vector_hello());
        let (c2s, s2c) = derive_raw(&KEY, &CLIENT_NONCE, &SERVER_NONCE);
        assert_eq!(
            (hex::encode(c2s), hex::encode(s2c)),
            (V_C2S.into(), V_S2C.into())
        );
        let mut tx = Cipher::new(&c2s, aad);
        assert_eq!(hex::encode(tx.seal(rec::AUTH, &[]).unwrap()), V_AUTH);
        assert_eq!(
            hex::encode(tx.seal(rec::START, START_BODY).unwrap()),
            V_START
        );
        assert_eq!(
            hex::encode(Cipher::new(&s2c, aad).seal(rec::OK, &[]).unwrap()),
            V_OK
        );
        // And back.
        let mut rx = Cipher::new(&c2s, aad);
        let body = |v: &str| hex::decode(v).unwrap()[4..].to_vec();
        assert_eq!(rx.open(body(V_AUTH)).unwrap(), (rec::AUTH, vec![]));
        assert_eq!(
            rx.open(body(V_START)).unwrap(),
            (rec::START, START_BODY.to_vec())
        );
    }

    #[test]
    fn rejects_tampering_and_replays() {
        let aad = vector_hello().encode();
        let (c2s, s2c) = derive_raw(&KEY, &CLIENT_NONCE, &SERVER_NONCE);
        let ct = hex::decode(V_AUTH).unwrap()[4..].to_vec();
        let mut flipped = ct.clone();
        flipped[0] ^= 1;
        assert!(Cipher::new(&c2s, aad).open(flipped).is_err());
        // Wrong direction key, other AAD (hello), out-of-order counter.
        assert!(Cipher::new(&s2c, aad).open(ct.clone()).is_err());
        let mut other = aad;
        other[10] = 1;
        assert!(Cipher::new(&c2s, other).open(ct.clone()).is_err());
        let mut rx = Cipher::new(&c2s, aad);
        rx.open(ct.clone()).unwrap();
        assert!(rx.open(ct).is_err(), "replayed record accepted");
    }

    #[test]
    fn hello_roundtrip_and_errors() {
        let h = Hello {
            session: 7,
            kind: Kind::Stream(2),
            nonce: [9; 16],
        };
        assert_eq!(Hello::parse(&h.encode()).unwrap(), h);
        let mut bad = h.encode();
        bad[0] = b'X';
        assert!(Hello::parse(&bad).is_err());
        let mut bad = h.encode();
        bad[4] = 2;
        assert!(Hello::parse(&bad).is_err());
        let mut bad = h.encode();
        (bad[9], bad[10]) = (0, 1);
        assert!(Hello::parse(&bad).is_err());
        assert!(!format!("{h:?}").contains("9, 9"), "nonce in Debug");
    }

    #[test]
    fn length_limits() {
        assert!(check_len(16, MAX_PLAIN).is_err());
        assert_eq!(check_len(17, 1).unwrap(), 17);
        assert!(check_len(18, 1).is_err());
        assert!(check_len((MAX_PLAIN + TAG_LEN) as u32, MAX_PLAIN).is_ok());
        assert!(check_len((MAX_PLAIN + TAG_LEN + 1) as u32, MAX_PLAIN).is_err());
        let mut c = Cipher::new(&KEY, [0; HELLO_LEN]);
        assert!(c.seal(rec::PUSH, &vec![0; MAX_PLAIN]).is_err());
        assert!(c.seal(rec::PUSH, &vec![0; MAX_PLAIN - 1]).is_ok());
    }

    #[tokio::test]
    async fn handshake_and_records_over_a_pipe() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let phone = tokio::spawn(async move {
            let (rd, wr) = tokio::io::split(server);
            let (hello, mut c) = server_handshake(rd, wr, &KEY, SESSION).await.unwrap();
            assert_eq!(hello.kind, Kind::Stream(1));
            c.tx.send(rec::OK, &[]).await.unwrap();
            let got = c.rx.recv().await.unwrap();
            c.tx.send(rec::DATA, b"pong").await.unwrap();
            got
        });
        let (rd, wr) = tokio::io::split(client);
        let mut c = client_handshake(rd, wr, &KEY, SESSION, Kind::Stream(1))
            .await
            .unwrap();
        c.tx.send(rec::DATA, b"ping").await.unwrap();
        assert_eq!(
            c.rx.recv().await.unwrap(),
            Some((rec::DATA, b"pong".to_vec()))
        );
        assert_eq!(phone.await.unwrap(), Some((rec::DATA, b"ping".to_vec())));
        drop(c);
    }

    #[tokio::test]
    async fn wrong_key_or_session_fails() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let phone = tokio::spawn(async move {
            let (rd, wr) = tokio::io::split(server);
            server_handshake(rd, wr, &KEY, SESSION).await.map(|_| ())
        });
        let (rd, wr) = tokio::io::split(client);
        let mut wrong = KEY;
        wrong[0] ^= 1;
        let res = client_handshake(rd, wr, &wrong, SESSION, Kind::Control).await;
        assert!(phone.await.unwrap().is_err(), "phone accepted a wrong key");
        assert!(res.is_err());

        let (client, server) = tokio::io::duplex(1 << 16);
        let phone = tokio::spawn(async move {
            let (rd, wr) = tokio::io::split(server);
            server_handshake(rd, wr, &KEY, SESSION).await.map(|_| ())
        });
        let (rd, wr) = tokio::io::split(client);
        let res = client_handshake(rd, wr, &KEY, SESSION + 1, Kind::Control).await;
        assert!(phone.await.unwrap().is_err());
        let e = format!("{:#}", res.err().unwrap());
        assert!(e.contains("closed the connection after hello"), "{e}");
    }
}
