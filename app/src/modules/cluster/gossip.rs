//! Change notices between instances: one UDP datagram per member when
//! something changed, saying "the change counter is N now". Notices are
//! triggers only, never truth: a member that's behind re-reads the backbone,
//! and one that missed a notice catches up at its next periodic check. So a
//! lost, late, repeated or forged notice costs at most an extra read.
//!
//! Every datagram is signed with the cluster secret (HMAC-SHA256); unsigned
//! or wrongly signed ones are refused and counted.
//!
//! Layout: `FLWG` · version byte (1) · counter (i64, big-endian) · sender id
//! length (u8) · sender id · tag (32 bytes, over everything before it).

use aws_lc_rs::hmac;
use std::net::SocketAddr;
use tokio::net::UdpSocket;

const MAGIC: &[u8; 4] = b"FLWG";
const FORMAT: u8 = 1;
const TAG_LEN: usize = 32;
/// The largest datagram this format makes (an id is at most 128 bytes).
const MAX_LEN: usize = 4 + 1 + 8 + 1 + 255 + TAG_LEN;

/// A notice received.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Received {
    /// Signed by a member.
    Notice { sender: String, version: i64 },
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

    /// The next datagram (its own notices are skipped).
    pub(crate) async fn recv(&self) -> std::io::Result<Received> {
        let mut buf = [0u8; MAX_LEN + 1];
        loop {
            let (n, from) = self.socket.recv_from(&mut buf).await?;
            match decode(&self.key, &buf[..n]) {
                Some((sender, _)) if sender == self.me => continue,
                Some((sender, version)) => return Ok(Received::Notice { sender, version }),
                None => return Ok(Received::Refused(from)),
            }
        }
    }
}

fn encode(key: &hmac::Key, me: &str, version: i64) -> Vec<u8> {
    let id = &me.as_bytes()[..me.len().min(255)];
    let mut out = Vec::with_capacity(MAX_LEN);
    out.extend_from_slice(MAGIC);
    out.push(FORMAT);
    out.extend_from_slice(&version.to_be_bytes());
    out.push(id.len() as u8);
    out.extend_from_slice(id);
    let tag = hmac::sign(key, &out);
    out.extend_from_slice(tag.as_ref());
    out
}

/// The sender and counter of a well-formed, correctly signed datagram.
fn decode(key: &hmac::Key, datagram: &[u8]) -> Option<(String, i64)> {
    let (body, tag) = datagram.split_at_checked(datagram.len().checked_sub(TAG_LEN)?)?;
    hmac::verify(key, body, tag).ok()?;
    let rest = body.strip_prefix(MAGIC)?;
    let (&format, rest) = rest.split_first()?;
    if format != FORMAT {
        return None;
    }
    let (version, rest) = rest.split_at_checked(8)?;
    let version = i64::from_be_bytes(version.try_into().ok()?);
    let (&len, id) = rest.split_first()?;
    if id.len() != usize::from(len) {
        return None;
    }
    Some((String::from_utf8(id.to_vec()).ok()?, version))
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
        assert_eq!(decode(&key, &datagram), Some(("node-1".into(), 42)));
        let other = hmac::Key::new(hmac::HMAC_SHA256, b"another secret, 16+");
        assert_eq!(decode(&other, &datagram), None, "another cluster's secret");
        for i in 0..datagram.len() {
            let mut bad = datagram.clone();
            bad[i] ^= 1;
            assert_eq!(decode(&key, &bad), None, "byte {i} flipped");
        }
        assert_eq!(decode(&key, &datagram[..datagram.len() - 1]), None);
        assert_eq!(decode(&key, b""), None);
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
