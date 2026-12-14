//! Global transaction ids: what a replica has, so any server holding those
//! transactions can send the rest (a failover, another replica).
//!
//! - MySQL: `uuid:n`, the set of them per source server (and tag, 8.4+) as
//!   ranges: `3e11fa47-…:1-5:7,…` (`gtid_executed`).
//! - MariaDB: `domain-server-seq`, the last one per replication domain:
//!   `0-1-368,1-2-5` (`gtid_binlog_pos`, `@slave_connect_state`).

use std::collections::BTreeMap;
use std::fmt;

/// A set of transactions, in either server's form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gtids {
    /// Per source (`uuid`, or `uuid:tag`): inclusive ranges, sorted and
    /// merged.
    Mysql(BTreeMap<String, Vec<(u64, u64)>>),
    /// Per domain: (server, sequence number) of its last transaction.
    Mariadb(BTreeMap<u32, (u32, u64)>),
}

/// One transaction's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gtid {
    Mysql { source: String, gno: u64 },
    Mariadb { domain: u32, server: u32, seq: u64 },
}

impl Gtids {
    /// MySQL's text form (`gtid_executed`; spaces and new lines allowed).
    pub fn parse_mysql(text: &str) -> Result<Gtids, String> {
        let mut out: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
        let bad = |what: &str| format!("GTID set {text:?}: {what}");
        for part in text.split(',') {
            let part: String = part.chars().filter(|c| !c.is_whitespace()).collect();
            if part.is_empty() {
                continue;
            }
            let mut pieces = part.split(':');
            let uuid = pieces.next().unwrap_or_default().to_ascii_lowercase();
            if uuid.len() != 36 || !uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
                return Err(bad("a source's uuid"));
            }
            let mut source = uuid.clone();
            for piece in pieces {
                if piece.starts_with(|c: char| c.is_ascii_digit()) {
                    let (a, b) = match piece.split_once('-') {
                        Some((a, b)) => (a, b),
                        None => (piece, piece),
                    };
                    let (a, b): (u64, u64) = (
                        a.parse().map_err(|_| bad("a range"))?,
                        b.parse().map_err(|_| bad("a range"))?,
                    );
                    if a == 0 || a > b {
                        return Err(bad("a range"));
                    }
                    add_range(out.entry(source.clone()).or_default(), a, b);
                } else if !piece.is_empty()
                    && piece
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                {
                    source = format!("{uuid}:{piece}");
                } else {
                    return Err(bad("a tag"));
                }
            }
        }
        Ok(Gtids::Mysql(out))
    }

    /// MariaDB's text form (`gtid_binlog_pos`).
    pub fn parse_mariadb(text: &str) -> Result<Gtids, String> {
        let mut out = BTreeMap::new();
        for part in text.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let numbers: Vec<&str> = part.split('-').collect();
            let [d, s, n] = numbers[..] else {
                return Err(format!("GTID position {text:?}"));
            };
            let bad = |_| format!("GTID position {text:?}");
            out.insert(
                d.parse().map_err(bad)?,
                (s.parse().map_err(bad)?, n.parse().map_err(bad)?),
            );
        }
        Ok(Gtids::Mariadb(out))
    }

    /// Text in the server's own form, as `parse_*` reads it.
    pub fn parse(text: &str, mariadb: bool) -> Result<Gtids, String> {
        if mariadb {
            Gtids::parse_mariadb(text)
        } else {
            Gtids::parse_mysql(text)
        }
    }

    /// Adds a transaction (one of the other server kind is refused).
    pub fn add(&mut self, gtid: &Gtid) -> Result<(), String> {
        match (self, gtid) {
            (Gtids::Mysql(set), Gtid::Mysql { source, gno }) => {
                add_range(set.entry(source.clone()).or_default(), *gno, *gno);
                Ok(())
            }
            (
                Gtids::Mariadb(pos),
                Gtid::Mariadb {
                    domain,
                    server,
                    seq,
                },
            ) => {
                pos.insert(*domain, (*server, *seq));
                Ok(())
            }
            _ => Err("a GTID of the other server kind".into()),
        }
    }

    /// MySQL: the sources and their ranges, end exclusive (for
    /// `COM_BINLOG_DUMP_GTID`).
    pub fn mysql_sources(&self) -> Vec<String> {
        match self {
            Gtids::Mysql(set) => set
                .iter()
                .map(|(source, ranges)| {
                    let mut s = source.clone();
                    for (a, b) in ranges {
                        if a == b {
                            s.push_str(&format!(":{a}"));
                        } else {
                            s.push_str(&format!(":{a}-{b}"));
                        }
                    }
                    s
                })
                .collect(),
            Gtids::Mariadb(_) => vec![],
        }
    }
}

/// `ranges` with `a..=b` added, kept sorted and merged.
fn add_range(ranges: &mut Vec<(u64, u64)>, a: u64, b: u64) {
    ranges.push((a, b));
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for &(a, b) in ranges.iter() {
        match merged.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    *ranges = merged;
}

impl fmt::Display for Gtids {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Gtids::Mysql(_) => write!(f, "{}", self.mysql_sources().join(",")),
            Gtids::Mariadb(pos) => {
                let parts: Vec<String> = pos
                    .iter()
                    .map(|(d, (s, n))| format!("{d}-{s}-{n}"))
                    .collect();
                write!(f, "{}", parts.join(","))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "3e11fa47-71ca-11e1-9e33-c80aa9429562";
    const B: &str = "5fde7b10-f6cf-11f1-a5c7-6279e1e6e3b1";

    #[test]
    fn mysql_sets() {
        let mut set = Gtids::parse_mysql(&format!("{B}:1-3,\n{A}:1-5:7:9-10")).unwrap();
        assert_eq!(set.to_string(), format!("{A}:1-5:7:9-10,{B}:1-3"));
        for gno in [6, 8, 11] {
            set.add(&Gtid::Mysql {
                source: A.into(),
                gno,
            })
            .unwrap();
        }
        set.add(&Gtid::Mysql {
            source: format!("{B}:etl"),
            gno: 1,
        })
        .unwrap();
        assert_eq!(set.to_string(), format!("{A}:1-11,{B}:1-3,{B}:etl:1"));
        assert_eq!(
            Gtids::parse_mysql(&format!("{A}:1-2:etl:4"))
                .unwrap()
                .to_string(),
            format!("{A}:1-2,{A}:etl:4")
        );
        assert_eq!(Gtids::parse_mysql("").unwrap().to_string(), "");
        for bad in [
            "x:1",
            &format!("{A}:3-1"),
            &format!("{A}:0"),
            &format!("{A}:Bad"),
        ] {
            assert!(Gtids::parse_mysql(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mariadb_positions() {
        let mut pos = Gtids::parse_mariadb("1-2-5, 0-1-368").unwrap();
        assert_eq!(pos.to_string(), "0-1-368,1-2-5");
        pos.add(&Gtid::Mariadb {
            domain: 0,
            server: 3,
            seq: 369,
        })
        .unwrap();
        assert_eq!(pos.to_string(), "0-3-369,1-2-5");
        assert!(Gtids::parse_mariadb("0-1").is_err());
        assert!(
            pos.add(&Gtid::Mysql {
                source: A.into(),
                gno: 1
            })
            .is_err()
        );
    }
}
