//! The `pgoutput` logical replication messages (protocol version 1), as
//! the server writes them into the stream's WAL data: transactions' begin
//! and commit, relations (a table's columns and their types), and the rows
//! inserted, updated and deleted, and tables truncated. Values stay as the
//! server sent them (binary with `binary 'true'`): [`super::Changes`]
//! decodes them by the columns' types.

use bytes::{Buf, Bytes};

/// One message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Begin {
        /// The transaction's commit LSN.
        final_lsn: u64,
        /// Microseconds since 2000-01-01 (Postgres' epoch).
        commit_time: i64,
        xid: u32,
    },
    Commit {
        lsn: u64,
        /// Where the next transaction may start: what a consumer confirms.
        end_lsn: u64,
        commit_time: i64,
    },
    Relation(Relation),
    /// A type's name (sent before a relation uses a type that isn't
    /// built in).
    Type {
        oid: u32,
        namespace: String,
        name: String,
    },
    Insert {
        relation: u32,
        new: Tuple,
    },
    Update {
        relation: u32,
        /// The old row: its key (`K`, when the key changed) or the whole
        /// row (`O`, REPLICA IDENTITY FULL); none otherwise.
        old: Option<Old>,
        new: Tuple,
    },
    Delete {
        relation: u32,
        old: Old,
    },
    Truncate {
        relations: Vec<u32>,
        cascade: bool,
        restart_identity: bool,
    },
    Origin {
        lsn: u64,
        name: String,
    },
    /// A logical message (`pg_logical_emit_message`).
    Logical {
        transactional: bool,
        lsn: u64,
        prefix: String,
        content: Bytes,
    },
    /// A message this decoder doesn't know (newer protocol versions'),
    /// by its tag.
    Other(u8),
}

/// A table as the stream describes it (before its first change, and again
/// after it changes).
#[derive(Debug, Clone, PartialEq)]
pub struct Relation {
    pub id: u32,
    /// Empty for `pg_catalog`.
    pub namespace: String,
    pub name: String,
    /// `d` default (the primary key), `n` nothing, `f` full, `i` an index.
    pub replica_identity: u8,
    pub columns: Vec<RelationColumn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RelationColumn {
    /// Part of the replica identity (the key).
    pub key: bool,
    pub name: String,
    pub type_oid: u32,
    pub type_modifier: i32,
}

/// A row's old values.
#[derive(Debug, Clone, PartialEq)]
pub enum Old {
    /// Only the key columns are set (the others are null).
    Key(Tuple),
    /// The whole row.
    Full(Tuple),
}

impl Old {
    pub fn tuple(&self) -> &Tuple {
        match self {
            Old::Key(t) | Old::Full(t) => t,
        }
    }
}

/// A row's values, one per column of its relation.
pub type Tuple = Vec<Datum>;

#[derive(Debug, Clone, PartialEq)]
pub enum Datum {
    Null,
    /// A TOASTed value that didn't change (not sent).
    Unchanged,
    Text(Bytes),
    Binary(Bytes),
}

struct Cursor(Bytes);

impl Cursor {
    fn need(&self, n: usize, what: &str) -> Result<(), String> {
        if self.0.remaining() < n {
            Err(format!("pgoutput: {what} is cut short"))
        } else {
            Ok(())
        }
    }

    fn u8(&mut self, what: &str) -> Result<u8, String> {
        self.need(1, what)?;
        Ok(self.0.get_u8())
    }

    fn i16(&mut self, what: &str) -> Result<i16, String> {
        self.need(2, what)?;
        Ok(self.0.get_i16())
    }

    fn i32(&mut self, what: &str) -> Result<i32, String> {
        self.need(4, what)?;
        Ok(self.0.get_i32())
    }

    fn u32(&mut self, what: &str) -> Result<u32, String> {
        self.need(4, what)?;
        Ok(self.0.get_u32())
    }

    fn i64(&mut self, what: &str) -> Result<i64, String> {
        self.need(8, what)?;
        Ok(self.0.get_i64())
    }

    fn u64(&mut self, what: &str) -> Result<u64, String> {
        self.need(8, what)?;
        Ok(self.0.get_u64())
    }

    fn cstr(&mut self, what: &str) -> Result<String, String> {
        let end = self
            .0
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| format!("pgoutput: {what} has no end"))?;
        let s = String::from_utf8_lossy(&self.0[..end]).into_owned();
        self.0.advance(end + 1);
        Ok(s)
    }

    fn bytes(&mut self, n: usize, what: &str) -> Result<Bytes, String> {
        self.need(n, what)?;
        Ok(self.0.split_to(n))
    }

    fn tuple(&mut self) -> Result<Tuple, String> {
        let n = self.i16("a row")?;
        if n < 0 {
            return Err("pgoutput: a row with a negative column count".into());
        }
        (0..n)
            .map(|_| {
                Ok(match self.u8("a value")? {
                    b'n' => Datum::Null,
                    b'u' => Datum::Unchanged,
                    kind @ (b't' | b'b') => {
                        let len = self.i32("a value's length")?;
                        if len < 0 {
                            return Err("pgoutput: a value with a negative length".into());
                        }
                        let bytes = self.bytes(len as usize, "a value")?;
                        if kind == b't' {
                            Datum::Text(bytes)
                        } else {
                            Datum::Binary(bytes)
                        }
                    }
                    other => {
                        return Err(format!("pgoutput: a value of kind {:?}", other as char));
                    }
                })
            })
            .collect()
    }

    fn old(&mut self, kind: u8) -> Result<Old, String> {
        match kind {
            b'K' => Ok(Old::Key(self.tuple()?)),
            b'O' => Ok(Old::Full(self.tuple()?)),
            other => Err(format!("pgoutput: an old row of kind {:?}", other as char)),
        }
    }
}

/// Parses one message (an XLogData's data).
pub fn parse(data: Bytes) -> Result<Message, String> {
    let mut c = Cursor(data);
    let tag = c.u8("a message")?;
    Ok(match tag {
        b'B' => Message::Begin {
            final_lsn: c.u64("Begin")?,
            commit_time: c.i64("Begin")?,
            xid: c.u32("Begin")?,
        },
        b'C' => {
            let _flags = c.u8("Commit")?;
            Message::Commit {
                lsn: c.u64("Commit")?,
                end_lsn: c.u64("Commit")?,
                commit_time: c.i64("Commit")?,
            }
        }
        b'O' => Message::Origin {
            lsn: c.u64("Origin")?,
            name: c.cstr("Origin")?,
        },
        b'R' => {
            let id = c.u32("Relation")?;
            let namespace = c.cstr("Relation")?;
            let name = c.cstr("Relation")?;
            let replica_identity = c.u8("Relation")?;
            let n = c.i16("Relation")?;
            let columns = (0..n.max(0))
                .map(|_| {
                    Ok(RelationColumn {
                        key: c.u8("a column")? & 1 == 1,
                        name: c.cstr("a column")?,
                        type_oid: c.u32("a column")?,
                        type_modifier: c.i32("a column")?,
                    })
                })
                .collect::<Result<_, String>>()?;
            Message::Relation(Relation {
                id,
                namespace,
                name,
                replica_identity,
                columns,
            })
        }
        b'Y' => Message::Type {
            oid: c.u32("Type")?,
            namespace: c.cstr("Type")?,
            name: c.cstr("Type")?,
        },
        b'I' => {
            let relation = c.u32("Insert")?;
            match c.u8("Insert")? {
                b'N' => Message::Insert {
                    relation,
                    new: c.tuple()?,
                },
                other => return Err(format!("pgoutput: Insert with {:?}", other as char)),
            }
        }
        b'U' => {
            let relation = c.u32("Update")?;
            let mut kind = c.u8("Update")?;
            let old = if matches!(kind, b'K' | b'O') {
                let old = c.old(kind)?;
                kind = c.u8("Update")?;
                Some(old)
            } else {
                None
            };
            if kind != b'N' {
                return Err(format!("pgoutput: Update with {:?}", kind as char));
            }
            Message::Update {
                relation,
                old,
                new: c.tuple()?,
            }
        }
        b'D' => {
            let relation = c.u32("Delete")?;
            let kind = c.u8("Delete")?;
            Message::Delete {
                relation,
                old: c.old(kind)?,
            }
        }
        b'T' => {
            let n = c.u32("Truncate")?;
            let options = c.u8("Truncate")?;
            let relations = (0..n)
                .map(|_| c.u32("Truncate"))
                .collect::<Result<_, _>>()?;
            Message::Truncate {
                relations,
                cascade: options & 1 != 0,
                restart_identity: options & 2 != 0,
            }
        }
        b'M' => {
            let flags = c.u8("Message")?;
            let lsn = c.u64("Message")?;
            let prefix = c.cstr("Message")?;
            let len = c.u32("Message")? as usize;
            Message::Logical {
                transactional: flags & 1 != 0,
                lsn,
                prefix,
                content: c.bytes(len, "Message")?,
            }
        }
        other => Message::Other(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BufMut;

    fn cstr(b: &mut Vec<u8>, s: &str) {
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    }

    #[test]
    fn begin_commit() {
        let mut b = vec![b'B'];
        b.put_u64(0x16B3748);
        b.put_i64(1_000);
        b.put_u32(42);
        assert_eq!(
            parse(b.into()).unwrap(),
            Message::Begin {
                final_lsn: 0x16B3748,
                commit_time: 1_000,
                xid: 42
            }
        );
        let mut b = vec![b'C', 0];
        b.put_u64(1);
        b.put_u64(2);
        b.put_i64(3);
        assert_eq!(
            parse(b.into()).unwrap(),
            Message::Commit {
                lsn: 1,
                end_lsn: 2,
                commit_time: 3
            }
        );
    }

    #[test]
    fn relation_and_rows() {
        let mut b = vec![b'R'];
        b.put_u32(16384);
        cstr(&mut b, "public");
        cstr(&mut b, "t");
        b.push(b'd');
        b.put_i16(2);
        b.push(1);
        cstr(&mut b, "id");
        b.put_u32(20);
        b.put_i32(-1);
        b.push(0);
        cstr(&mut b, "v");
        b.put_u32(25);
        b.put_i32(-1);
        let Message::Relation(r) = parse(b.into()).unwrap() else {
            panic!()
        };
        assert_eq!((r.namespace.as_str(), r.name.as_str()), ("public", "t"));
        assert!(r.columns[0].key && !r.columns[1].key);
        assert_eq!(r.columns[1].type_oid, 25);

        let tuple = |b: &mut Vec<u8>| {
            b.put_i16(3);
            b.push(b'b');
            b.put_i32(8);
            b.put_i64(7);
            b.push(b'n');
            b.push(b'u');
        };
        let mut b = vec![b'U'];
        b.put_u32(16384);
        b.push(b'K');
        tuple(&mut b);
        b.push(b'N');
        tuple(&mut b);
        let Message::Update { old, new, .. } = parse(b.into()).unwrap() else {
            panic!()
        };
        let expected = vec![
            Datum::Binary(Bytes::from(7i64.to_be_bytes().to_vec())),
            Datum::Null,
            Datum::Unchanged,
        ];
        assert_eq!(old, Some(Old::Key(expected.clone())));
        assert_eq!(new, expected);

        let mut b = vec![b'T'];
        b.put_u32(2);
        b.push(3);
        b.put_u32(1);
        b.put_u32(2);
        assert_eq!(
            parse(b.into()).unwrap(),
            Message::Truncate {
                relations: vec![1, 2],
                cascade: true,
                restart_identity: true
            }
        );
    }

    #[test]
    fn cut_short_is_an_error() {
        let mut b = vec![b'I'];
        b.put_u32(1);
        b.push(b'N');
        b.put_i16(1);
        b.push(b'b');
        b.put_i32(8);
        b.put_u32(0);
        assert!(parse(b.into()).unwrap_err().contains("cut short"));
        assert_eq!(
            parse(Bytes::from_static(b"Z")).unwrap(),
            Message::Other(b'Z')
        );
    }
}
