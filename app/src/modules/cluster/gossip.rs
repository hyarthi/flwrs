//! Change notices between instances: one UDP datagram per member when
//! something changed, saying "the change counter is N now". Notices are
//! triggers only, never truth: a member that's behind re-reads the backbone,
//! and one that missed a notice catches up at its next periodic check. So a
//! lost, late, repeated or forged notice costs at most an extra read.
//!
//! Every datagram is signed with the cluster secret (HMAC-SHA256); unsigned
//! or wrongly signed ones are refused and counted.
//!
//! Layout: `FLWG` · format byte (1) · counter (i64, big-endian) · sender id
//! length (u8) · sender id · tag (32 bytes, over everything before it).
//!
//! Format 2 is a nudge: rows were added to (or given back to) a cool
//! node's shared queue, so its replicas on the receiving instance lease
//! now rather than at their next poll. `FLWG` · 2 · sender id length (u8)
//! · sender id · scene id length (u8) · scene id · node id length (u8) ·
//! node id · tag. A trigger too: a lost one costs a poll's wait.
//!
//! Instances of different versions share a cluster during an upgrade: a
//! correctly signed datagram of a format this build doesn't know (a newer
//! one's) is taken as a notice of some change ([`Received::Changed`]), never
//! refused. A new format must keep the tag last, over everything before it.

use aws_lc_rs::hmac;
use std::net::SocketAddr;
use tokio::net::UdpSocket;

const MAGIC: &[u8; 4] = b"FLWG";
const FORMAT: u8 = 1;
const NUDGE: u8 = 2;
const TAG_LEN: usize = 32;
/// The largest datagram read: this format's are under 300 bytes; newer
/// formats' up to this still verify.
const MAX_LEN: usize = 2048;

/// A notice received.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Received {
    /// Signed by a member.
    Notice { sender: String, version: i64 },
    /// A member's nudge: `node` of `scene` has rows to lease.
    Nudge { scene: String, node: String },
    /// Signed by a member, in a format this build doesn't know (a newer
    /// version's): something changed, read again.
    Changed,
    /// Not a notice of this cluster (bad format or signature), and where it
    /// came from.
    Refused(SocketAddr),
}

pub(crate) struct Gossip {
    socket: UdpSocket,
    key: hmac::Key,
    me: String,
}

impl Gossip {
    /// Listens on `addr` (the internal channel), signing as `me`.
    pub(crate) async fn bind(addr: SocketAddr, secret: &[u8], me: &str) -> std::io::Result<Self> {
        Ok(Self {
            socket: UdpSocket::bind(addr).await?,
            key: hmac::Key::new(hmac::HMAC_SHA256, secret),
            me: me.to_string(),
        })
    }

    pub(crate) fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Sends `version` to each of `targets` (`host:port`, names resolved);
    /// the targets it couldn't reach, with why. Never waits for an answer.
    pub(crate) async fn announce(&self, version: i64, targets: &[String]) -> Vec<String> {
        let datagram = encode(&self.key, &self.me, version);
        let mut failed = vec![];
        for target in targets {
            let sent = match tokio::net::lookup_host(target.as_str()).await {
                Ok(mut addrs) => match addrs.next() {
                    Some(addr) => self.socket.send_to(&datagram, addr).await.map(|_| ()),
                    None => Err(std::io::Error::other("no address")),
                },
                Err(e) => Err(e),
            };
            if let Err(e) = sent {
                failed.push(format!("{target}: {e}"));
            }
        }
        failed
    }

    /// Nudges `targets` (`host:port`) about `node` of `scene`; never waits
    /// for an answer, failures are only logged (at DEBUG).
    pub(crate) async fn nudge(&self, scene: &str, node: &str, targets: &[String]) {
        let Some(datagram) = encode_nudge(&self.key, &self.me, scene, node) else {
            return;
        };
        for target in targets {
            let sent = match tokio::net::lookup_host(target.as_str()).await {
                Ok(mut addrs) => match addrs.next() {
                    Some(addr) => self.socket.send_to(&datagram, addr).await.map(|_| ()),
                    None => Err(std::io::Error::other("no address")),
                },
                Err(e) => Err(e),
            };
            if let Err(e) = sent {
                log::debug!("Cluster: nudge not sent to {target}: {e}");
            }
        }
    }

    /// The next datagram (its own notices are skipped).
    pub(crate) async fn recv(&self) -> std::io::Result<Received> {
        let mut buf = [0u8; MAX_LEN + 1];
        loop {
            let (n, from) = self.socket.recv_from(&mut buf).await?;
            if n > MAX_LEN {
                return Ok(Received::Refused(from));
            }
            match decode(&self.key, &buf[..n]) {
                Decoded::Notice(sender, _) if sender == self.me => continue,
                Decoded::Notice(sender, version) => {
                    return Ok(Received::Notice { sender, version });
                }
                Decoded::Nudge(sender, _, _) if sender == self.me => continue,
                Decoded::Nudge(_, scene, node) => return Ok(Received::Nudge { scene, node }),
                Decoded::OtherFormat => return Ok(Received::Changed),
                Decoded::Refused => return Ok(Received::Refused(from)),
            }
        }
    }
}

fn encode(key: &hmac::Key, me: &str, version: i64) -> Vec<u8> {
    let id = &me.as_bytes()[..me.len().min(255)];
    let mut out = Vec::with_capacity(4 + 1 + 8 + 1 + id.len() + TAG_LEN);
    out.extend_from_slice(MAGIC);
    out.push(FORMAT);
    out.extend_from_slice(&version.to_be_bytes());
    out.push(id.len() as u8);
    out.extend_from_slice(id);
    let tag = hmac::sign(key, &out);
    out.extend_from_slice(tag.as_ref());
    out
}

/// A nudge datagram (`None` when an id is longer than 255 bytes: scene
/// and node ids are ULIDs, so never).
fn encode_nudge(key: &hmac::Key, me: &str, scene: &str, node: &str) -> Option<Vec<u8>> {
    let id = &me.as_bytes()[..me.len().min(255)];
    let (scene, node) = (scene.as_bytes(), node.as_bytes());
    let len = |b: &[u8]| u8::try_from(b.len()).ok();
    let mut out = Vec::with_capacity(4 + 1 + 3 + id.len() + scene.len() + node.len() + TAG_LEN);
    out.extend_from_slice(MAGIC);
    out.push(NUDGE);
    for part in [id, scene, node] {
        out.push(len(part)?);
        out.extend_from_slice(part);
    }
    let tag = hmac::sign(key, &out);
    out.extend_from_slice(tag.as_ref());
    Some(out)
}

/// What a datagram is.
#[derive(Debug, PartialEq)]
enum Decoded {
    /// Well-formed and correctly signed: the sender and counter.
    Notice(String, i64),
    /// A nudge: the sender, scene and node.
    Nudge(String, String, String),
    /// Correctly signed, another format.
    OtherFormat,
    Refused,
}

fn decode(key: &hmac::Key, datagram: &[u8]) -> Decoded {
    let Some(at) = datagram.len().checked_sub(TAG_LEN) else {
        return Decoded::Refused;
    };
    let (body, tag) = datagram.split_at(at);
    if hmac::verify(key, body, tag).is_err() {
        return Decoded::Refused;
    }
    match body.strip_prefix(MAGIC).and_then(|rest| rest.split_first()) {
        Some((&FORMAT, rest)) => match notice(rest) {
            Some((sender, version)) => Decoded::Notice(sender, version),
            None => Decoded::Refused,
        },
        Some((&NUDGE, rest)) => match nudge(rest) {
            Some((sender, scene, node)) => Decoded::Nudge(sender, scene, node),
            None => Decoded::Refused,
        },
        Some(_) => Decoded::OtherFormat,
        None => Decoded::Refused,
    }
}

/// Format 1 after its byte: the counter and the sender.
fn notice(rest: &[u8]) -> Option<(String, i64)> {
    let (version, rest) = rest.split_at_checked(8)?;
    let version = i64::from_be_bytes(version.try_into().ok()?);
    let (&len, id) = rest.split_first()?;
    if id.len() != usize::from(len) {
        return None;
    }
    Some((String::from_utf8(id.to_vec()).ok()?, version))
}

/// Format 2 after its byte: the sender, scene and node.
fn nudge(mut rest: &[u8]) -> Option<(String, String, String)> {
    let mut parts = Vec::with_capacity(3);
    for _ in 0..3 {
        let (&len, tail) = rest.split_first()?;
        let (part, tail) = tail.split_at_checked(usize::from(len))?;
        parts.push(String::from_utf8(part.to_vec()).ok()?);
        rest = tail;
    }
    if !rest.is_empty() {
        return None;
    }
    let node = parts.pop()?;
    let scene = parts.pop()?;
    Some((parts.pop()?, scene, node))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const SECRET: &[u8] = b"0123456789abcdef";

    #[test]
    fn datagrams_round_trip_and_tampering_is_refused() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, SECRET);
        let datagram = encode(&key, "node-1", 42);
        assert_eq!(
            decode(&key, &datagram),
            Decoded::Notice("node-1".into(), 42)
        );
        let other = hmac::Key::new(hmac::HMAC_SHA256, b"another secret, 16+");
        assert_eq!(
            decode(&other, &datagram),
            Decoded::Refused,
            "another cluster's secret"
        );
        for i in 0..datagram.len() {
            let mut bad = datagram.clone();
            bad[i] ^= 1;
            assert_eq!(decode(&key, &bad), Decoded::Refused, "byte {i} flipped");
        }
        assert_eq!(
            decode(&key, &datagram[..datagram.len() - 1]),
            Decoded::Refused
        );
        assert_eq!(decode(&key, b""), Decoded::Refused);
    }

    #[test]
    fn nudges_round_trip_and_tampering_is_refused() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, SECRET);
        let datagram = encode_nudge(&key, "node-1", "scene-a", "node-b").unwrap();
        assert_eq!(
            decode(&key, &datagram),
            Decoded::Nudge("node-1".into(), "scene-a".into(), "node-b".into())
        );
        for i in 0..datagram.len() {
            let mut bad = datagram.clone();
            bad[i] ^= 1;
            assert_eq!(decode(&key, &bad), Decoded::Refused, "byte {i} flipped");
        }
        let other = hmac::Key::new(hmac::HMAC_SHA256, b"another secret, 16+");
        assert_eq!(decode(&other, &datagram), Decoded::Refused);
    }

    /// A newer version's format, signed: a change, not a forgery.
    #[test]
    fn a_signed_datagram_of_another_format_is_a_change() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, SECRET);
        let mut newer = MAGIC.to_vec();
        newer.push(9);
        newer.extend_from_slice(b"whatever format 9 carries, of any length");
        let tag = hmac::sign(&key, &newer);
        newer.extend_from_slice(tag.as_ref());
        assert_eq!(decode(&key, &newer), Decoded::OtherFormat);
        let other = hmac::Key::new(hmac::HMAC_SHA256, b"another secret, 16+");
        assert_eq!(decode(&other, &newer), Decoded::Refused);
    }

    #[tokio::test]
    async fn notices_reach_members_and_strangers_are_refused() {
        let local = "127.0.0.1:0".parse().unwrap();
        let a = Gossip::bind(local, SECRET, "a").await.unwrap();
        let b = Gossip::bind(local, SECRET, "b").await.unwrap();
        let stranger = Gossip::bind(local, b"not the cluster's secret", "x")
            .await
            .unwrap();
        let to_b = vec![b.local_addr().unwrap().to_string()];
        assert!(a.announce(7, &to_b).await.is_empty());
        let got = tokio::time::timeout(Duration::from_secs(5), b.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            got,
            Received::Notice {
                sender: "a".into(),
                version: 7
            }
        );
        stranger.announce(8, &to_b).await;
        let got = tokio::time::timeout(Duration::from_secs(5), b.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, Received::Refused(stranger.local_addr().unwrap()));
        // Its own notices are skipped.
        let to_a = vec![a.local_addr().unwrap().to_string()];
        a.announce(9, &to_a).await;
        b.announce(10, &to_a).await;
        let got = tokio::time::timeout(Duration::from_secs(5), a.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            got,
            Received::Notice {
                sender: "b".into(),
                version: 10
            }
        );
    }
}
