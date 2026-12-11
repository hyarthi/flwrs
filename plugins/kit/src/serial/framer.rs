//! Cuts the byte stream into messages by the packet's framing. Bytes come in
//! as they're read; complete messages come out. A binary message that fails
//! its checks (length out of range, bad checksum) is corrupt: it's reported,
//! and the framer looks for the next start one byte further on.

use super::packet::{Binary, Counts, Delimited, Framing, MessageSize};
use memchr::memmem;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub enum Item {
    Message(Vec<u8>),
    /// Bytes thrown away, and why.
    Corrupt {
        bytes: usize,
        reason: &'static str,
    },
}

pub struct Framer {
    framing: Framing,
    buf: Vec<u8>,
    /// When the last bytes came in.
    last: Option<Instant>,
    scan: Scan,
}

/// Lines and delimited messages: what earlier reads found out about `buf`.
#[derive(Default)]
struct Scan {
    /// Where the next search for an end starts: `buf` before it was searched
    /// already and holds no end. Each read then searches only its new bytes
    /// (and the last `end.len() - 1` before them, for an end split across
    /// reads), not the whole message. (`memmem` finds an end with SIMD.)
    from: usize,
    /// The beginning of an overlong line (or delimited message without start
    /// bytes) was dropped, so the rest of it, up to its end, goes too.
    overlong: bool,
}

impl Framer {
    pub fn new(framing: Framing) -> Self {
        Self {
            framing,
            buf: Vec::new(),
            last: None,
            scan: Scan::default(),
        }
    }

    /// How long the reader may wait for bytes before calling `idle`.
    pub fn tick(&self) -> Duration {
        match &self.framing {
            Framing::Idle { gap, .. } => (*gap / 2).max(Duration::from_millis(1)),
            _ => Duration::from_millis(100),
        }
    }

    /// Takes bytes read at `now`; returns what they complete.
    pub fn push(&mut self, bytes: &[u8], now: Instant) -> Vec<Item> {
        let mut out = Vec::new();
        if bytes.is_empty() {
            return out;
        }
        // A binary message that stalled is dropped before new bytes join it.
        if let (Some(timeout), Some(last)) = (frame_timeout(&self.framing), self.last)
            && !self.buf.is_empty()
            && now.duration_since(last) >= timeout
        {
            out.push(Item::Corrupt {
                bytes: self.buf.len(),
                reason: "a message stopped part-way",
            });
            self.buf.clear();
            self.scan = Scan::default();
        }
        // An idle-framed message ends at a gap, also one seen only now.
        if let (Framing::Idle { gap, .. }, Some(last)) = (&self.framing, self.last)
            && !self.buf.is_empty()
            && now.duration_since(last) >= *gap
        {
            out.push(Item::Message(std::mem::take(&mut self.buf)));
        }
        self.last = Some(now);
        self.buf.extend_from_slice(bytes);
        match &self.framing {
            Framing::Idle { max_size, .. } => {
                while self.buf.len() >= *max_size {
                    let rest = self.buf.split_off(*max_size);
                    out.push(Item::Message(std::mem::replace(&mut self.buf, rest)));
                }
            }
            Framing::Lines {
                delimiter,
                strip_cr,
                skip_empty,
                max_size,
            } => lines(
                &mut self.buf,
                &mut self.scan,
                delimiter,
                *strip_cr,
                *skip_empty,
                *max_size,
                &mut out,
            ),
            Framing::Binary(b) => binary(&mut self.buf, b, &mut out),
            Framing::Delimited(d) => delimited(&mut self.buf, &mut self.scan, d, &mut out),
        }
        out
    }

    /// No bytes for a while: ends an idle-framed message after its gap, and
    /// drops a stalled binary one.
    pub fn idle(&mut self, now: Instant) -> Vec<Item> {
        let Some(last) = self.last else {
            return Vec::new();
        };
        if self.buf.is_empty() {
            return Vec::new();
        }
        let quiet = now.duration_since(last);
        match &self.framing {
            Framing::Idle { gap, .. } if quiet >= *gap => {
                vec![Item::Message(std::mem::take(&mut self.buf))]
            }
            f if frame_timeout(f).is_some_and(|t| quiet >= t) => {
                self.scan = Scan::default();
                let bytes = std::mem::take(&mut self.buf).len();
                vec![Item::Corrupt {
                    bytes,
                    reason: "a message stopped part-way",
                }]
            }
            _ => Vec::new(),
        }
    }

    /// The port was closed: whatever was pending is dropped.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.last = None;
        self.scan = Scan::default();
    }
}

fn frame_timeout(framing: &Framing) -> Option<Duration> {
    match framing {
        Framing::Binary(b) => Some(b.frame_timeout),
        Framing::Delimited(d) => Some(d.frame_timeout),
        _ => None,
    }
}

/// Where a search for `end` resumes once `buf` (from `from` on) was searched
/// without finding it: the last `end.len() - 1` bytes may be its first part.
fn resume_at(buf: &[u8], from: usize, end: &[u8]) -> usize {
    buf.len().saturating_sub(end.len() - 1).max(from)
}

fn lines(
    buf: &mut Vec<u8>,
    scan: &mut Scan,
    delimiter: &[u8],
    strip_cr: bool,
    skip_empty: bool,
    max_size: usize,
    out: &mut Vec<Item>,
) {
    let mut start = 0;
    // Only the first search can skip what an earlier read searched.
    let mut skip = std::mem::take(&mut scan.from);
    while let Some(at) = memmem::find(&buf[start + skip..], delimiter) {
        let at = at + skip;
        skip = 0;
        let mut line = &buf[start..start + at];
        start += at + delimiter.len();
        if std::mem::take(&mut scan.overlong) {
            out.push(Item::Corrupt {
                bytes: at + delimiter.len(),
                reason: "a line longer than max_size",
            });
            continue;
        }
        if strip_cr && line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.len() > max_size {
            out.push(Item::Corrupt {
                bytes: line.len(),
                reason: "a line longer than max_size",
            });
        } else if !(skip_empty && line.is_empty()) {
            out.push(Item::Message(line.to_vec()));
        }
    }
    buf.drain(..start);
    // A line that will be too long anyway: drop what's there, keep looking
    // for the delimiter (the rest of the line is dropped when it comes).
    if buf.len() > max_size + delimiter.len() {
        let keep = delimiter.len() - 1;
        let dropped = buf.len() - keep;
        buf.drain(..dropped);
        scan.overlong = true;
        out.push(Item::Corrupt {
            bytes: dropped,
            reason: "a line longer than max_size",
        });
    }
    scan.from = resume_at(buf, 0, delimiter);
}

/// The message's total size once enough of it is in, `Err` if it can't be one.
fn total_size(b: &Binary, buf: &[u8]) -> Option<Result<usize, &'static str>> {
    match &b.size {
        MessageSize::Fixed(n) => Some(Ok(*n)),
        MessageSize::Length {
            offset,
            int,
            counts,
            extra,
        } => {
            let end = offset + int.bytes;
            let bytes = buf.get(*offset..end)?;
            let value = if int.little {
                bytes
                    .iter()
                    .rev()
                    .fold(0u64, |a, b| (a << 8) | u64::from(*b))
            } else {
                bytes.iter().fold(0u64, |a, b| (a << 8) | u64::from(*b))
            };
            let base = match counts {
                Counts::Rest => end as i64,
                Counts::Message => 0,
            };
            let total = base + value as i64 + extra;
            let min = (end + b.checksum.map_or(0, |c| c.algorithm.size()) + b.end.len()) as i64;
            Some(if total < min.max(1) || total > b.max_size as i64 {
                Err("a length out of range")
            } else {
                Ok(total as usize)
            })
        }
    }
}

fn binary(buf: &mut Vec<u8>, b: &Binary, out: &mut Vec<Item>) {
    let mut skipped = 0;
    loop {
        // Find the start.
        if !b.sync.is_empty() {
            match memmem::find(buf, &b.sync) {
                Some(0) => {}
                Some(at) => {
                    buf.drain(..at);
                    skipped += at;
                }
                None => {
                    let keep = (b.sync.len() - 1).min(buf.len());
                    let drop = buf.len() - keep;
                    // Keep a partial sync at the end (it may complete).
                    let partial = (1..=keep)
                        .rev()
                        .find(|n| b.sync.starts_with(&buf[buf.len() - n..]))
                        .unwrap_or(0);
                    let drop = drop + (keep - partial);
                    buf.drain(..drop);
                    skipped += drop;
                    break;
                }
            }
        }
        let total = match total_size(b, buf) {
            None => break,
            Some(Ok(n)) => n,
            Some(Err(reason)) => {
                corrupt(buf, &mut skipped, reason, out);
                continue;
            }
        };
        if buf.len() < total {
            break;
        }
        let message = &buf[..total];
        if !message.ends_with(&b.end) {
            corrupt(buf, &mut skipped, "a message without its end bytes", out);
            continue;
        }
        if let Some(c) = b.checksum {
            let from = if c.include_sync { 0 } else { b.sync.len() };
            let checked = &message[..total - b.end.len()];
            if !c.algorithm.verify(checked, from, c.endian) {
                corrupt(buf, &mut skipped, "a bad checksum", out);
                continue;
            }
        }
        if skipped > 0 {
            out.push(Item::Corrupt {
                bytes: skipped,
                reason: "bytes before a message's start",
            });
            skipped = 0;
        }
        out.push(Item::Message(buf.drain(..total).collect()));
    }
    if skipped > 0 {
        out.push(Item::Corrupt {
            bytes: skipped,
            reason: "bytes before a message's start",
        });
    }
}

/// Finds the start (if any) in `buf`, dropping what's before it; `false` when
/// there's none yet (a partial start at the end is kept).
fn seek_start(buf: &mut Vec<u8>, start: &[u8], skipped: &mut usize) -> bool {
    if start.is_empty() {
        return true;
    }
    match memmem::find(buf, start) {
        Some(at) => {
            buf.drain(..at);
            *skipped += at;
            true
        }
        None => {
            let keep = (start.len() - 1).min(buf.len());
            let partial = (1..=keep)
                .rev()
                .find(|n| start.starts_with(&buf[buf.len() - n..]))
                .unwrap_or(0);
            let drop = buf.len() - partial;
            buf.drain(..drop);
            *skipped += drop;
            false
        }
    }
}

fn delimited(buf: &mut Vec<u8>, scan: &mut Scan, d: &Delimited, out: &mut Vec<Item>) {
    let mut skipped = 0;
    // What an earlier read searched holds only while the message's start
    // stays where it was: the first search, with nothing dropped before it.
    let mut skip = std::mem::take(&mut scan.from);
    loop {
        let len = buf.len();
        if !seek_start(buf, &d.start, &mut skipped) {
            break;
        }
        if buf.len() != len {
            skip = 0;
        }
        let from = d.start.len().max(skip);
        skip = 0;
        let Some(at) = memmem::find(&buf[from..], &d.end) else {
            if buf.len() > d.max_size {
                // Too long to be a message: look for the next start.
                if d.start.is_empty() {
                    let dropped = buf.len() - (d.end.len() - 1);
                    buf.drain(..dropped);
                    scan.overlong = true;
                    out.push(Item::Corrupt {
                        bytes: dropped,
                        reason: "a message longer than max_size",
                    });
                } else {
                    corrupt(buf, &mut skipped, "a message longer than max_size", out);
                    continue;
                }
            }
            scan.from = resume_at(buf, d.start.len(), &d.end);
            break;
        };
        let total = from + at + d.end.len();
        if std::mem::take(&mut scan.overlong) {
            buf.drain(..total);
            out.push(Item::Corrupt {
                bytes: total,
                reason: "a message longer than max_size",
            });
            continue;
        }
        let message = &buf[..total];
        let reason = if total > d.max_size {
            Some("a message longer than max_size")
        } else if let Some(c) = d.checksum {
            let skip = if c.include_sync { 0 } else { d.start.len() };
            let size = c.algorithm.size();
            let checked = &message[..total - d.end.len()];
            (checked.len() < skip + size || !c.algorithm.verify(checked, skip, c.endian))
                .then_some("a bad checksum")
        } else {
            None
        };
        if let Some(reason) = reason {
            if d.start.is_empty() {
                // No start to search for: the whole message goes.
                if skipped > 0 {
                    out.push(Item::Corrupt {
                        bytes: skipped,
                        reason: "bytes before a message's start",
                    });
                    skipped = 0;
                }
                buf.drain(..total);
                out.push(Item::Corrupt {
                    bytes: total,
                    reason,
                });
            } else {
                corrupt(buf, &mut skipped, reason, out);
            }
            continue;
        }
        if skipped > 0 {
            out.push(Item::Corrupt {
                bytes: skipped,
                reason: "bytes before a message's start",
            });
            skipped = 0;
        }
        out.push(Item::Message(buf.drain(..total).collect()));
    }
    if skipped > 0 {
        out.push(Item::Corrupt {
            bytes: skipped,
            reason: "bytes before a message's start",
        });
    }
}

/// Reports a corrupt message and moves one byte on, to look for the next start.
fn corrupt(buf: &mut Vec<u8>, skipped: &mut usize, reason: &'static str, out: &mut Vec<Item>) {
    if *skipped > 0 {
        out.push(Item::Corrupt {
            bytes: *skipped,
            reason: "bytes before a message's start",
        });
        *skipped = 0;
    }
    out.push(Item::Corrupt { bytes: 1, reason });
    buf.drain(..1);
}

#[cfg(test)]
mod tests {
    use super::super::packet::Packet;
    use super::*;
    use serde_json::json;

    const GY: [u8; 9] = [0x5A, 0x5A, 0x45, 0x04, 0x09, 0x74, 0x0A, 0x6B, 0xEF];

    fn framer(framing: serde_json::Value) -> Framer {
        Framer::new(
            Packet::parse(&json!({ "framing": framing }))
                .unwrap()
                .framing,
        )
    }

    fn gy() -> Framer {
        framer(json!({"type": "binary", "sync": "5A 5A",
            "length": {"at": 1, "type": "u1", "extra": 1},
            "checksum": {"algorithm": "sum8"}, "max_size": 32}))
    }

    fn messages(items: &[Item]) -> Vec<&[u8]> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Message(m) => Some(m.as_slice()),
                Item::Corrupt { .. } => None,
            })
            .collect()
    }

    #[test]
    fn binary_messages_byte_by_byte_and_in_bulk() {
        let now = Instant::now();
        let mut f = gy();
        let mut got = Vec::new();
        for b in GY.iter().chain(GY.iter()) {
            got.extend(f.push(&[*b], now));
        }
        assert_eq!(
            got,
            [Item::Message(GY.to_vec()), Item::Message(GY.to_vec())]
        );
        let stream: Vec<u8> = GY.repeat(3);
        assert_eq!(messages(&gy().push(&stream, now)).len(), 3);
    }

    #[test]
    fn resyncs_after_garbage_and_bad_checksums() {
        let now = Instant::now();
        let mut bad = GY;
        bad[8] ^= 1;
        let mut stream = vec![0x00, 0x5A, 0x13];
        stream.extend(bad);
        stream.extend([0x5A]); // a lone sync byte
        stream.extend(GY);
        let items = gy().push(&stream, now);
        assert_eq!(messages(&items), [GY.as_slice()]);
        assert!(items.contains(&Item::Corrupt {
            bytes: 1,
            reason: "a bad checksum"
        }));
        // A length out of range: the 0xFF length can't fit max_size.
        let mut f = gy();
        let mut stream = vec![0x5A, 0x5A, 0x45, 0xFF];
        stream.extend(GY);
        let items = f.push(&stream, now);
        assert_eq!(messages(&items), [GY.as_slice()]);
    }

    #[test]
    fn a_stalled_message_is_dropped() {
        let t0 = Instant::now();
        let mut f = gy();
        assert!(f.push(&GY[..5], t0).is_empty());
        assert!(f.idle(t0 + Duration::from_millis(500)).is_empty());
        let items = f.idle(t0 + Duration::from_secs(1));
        assert_eq!(
            items,
            [Item::Corrupt {
                bytes: 5,
                reason: "a message stopped part-way"
            }]
        );
        // And the next one is whole again.
        assert_eq!(
            messages(&f.push(&GY, t0 + Duration::from_secs(2))),
            [GY.as_slice()]
        );
        // A stall noticed only when the next bytes come.
        let mut f = gy();
        f.push(&GY[..5], t0);
        let items = f.push(&GY, t0 + Duration::from_secs(3));
        assert_eq!(messages(&items), [GY.as_slice()]);
    }

    #[test]
    fn fixed_size_without_sync_and_a_crc() {
        // Modbus-like: 8 bytes, CRC-16/MODBUS at the end.
        let now = Instant::now();
        let mut f =
            framer(json!({"type": "binary", "size": 8, "checksum": {"algorithm": "crc16_modbus"}}));
        let request = [0x01, 0x03, 0x00, 0x00, 0x00, 0x01, 0x84, 0x0A];
        let mut stream = vec![0x07];
        stream.extend(request);
        assert_eq!(messages(&f.push(&stream, now)), [request.as_slice()]);
    }

    #[test]
    fn length_counting_the_whole_message_little_endian() {
        let now = Instant::now();
        let mut f = framer(json!({"type": "binary", "sync": "AA",
            "length": {"at": 0, "type": "u2le", "counts": "message"}}));
        let m = [0xAA, 0x05, 0x00, 0x01, 0x02];
        assert_eq!(messages(&f.push(&m, now)), [m.as_slice()]);
    }

    #[test]
    fn lines() {
        let now = Instant::now();
        let mut f = framer(json!({"type": "lines", "max_size": 8}));
        let items = f.push(b"T=21.5\r\n\nT=21", now);
        assert_eq!(messages(&items), [b"T=21.5".as_slice()]);
        let items = f.push(b".6\n0123456789\nok\n", now);
        assert_eq!(messages(&items), [b"T=21.6".as_slice(), b"ok".as_slice()]);
        assert!(items.iter().any(|i| matches!(i, Item::Corrupt { .. })));
        // A delimiter of two bytes, split across reads.
        let mut f = framer(json!({"type": "lines", "delimiter": "\r\n", "strip_cr": false}));
        assert!(messages(&f.push(b"a\r", now)).is_empty());
        assert_eq!(
            messages(&f.push(b"\nb\r\n", now)),
            [b"a".as_slice(), b"b".as_slice()]
        );
    }

    /// Each read searches only its new bytes for an end: cutting the stream
    /// anywhere (an end split across reads included) gives the same messages.
    #[test]
    fn reads_of_any_size_give_the_same_messages() {
        let now = Instant::now();
        let cases = [
            (
                json!({"type": "lines", "delimiter": "\r\n", "strip_cr": false, "max_size": 12}),
                b"T=21.5\r\nT=21.6\r\n\r\nmuch too long a line\r\nok\r\r\n\r".to_vec(),
            ),
            (
                json!({"type": "delimited", "end": "FF FF FF", "max_size": 8}),
                vec![
                    0x65, 0xFF, 0xFF, 0x00, 0xFF, 0xFF, 0xFF, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0xFF,
                    0xFF, 0xFF, 0x71, 0xFF, 0xFF, 0xFF, 0xFF,
                ],
            ),
            (
                json!({"type": "delimited", "start": "02 02", "end": "03 03", "max_size": 10}),
                vec![
                    0x00, 0x02, 0x02, 0x41, 0x03, 0x42, 0x03, 0x03, 0x02, 0x02, 0x02, 0x02, 0x43,
                    0x03, 0x03, 0x02, 0x02, 1, 2, 3, 4, 5, 6, 7, 8, 0x02, 0x02, 0x44, 0x03, 0x03,
                    0x02,
                ],
            ),
        ];
        for (framing, stream) in cases {
            let run = |sizes: &mut dyn Iterator<Item = usize>| {
                let mut f = framer(framing.clone());
                let mut got = Vec::new();
                let mut rest = stream.as_slice();
                while !rest.is_empty() {
                    let n = sizes.next().unwrap().min(rest.len());
                    got.extend(f.push(&rest[..n], now));
                    rest = &rest[n..];
                }
                got.into_iter()
                    .filter_map(|i| match i {
                        Item::Message(m) => Some(m),
                        Item::Corrupt { .. } => None,
                    })
                    .collect::<Vec<_>>()
            };
            let whole = run(&mut std::iter::repeat(usize::MAX));
            assert!(whole.len() >= 2, "{framing}: {whole:?}");
            assert_eq!(
                run(&mut std::iter::repeat(1)),
                whole,
                "{framing}: byte by byte"
            );
            for first in 1..4 {
                let mut sizes = std::iter::once(first).chain([2, 3, 1, 5].into_iter().cycle());
                assert_eq!(run(&mut sizes), whole, "{framing}: chunks after {first}");
            }
        }
    }

    #[test]
    fn delimited_messages() {
        let now = Instant::now();
        // VISCA-like: ends at FF, no start.
        let mut f = framer(json!({"type": "delimited", "end": "FF"}));
        let items = f.push(&[0x90, 0x41, 0xFF, 0x90], now);
        assert_eq!(messages(&items), [[0x90, 0x41, 0xFF].as_slice()]);
        assert_eq!(
            messages(&f.push(&[0x51, 0xFF], now)),
            [[0x90, 0x51, 0xFF].as_slice()]
        );
        // Nextion-like: three FFs, split across reads.
        let mut f = framer(json!({"type": "delimited", "end": "FF FF FF"}));
        assert!(f.push(&[0x65, 0x00, 0xFF, 0xFF], now).is_empty());
        assert_eq!(
            messages(&f.push(&[0xFF], now)),
            [[0x65, 0x00, 0xFF, 0xFF, 0xFF].as_slice()]
        );
        // A start, an end and a checksum over what's between.
        let mut f = framer(json!({"type": "delimited", "start": "02", "end": "03",
            "checksum": {"algorithm": "xor8", "include_sync": false}}));
        let items = f.push(&[0x00, 0x02, 0x41, 0x42, 0x07, 0x03], now);
        assert!(messages(&items).is_empty());
        assert!(items.iter().any(|i| matches!(
            i,
            Item::Corrupt {
                reason: "a bad checksum",
                ..
            }
        )));
        let items = f.push(&[0x02, 0x41, 0x40, 0x01, 0x03], now);
        assert_eq!(
            messages(&items),
            [[0x02, 0x41, 0x40, 0x01, 0x03].as_slice()]
        );
    }

    #[test]
    fn binary_end_bytes() {
        let now = Instant::now();
        // Enttec DMX USB Pro: 7E label len(le) data E7.
        let mut f = framer(json!({"type": "binary", "sync": "7E",
            "length": {"at": 1, "type": "u2le", "extra": 1}, "end": "E7"}));
        let m = [0x7E, 0x06, 0x02, 0x00, 0x00, 0xFF, 0xE7];
        assert_eq!(messages(&f.push(&m, now)), [m.as_slice()]);
        let mut bad = m;
        bad[6] = 0x00;
        let mut stream = bad.to_vec();
        stream.extend(m);
        assert_eq!(messages(&f.push(&stream, now)), [m.as_slice()]);
    }

    #[test]
    fn idle_gaps() {
        let t0 = Instant::now();
        let mut f = framer(json!({"type": "idle", "gap_ms": 20, "max_size": 4}));
        assert!(f.push(b"ab", t0).is_empty());
        assert!(f.idle(t0 + Duration::from_millis(10)).is_empty());
        assert!(f.push(b"c", t0 + Duration::from_millis(15)).is_empty());
        assert_eq!(
            f.idle(t0 + Duration::from_millis(40)),
            [Item::Message(b"abc".to_vec())]
        );
        // A gap noticed when the next bytes come.
        assert!(f.push(b"de", t0 + Duration::from_millis(50)).is_empty());
        assert_eq!(
            messages(&f.push(b"f", t0 + Duration::from_millis(80))),
            [b"de".as_slice()]
        );
        // max_size cuts a long burst.
        let mut f = framer(json!({"type": "idle", "gap_ms": 20, "max_size": 4}));
        assert_eq!(messages(&f.push(b"123456", t0)), [b"1234".as_slice()]);
    }
}
