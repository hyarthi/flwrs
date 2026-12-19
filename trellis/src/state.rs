//! The fake hub's state store (capability `STATE`): in memory, kept for the
//! whole fixture, so a plugin's state survives the restarts of a test. It
//! answers as the server does: keys sorted by their bytes, expiry, the
//! outbox (applied once, the newest records kept), and checks requests by
//! the protocol's rules.

use flwrs_plugin::plugin::frame::Frame;
use flwrs_plugin::plugin::state::{
    DEFAULT_OUTBOX_WINDOW, MAX_KEY_BYTES, MAX_OUTBOX_WINDOW, MAX_SCAN, MAX_VALUE_BYTES,
};
use flwrs_plugin::schema::protocol::{
    StateCommit, StateEntry, StateGet, StateOptions, StateOutbox, StateResult, StateScan,
    msg_code::Enum as MsgCode, state_status::Enum as Status,
};
use prost::Message;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

/// What a node keeps.
#[derive(Debug, Default)]
pub(crate) struct MemState {
    /// key → (value, expiry ms).
    pub entries: BTreeMap<String, (Vec<u8>, Option<i64>)>,
    outbox: HashMap<String, (Vec<u8>, i64)>,
    order: VecDeque<String>,
    /// Requests answered, by code (for cases and reports).
    pub answered: u64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn status(request_id: u64, status: Status, message: impl Into<String>) -> StateResult {
    StateResult {
        request_id,
        status: status as i32,
        message: message.into(),
        ..Default::default()
    }
}

fn bad_key(key: &str) -> bool {
    key.is_empty() || key.len() > MAX_KEY_BYTES
}

impl MemState {
    /// The answer to a state request (`Err`: a frame that doesn't decode).
    pub(crate) fn answer(
        &mut self,
        frame: &Frame,
        options: &StateOptions,
    ) -> Result<StateResult, String> {
        self.answered += 1;
        let now = now_ms();
        let live = |e: &(Vec<u8>, Option<i64>)| e.1.is_none_or(|t| t > now);
        let oldest = match options.outbox_ttl_ms {
            0 => i64::MIN,
            ttl => now - ttl as i64,
        };
        let decode_err = |e: prost::DecodeError| format!("{:?}: {e}", frame.code());
        Ok(match frame.code() {
            MsgCode::StateGet => {
                let r = StateGet::decode(frame.body.as_ref()).map_err(decode_err)?;
                if r.keys.iter().any(|k| bad_key(k)) {
                    return Ok(status(
                        r.request_id,
                        Status::Refused,
                        "a key is empty or too long",
                    ));
                }
                let entries = r
                    .keys
                    .iter()
                    .filter_map(|k| {
                        self.entries
                            .get(k)
                            .filter(|e| live(e))
                            .map(|(v, _)| StateEntry {
                                key: k.clone(),
                                value: v.clone(),
                            })
                    })
                    .collect();
                StateResult {
                    entries,
                    ..status(r.request_id, Status::Ok, "")
                }
            }
            MsgCode::StateScan => {
                let r = StateScan::decode(frame.body.as_ref()).map_err(decode_err)?;
                if r.limit == 0 || r.limit > MAX_SCAN {
                    return Ok(status(
                        r.request_id,
                        Status::Refused,
                        "a scan's limit must be 1..10000",
                    ));
                }
                let mut entries: Vec<StateEntry> = self
                    .entries
                    .range(r.from.clone()..)
                    .filter(|(k, _)| r.to.is_empty() || **k < r.to)
                    .filter(|(_, e)| live(e))
                    .take(r.limit as usize + 1)
                    .map(|(k, (v, _))| StateEntry {
                        key: k.clone(),
                        value: v.clone(),
                    })
                    .collect();
                let more = entries.len() > r.limit as usize;
                entries.truncate(r.limit as usize);
                StateResult {
                    entries,
                    more,
                    ..status(r.request_id, Status::Ok, "")
                }
            }
            MsgCode::StateOutbox => {
                let r = StateOutbox::decode(frame.body.as_ref()).map_err(decode_err)?;
                let found = self.outbox.get(&r.id).filter(|(_, t)| *t >= oldest);
                StateResult {
                    found: found.is_some(),
                    outbox_data: found.map(|(d, _)| d.clone()).unwrap_or_default(),
                    ..status(r.request_id, Status::Ok, "")
                }
            }
            MsgCode::StateCommit => {
                let r = StateCommit::decode(frame.body.as_ref()).map_err(decode_err)?;
                if let Some(c) = r
                    .changes
                    .iter()
                    .find(|c| bad_key(&c.key) || c.value.len() > MAX_VALUE_BYTES)
                {
                    return Ok(status(
                        r.request_id,
                        Status::Refused,
                        format!("key {:?}: empty or too long, or its value too large", c.key),
                    ));
                }
                if !r.outbox_id.is_empty()
                    && let Some((data, _)) = self.outbox.get(&r.outbox_id)
                {
                    return Ok(StateResult {
                        found: true,
                        outbox_data: data.clone(),
                        ..status(r.request_id, Status::AlreadyApplied, "")
                    });
                }
                for c in r.changes {
                    if c.delete {
                        self.entries.remove(&c.key);
                    } else {
                        let expiry = (c.ttl_ms > 0).then(|| now + c.ttl_ms as i64);
                        self.entries.insert(c.key, (c.value, expiry));
                    }
                }
                if !r.outbox_id.is_empty() {
                    self.outbox
                        .insert(r.outbox_id.clone(), (r.outbox_data, now));
                    self.order.push_back(r.outbox_id);
                    let window = match options.outbox_window {
                        0 => DEFAULT_OUTBOX_WINDOW,
                        n => n.min(MAX_OUTBOX_WINDOW),
                    } as usize;
                    while self.order.len() > window {
                        if let Some(old) = self.order.pop_front() {
                            self.outbox.remove(&old);
                        }
                    }
                }
                let (keys, bytes) = self
                    .entries
                    .iter()
                    .fold((0u64, 0u64), |(n, b), (k, (v, _))| {
                        (n + 1, b + (k.len() + v.len()) as u64)
                    });
                StateResult {
                    usage_keys: keys,
                    usage_bytes: bytes,
                    ..status(r.request_id, Status::Ok, "")
                }
            }
            other => return Err(format!("{other:?} isn't a state request")),
        })
    }
}

/// Whether `code` is a state request.
pub(crate) fn is_request(code: MsgCode) -> bool {
    matches!(
        code,
        MsgCode::StateGet | MsgCode::StateScan | MsgCode::StateOutbox | MsgCode::StateCommit
    )
}
