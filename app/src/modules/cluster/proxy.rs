//! Proxying remote plugins between instances: a plugin that reaches an
//! instance whose hub doesn't run its node, and that can't be redirected
//! (it doesn't offer `REDIRECT`, or the node's instance takes no
//! redirects), has its connection passed through to the instance that runs
//! the node.
//!
//! The entry instance (A) has already read the plugin's `Initialize` and
//! checked its credentials against the node (and, over TLS, terminated
//! the TLS session and checked its client certificate). It opens a TCP
//! connection to the node's instance (B) on B's internal address (the
//! `[cluster.internal]` port, TCP beside the UDP notices), and both prove
//! they hold the cluster secret by the keys they derive from it:
//!
//! - each side sends a hello, `FLWP`, version 1, a 32-byte random nonce
//!   and its instance id (a byte of length, then the id);
//! - both derive two ChaCha20-Poly1305 keys (one per direction) by
//!   HKDF-SHA256 from the secret, salted with both nonces, the info naming
//!   the direction and both ids; fresh nonces make fresh keys, so nothing
//!   recorded can be replayed;
//! - everything after the hellos is records: a 4-byte big-endian length,
//!   then the sealed bytes (the tag included), sealed under a per-direction
//!   counter. A record that doesn't open (the wrong secret, a change on
//!   the way) closes the connection.
//!
//! A's first record is the `Open` (JSON): the plugin's address, how it
//! reached A (plain or TLS, the client certificate A checked) and its
//! `Initialize`. B's hub takes A's word for the transport: an instance
//! that holds the cluster secret is trusted as much as B itself. After
//! the `Open`, the records carry the plugin's bytes both ways, unchanged.

use crate::modules::hub::{ClientCert, Hub, Transport};
use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::hkdf;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const MAGIC: &[u8; 4] = b"FLWP";
const VERSION: u8 = 1;
const NONCE_BYTES: usize = 32;
/// Plaintext bytes per record.
const MAX_PLAIN: usize = 16 * 1024;
/// Largest record accepted: the `Open` may carry a large `Initialize`
/// (`[hub] max_handshake_bytes`, 1 MiB by default).
const MAX_RECORD: usize = 2 * 1024 * 1024;
const TAG_LEN: usize = 16;

/// The keys of one side of a connection.
pub(crate) struct Keys {
    pub(crate) seal: Sealing,
    pub(crate) open: Opening,
}

/// Seals what this side sends.
pub(crate) struct Sealing {
    key: LessSafeKey,
    counter: u64,
}

/// Opens what the other side sent.
pub(crate) struct Opening {
    key: LessSafeKey,
    counter: u64,
}

fn nonce(counter: u64) -> Nonce {
    let mut bytes = [0u8; NONCE_LEN];
    bytes[NONCE_LEN - 8..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

impl Sealing {
    /// One record: length, then the sealed bytes.
    fn record(&mut self, plain: &[u8]) -> io::Result<Vec<u8>> {
        let mut sealed = plain.to_vec();
        self.key
            .seal_in_place_append_tag(nonce(self.counter), Aad::empty(), &mut sealed)
            .map_err(|_| invalid("can't seal a record"))?;
        self.counter += 1;
        let len = u32::try_from(sealed.len()).map_err(|_| invalid("record too large"))?;
        let mut out = Vec::with_capacity(4 + sealed.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    pub(crate) async fn send(
        &mut self,
        to: &mut (impl AsyncWrite + Unpin),
        plain: &[u8],
    ) -> io::Result<()> {
        let record = self.record(plain)?;
        to.write_all(&record).await?;
        to.flush().await
    }
}

impl Opening {
    /// The next record's plaintext; `None` at a clean end (between records).
    pub(crate) async fn receive(
        &mut self,
        from: &mut (impl AsyncRead + Unpin),
    ) -> io::Result<Option<Vec<u8>>> {
        let mut len = [0u8; 4];
        match from.read_exact(&mut len).await {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(err) => return Err(err),
        }
        let len = u32::from_be_bytes(len) as usize;
        if !(TAG_LEN..=MAX_RECORD).contains(&len) {
            return Err(invalid("a record of the wrong size"));
        }
        let mut sealed = vec![0u8; len];
        from.read_exact(&mut sealed).await?;
        let plain = self
            .key
            .open_in_place(nonce(self.counter), Aad::empty(), &mut sealed)
            .map_err(|_| invalid("a record that doesn't open (another secret?)"))?
            .len();
        self.counter += 1;
        sealed.truncate(plain);
        Ok(Some(sealed))
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// A hello: magic, version, nonce, id.
fn hello(nonce: &[u8; NONCE_BYTES], me: &str) -> io::Result<Vec<u8>> {
    let id = me.as_bytes();
    let len = u8::try_from(id.len()).map_err(|_| invalid("instance id too long"))?;
    let mut out = Vec::with_capacity(4 + 1 + NONCE_BYTES + 1 + id.len());
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(nonce);
    out.push(len);
    out.extend_from_slice(id);
    Ok(out)
}

async fn read_hello(
    from: &mut (impl AsyncRead + Unpin),
) -> io::Result<([u8; NONCE_BYTES], String)> {
    let mut head = [0u8; 4 + 1 + NONCE_BYTES + 1];
    from.read_exact(&mut head).await?;
    if &head[..4] != MAGIC {
        return Err(invalid("not a flwrs instance"));
    }
    if head[4] != VERSION {
        return Err(invalid("another version of the proxy channel"));
    }
    let mut nonce = [0u8; NONCE_BYTES];
    nonce.copy_from_slice(&head[5..5 + NONCE_BYTES]);
    let mut id = vec![0u8; usize::from(head[5 + NONCE_BYTES])];
    from.read_exact(&mut id).await?;
    let id = String::from_utf8(id).map_err(|_| invalid("an instance id that isn't text"))?;
    Ok((nonce, id))
}

/// The key for `direction` ("a2b": the opener's, "b2a": the answerer's).
fn key(secret: &[u8], salt: &[u8], direction: &str, a: &str, b: &str) -> io::Result<LessSafeKey> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(secret);
    let info = format!("flwrs proxy 1 {direction}\0{a}\0{b}");
    let parts = [info.as_bytes()];
    let okm = prk
        .expand(&parts, &CHACHA20_POLY1305)
        .map_err(|_| invalid("key derivation failed"))?;
    Ok(LessSafeKey::new(UnboundKey::from(okm)))
}

fn random_nonce() -> io::Result<[u8; NONCE_BYTES]> {
    let mut nonce = [0u8; NONCE_BYTES];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| invalid("no randomness"))?;
    Ok(nonce)
}

fn keys(
    secret: &[u8],
    opener: (&[u8; NONCE_BYTES], &str),
    answerer: (&[u8; NONCE_BYTES], &str),
    i_open: bool,
) -> io::Result<Keys> {
    let mut salt = opener.0.to_vec();
    salt.extend_from_slice(answerer.0);
    let a2b = key(secret, &salt, "a2b", opener.1, answerer.1)?;
    let b2a = key(secret, &salt, "b2a", opener.1, answerer.1)?;
    let (seal, open) = if i_open { (a2b, b2a) } else { (b2a, a2b) };
    Ok(Keys {
        seal: Sealing {
            key: seal,
            counter: 0,
        },
        open: Opening {
            key: open,
            counter: 0,
        },
    })
}

/// The opener's side of the hellos: the keys, and the other side's id.
pub(crate) async fn open_handshake(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    secret: &[u8],
    me: &str,
) -> io::Result<(Keys, String)> {
    let mine = random_nonce()?;
    stream.write_all(&hello(&mine, me)?).await?;
    stream.flush().await?;
    let (theirs, them) = read_hello(stream).await?;
    Ok((keys(secret, (&mine, me), (&theirs, &them), true)?, them))
}

/// The answerer's side of the hellos: the keys, and the opener's id.
pub(crate) async fn answer_handshake(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    secret: &[u8],
    me: &str,
) -> io::Result<(Keys, String)> {
    let (theirs, them) = read_hello(stream).await?;
    let mine = random_nonce()?;
    stream.write_all(&hello(&mine, me)?).await?;
    stream.flush().await?;
    Ok((keys(secret, (&theirs, &them), (&mine, me), false)?, them))
}

/// The first record from the opener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Open {
    /// The plugin's address, as the opener saw it.
    pub peer: SocketAddr,
    /// It came over the opener's TLS listener.
    pub tls: bool,
    /// The client certificate the opener checked, if any.
    pub client_cert: Option<Cert>,
    /// The plugin's `Initialize` (protobuf), base64.
    pub initialize: String,
}

/// A [`ClientCert`] on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cert {
    pub sha256: String,
    pub names: Vec<String>,
    pub ca_verified: bool,
}

impl Open {
    pub(crate) fn new(peer: SocketAddr, transport: &Transport, initialize: &[u8]) -> Self {
        Self {
            peer,
            tls: transport.tls,
            client_cert: transport.client_cert.as_ref().map(|c| Cert {
                sha256: c.sha256.clone(),
                names: c.names.clone(),
                ca_verified: c.ca_verified,
            }),
            initialize: base64::engine::general_purpose::STANDARD.encode(initialize),
        }
    }

    /// The transport as the opener checked it, relayed by `via`.
    pub(crate) fn transport(&self, via: &str) -> Transport {
        Transport {
            tls: self.tls,
            client_cert: self.client_cert.as_ref().map(|c| ClientCert {
                sha256: c.sha256.clone(),
                names: c.names.clone(),
                ca_verified: c.ca_verified,
            }),
            via: Some(via.to_string()),
        }
    }

    pub(crate) fn initialize(&self) -> io::Result<Vec<u8>> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.initialize)
            .map_err(|_| invalid("an Open whose Initialize isn't base64"))
    }
}

/// Carries bytes from `plain` to `sealed` in records until `plain` ends
/// (then shuts `sealed` down) or either fails.
pub(crate) async fn seal_pump(
    mut plain: impl AsyncRead + Unpin,
    mut sealed: impl AsyncWrite + Unpin,
    mut keys: Sealing,
) -> io::Result<()> {
    let mut buffer = vec![0u8; MAX_PLAIN];
    loop {
        let n = plain.read(&mut buffer).await?;
        if n == 0 {
            return sealed.shutdown().await;
        }
        keys.send(&mut sealed, &buffer[..n]).await?;
    }
}

/// Carries records from `sealed` to `plain` until `sealed` ends (then
/// shuts `plain` down) or either fails.
pub(crate) async fn open_pump(
    mut sealed: impl AsyncRead + Unpin,
    mut plain: impl AsyncWrite + Unpin,
    mut keys: Opening,
) -> io::Result<()> {
    while let Some(bytes) = keys.receive(&mut sealed).await? {
        plain.write_all(&bytes).await?;
        plain.flush().await?;
    }
    plain.shutdown().await
}

/// Both directions until either ends: one finished, the other is dropped
/// (so both connections close).
pub(crate) async fn relay(
    plain_in: impl AsyncRead + Unpin,
    plain_out: impl AsyncWrite + Unpin,
    sealed_in: impl AsyncRead + Unpin,
    sealed_out: impl AsyncWrite + Unpin,
    keys: Keys,
) -> io::Result<()> {
    tokio::select! {
        done = seal_pump(plain_in, sealed_out, keys.seal) => done,
        done = open_pump(sealed_in, plain_out, keys.open) => done,
    }
}

/// How long an instance passing a plugin through may take to say who it
/// is and what it passes.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// Takes connections other instances pass through, on `listener` (the
/// internal address, TCP), and hands them to the hub, until `shutdown`.
pub(crate) async fn serve(
    listener: TcpListener,
    hub: Hub,
    secret: Arc<Vec<u8>>,
    me: String,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, from)) => {
                    let (hub, secret, me) = (hub.clone(), secret.clone(), me.clone());
                    tokio::spawn(async move {
                        if let Err(err) = answer(stream, &hub, &secret, &me).await {
                            log::warn!(
                                "Cluster mode: a plugin connection passed through from {from} ended: {err}"
                            );
                        }
                    });
                }
                Err(err) => {
                    log::error!("Cluster mode: accepting on the internal address failed: {err}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
        }
    }
}

/// One connection passed through: who passes it and what, then the hub
/// serves the plugin over it.
async fn answer(mut stream: TcpStream, hub: &Hub, secret: &[u8], me: &str) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let hello = async {
        let (mut keys, them) = answer_handshake(&mut stream, secret, me).await?;
        let open = keys
            .open
            .receive(&mut stream)
            .await?
            .ok_or_else(|| invalid("closed before saying what it passes"))?;
        let open: Open =
            serde_json::from_slice(&open).map_err(|e| invalid(&format!("a bad Open: {e}")))?;
        io::Result::Ok((keys, them, open))
    };
    let (keys, them, open) = tokio::time::timeout(ANSWER_TIMEOUT, hello)
        .await
        .map_err(|_| invalid("said nothing in time"))??;
    let initialize = open.initialize()?;
    let (hub_side, relay_side) = tokio::io::duplex(2 * MAX_PLAIN);
    let (hub_in, hub_out) = tokio::io::split(hub_side);
    let (relay_in, relay_out) = tokio::io::split(relay_side);
    let (sealed_in, sealed_out) = stream.into_split();
    let serving = hub.serve_relayed(
        Box::new(hub_in),
        Box::new(hub_out),
        open.peer,
        open.transport(&them),
        initialize,
    );
    // The hub done with it (its halves dropped): the relay sees the end.
    let ((), relayed) = tokio::join!(
        serving,
        relay(relay_in, relay_out, sealed_in, sealed_out, keys)
    );
    relayed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn both_sides_agree_and_records_round_trip() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let secret = b"a cluster secret, long enough".to_vec();
        let opener = {
            let secret = secret.clone();
            tokio::spawn(async move {
                let (mut keys, them) = open_handshake(&mut a, &secret, "node-0").await.unwrap();
                assert_eq!(them, "node-1");
                keys.seal.send(&mut a, b"hello").await.unwrap();
                keys.seal.send(&mut a, &[7u8; 40_000]).await.unwrap();
                assert_eq!(keys.open.receive(&mut a).await.unwrap().unwrap(), b"back");
            })
        };
        let (mut keys, them) = answer_handshake(&mut b, &secret, "node-1").await.unwrap();
        assert_eq!(them, "node-0");
        assert_eq!(keys.open.receive(&mut b).await.unwrap().unwrap(), b"hello");
        assert_eq!(
            keys.open.receive(&mut b).await.unwrap().unwrap(),
            vec![7u8; 40_000]
        );
        keys.seal.send(&mut b, b"back").await.unwrap();
        opener.await.unwrap();
    }

    #[tokio::test]
    async fn another_secret_opens_nothing() {
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let opener = tokio::spawn(async move {
            let (mut keys, _) = open_handshake(&mut a, b"the right secret, long", "node-0")
                .await
                .unwrap();
            keys.seal.send(&mut a, b"the plugin's token").await.unwrap();
        });
        let (mut keys, _) = answer_handshake(&mut b, b"another secret, as long", "node-1")
            .await
            .unwrap();
        let err = keys.open.receive(&mut b).await.unwrap_err();
        assert!(err.to_string().contains("doesn't open"), "{err}");
        opener.await.unwrap();
    }

    #[tokio::test]
    async fn a_replayed_record_or_a_stranger_is_refused() {
        // Records out of order (a replay of the first) don't open.
        let secret = b"a cluster secret, long enough";
        let (mut a, mut b) = tokio::io::duplex(64 * 1024);
        let opener = tokio::spawn(async move {
            let (mut keys, _) = open_handshake(&mut a, secret, "node-0").await.unwrap();
            let first = keys.seal.record(b"once").unwrap();
            a.write_all(&first).await.unwrap();
            a.write_all(&first).await.unwrap();
        });
        let (mut keys, _) = answer_handshake(&mut b, secret, "node-1").await.unwrap();
        assert_eq!(keys.open.receive(&mut b).await.unwrap().unwrap(), b"once");
        assert!(keys.open.receive(&mut b).await.is_err());
        opener.await.unwrap();

        let (mut a, mut b) = tokio::io::duplex(1024);
        a.write_all(b"GET / HTTP/1.1\r\n\r\n                                         ")
            .await
            .unwrap();
        let err = answer_handshake(&mut b, secret, "node-1")
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("not a flwrs instance"), "{err}");
    }

    #[test]
    fn open_carries_the_transport() {
        let transport = Transport {
            tls: true,
            client_cert: Some(ClientCert {
                sha256: "ab".into(),
                names: vec!["sensor-1".into()],
                ca_verified: true,
            }),
            via: None,
        };
        let open = Open::new("10.0.0.5:4000".parse().unwrap(), &transport, b"\x0a\x01x");
        let back: Open = serde_json::from_slice(&serde_json::to_vec(&open).unwrap()).unwrap();
        assert_eq!(back, open);
        assert_eq!(back.initialize().unwrap(), b"\x0a\x01x");
        let relayed = back.transport("node-0");
        assert!(relayed.tls);
        assert_eq!(relayed.via.as_deref(), Some("node-0"));
        assert_eq!(relayed.client_cert.unwrap().names, ["sensor-1"]);
    }
}
