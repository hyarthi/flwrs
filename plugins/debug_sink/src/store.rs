//! The log on disk: one SQLite file per period (`events.<YYYYMMDDTHHMMSSZ>.db`,
//! UTC-aligned), each with the events received in it. Old files are removed
//! whole, by count, total size and age; the current one never.
//!
//! Every entry has a `seq`, strictly increasing across files and restarts
//! (the next one follows the newest kept). When no file is left, the log
//! starts over with a new `log_id` (kept in `log_id` beside the files), so a
//! reader knows its positions are void.

use crate::settings::{Settings, TextSearch};
use flwrs_plugin::plugin::event_log::{EventLogStore, Page};
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::protocol::{EventLogEntry, EventLogQuery, EventMetadata};
use parking_lot::Mutex;
use prost::Message;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params_from_iter, types::Value as Sql};
use std::path::{Path, PathBuf};

const PREFIX: &str = "events.";
const SUFFIX: &str = ".db";
/// How often (in appends) the total size is checked between rotations.
const SIZE_CHECK_EVERY: u64 = 1000;
/// Text indexed per entry: the payload's JSON, cut at this many bytes.
const MAX_TEXT_BYTES: usize = 64 * 1024;

/// One received event, before it's logged.
pub struct Received {
    /// Unix milliseconds.
    pub receive_ms: i64,
    pub metadata: EventMetadata,
    pub attempt: u32,
    pub size: u32,
    pub payload: PluginPayload,
    /// Kept without its contents whatever its encoded size (its blobs'
    /// contents wouldn't fit `max_payload_bytes`).
    pub omit: bool,
}

/// One file of the log.
#[derive(Debug, Clone)]
struct Part {
    path: PathBuf,
    /// The period's start and end, unix milliseconds.
    start_ms: i64,
    end_ms: i64,
    /// Its entries' seqs (0, 0 while empty).
    min_seq: u64,
    max_seq: u64,
}

pub struct Store {
    dir: PathBuf,
    settings: Settings,
    state: Mutex<State>,
}

struct State {
    log_id: String,
    next_seq: u64,
    /// Oldest first; the last one is being written while `writer` is open.
    parts: Vec<Part>,
    writer: Option<Connection>,
    appends: u64,
}

impl Store {
    /// Opens the log in `settings.dir`, created if needed.
    pub fn open(settings: Settings) -> Result<Self, String> {
        let dir = settings.dir.clone();
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut parts = vec![];
        let mut next_seq = 1;
        for (path, start_ms) in list(&dir)? {
            let (min_seq, max_seq) = match seq_range(&path) {
                Ok(range) => range,
                Err(e) => {
                    log::warn!("{}: unreadable, left out: {e}", path.display());
                    continue;
                }
            };
            next_seq = next_seq.max(max_seq + 1);
            parts.push(Part {
                path,
                start_ms,
                end_ms: start_ms + settings.partition_ms,
                min_seq,
                max_seq,
            });
        }
        let id_path = dir.join("log_id");
        let log_id = match std::fs::read_to_string(&id_path) {
            Ok(id) if !parts.is_empty() && !id.trim().is_empty() => id.trim().to_string(),
            _ => {
                let id = ulid::Ulid::generate().to_string();
                std::fs::write(&id_path, &id).map_err(|e| format!("{}: {e}", id_path.display()))?;
                id
            }
        };
        let store = Self {
            dir,
            settings,
            state: Mutex::new(State {
                log_id,
                next_seq,
                parts,
                writer: None,
                appends: 0,
            }),
        };
        store.sweep(&mut store.state.lock(), now_ms());
        Ok(store)
    }

    /// Logs `event`; returns its entry (as a query would, payload included).
    pub fn append(&self, event: Received) -> Result<EventLogEntry, String> {
        let mut state = self.state.lock();
        let start_ms = event.receive_ms - event.receive_ms.rem_euclid(self.settings.partition_ms);
        let current = state
            .parts
            .last()
            .is_some_and(|p| p.start_ms == start_ms && state.writer.is_some());
        if !current {
            self.rotate(&mut state, start_ms)?;
        }
        let seq = state.next_seq;
        let encoded = event.payload.encode_to_vec();
        let keep = !event.omit
            && self.settings.max_payload_bytes > 0
            && encoded.len() <= self.settings.max_payload_bytes as usize;
        let text = (keep && self.settings.text_search == TextSearch::On)
            .then(|| search_text(&event.payload));
        let meta = &event.metadata;
        let create_ms = meta.create_time.as_ref().map(timestamp_ms);
        let writer = state.writer.as_mut().expect("opened by rotate");
        let tx = writer.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO events (seq, receive_ms, create_ms, event_id, trace_id, origin_node_id,
                hops, attempt, size, payload, payload_omitted, text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                seq as i64,
                event.receive_ms,
                create_ms,
                meta.event_id,
                meta.trace_id,
                meta.origin_node_id,
                meta.hops,
                event.attempt,
                event.size,
                keep.then_some(&encoded),
                !keep,
                text,
            ],
        )
        .map_err(|e| e.to_string())?;
        if let Some(text) = &text {
            tx.execute(
                "INSERT INTO events_text (rowid, text) VALUES (?1, ?2)",
                rusqlite::params![seq as i64, text],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        state.next_seq += 1;
        let part = state.parts.last_mut().expect("opened by rotate");
        if part.min_seq == 0 {
            part.min_seq = seq;
        }
        part.max_seq = seq;
        state.appends += 1;
        if state.appends.is_multiple_of(SIZE_CHECK_EVERY) {
            self.sweep(&mut state, event.receive_ms);
        }
        Ok(EventLogEntry {
            log_seq: seq,
            receive_time: Some(ms_timestamp(event.receive_ms)),
            metadata: Some(event.metadata),
            attempt: event.attempt,
            size: event.size,
            payload: keep.then_some(event.payload),
            payload_omitted: !keep,
        })
    }

    /// Opens the file for the period starting at `start_ms` (closing the
    /// current one), then applies the retention limits.
    fn rotate(&self, state: &mut State, start_ms: i64) -> Result<(), String> {
        state.writer = None;
        let path = self.dir.join(file_name(start_ms));
        let conn = open_writer(&path, self.settings.text_search == TextSearch::On)?;
        match state.parts.iter().position(|p| p.start_ms == start_ms) {
            Some(i) => {
                // A clock that went back into a kept period: write there.
                let part = state.parts.remove(i);
                state.parts.push(part);
            }
            None => state.parts.push(Part {
                path,
                start_ms,
                end_ms: start_ms + self.settings.partition_ms,
                min_seq: 0,
                max_seq: 0,
            }),
        }
        state.writer = Some(conn);
        self.sweep(state, start_ms);
        Ok(())
    }

    /// Removes the oldest files over the limits; never the current one.
    fn sweep(&self, state: &mut State, now_ms: i64) {
        let s = &self.settings;
        // Only the file being written is current (none before the first write).
        let current = state
            .writer
            .as_ref()
            .and(state.parts.last())
            .map(|p| p.path.clone());
        let mut keep = Vec::with_capacity(state.parts.len());
        let mut parts: Vec<Part> = std::mem::take(&mut state.parts);
        parts.sort_by_key(|p| p.start_ms);
        let mut count = parts.len();
        let mut total: u64 = parts.iter().map(|p| file_bytes(&p.path)).sum();
        for part in parts {
            let is_current = Some(&part.path) == current.as_ref();
            let too_many = s.max_files > 0 && count > s.max_files as usize;
            let too_big = s.max_bytes > 0 && total > s.max_bytes;
            let too_old = s.max_age_ms.is_some_and(|age| part.end_ms < now_ms - age);
            if !is_current && (too_many || too_big || too_old) {
                total = total.saturating_sub(file_bytes(&part.path));
                count -= 1;
                remove_db(&part.path);
            } else {
                keep.push(part);
            }
        }
        // The current one stays last (writes go there).
        if let Some(current) = &current
            && let Some(i) = keep.iter().position(|p| &p.path == current)
        {
            let part = keep.remove(i);
            keep.push(part);
        }
        state.parts = keep;
    }

    fn snapshot(&self) -> (String, Vec<Part>) {
        let state = self.state.lock();
        (state.log_id.clone(), state.parts.clone())
    }
}

impl EventLogStore for Store {
    fn log_id(&self) -> String {
        self.state.lock().log_id.clone()
    }

    fn page(&self, query: &EventLogQuery) -> Result<Page, String> {
        let (_, mut parts) = self.snapshot();
        parts.sort_by_key(|p| p.min_seq);
        if query.newest_first {
            parts.reverse();
        }
        let filter = query.filter.clone().unwrap_or_default();
        let limit = query.limit as usize;
        let mut entries = Vec::with_capacity(limit.min(1024));
        for part in parts {
            if part.max_seq == 0
                || (filter.after_seq > 0 && part.max_seq <= filter.after_seq)
                || (filter.before_seq > 0 && part.min_seq >= filter.before_seq)
            {
                continue;
            }
            let from = filter.from_time.as_ref().map(timestamp_ms);
            let to = filter.to_time.as_ref().map(timestamp_ms);
            if from.is_some_and(|f| part.end_ms <= f) || to.is_some_and(|t| part.start_ms >= t) {
                continue;
            }
            let want = limit + 1 - entries.len();
            match read_part(&part.path, query, &filter, want) {
                Ok(mut found) => entries.append(&mut found),
                // Removed meanwhile (retention): it's simply gone.
                Err(_) if !part.path.exists() => {}
                Err(e) => return Err(format!("{}: {e}", part.path.display())),
            }
            if entries.len() > limit {
                break;
            }
        }
        let more = entries.len() > limit;
        entries.truncate(limit);
        Ok(Page { entries, more })
    }

    fn matches_text(&self, entry: &EventLogEntry, text: &str) -> bool {
        entry
            .payload
            .as_ref()
            .is_some_and(|p| search_text(p).to_lowercase().contains(&text.to_lowercase()))
    }
}

fn read_part(
    path: &Path,
    query: &EventLogQuery,
    filter: &flwrs_plugin::schema::protocol::EventLogFilter,
    want: usize,
) -> rusqlite::Result<Vec<EventLogEntry>> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let mut sql = String::from(
        "SELECT seq, receive_ms, create_ms, event_id, trace_id, origin_node_id, hops, attempt,
            size, payload, payload_omitted FROM events WHERE 1 = 1",
    );
    let mut args: Vec<Sql> = vec![];
    if filter.after_seq > 0 {
        sql.push_str(" AND seq > ?");
        args.push(Sql::Integer(filter.after_seq as i64));
    }
    if filter.before_seq > 0 {
        sql.push_str(" AND seq < ?");
        args.push(Sql::Integer(filter.before_seq as i64));
    }
    if let Some(from) = &filter.from_time {
        sql.push_str(" AND receive_ms >= ?");
        args.push(Sql::Integer(timestamp_ms(from)));
    }
    if let Some(to) = &filter.to_time {
        sql.push_str(" AND receive_ms < ?");
        args.push(Sql::Integer(timestamp_ms(to)));
    }
    for (column, values) in [
        ("event_id", &filter.event_ids),
        ("trace_id", &filter.trace_ids),
        ("origin_node_id", &filter.origin_node_ids),
    ] {
        if !values.is_empty() {
            sql.push_str(&format!(
                " AND {column} IN ({})",
                vec!["?"; values.len()].join(", ")
            ));
            args.extend(values.iter().map(|v| Sql::Text(v.clone())));
        }
    }
    if !filter.text.is_empty() {
        let has_index: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE name = 'events_text'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_index && filter.text.chars().count() >= 3 {
            // Trigram index: any substring of three characters or more.
            sql.push_str(" AND seq IN (SELECT rowid FROM events_text WHERE events_text MATCH ?)");
            args.push(Sql::Text(format!(
                "\"{}\"",
                filter.text.replace('"', "\"\"")
            )));
        } else {
            sql.push_str(" AND instr(lower(text), lower(?)) > 0");
            args.push(Sql::Text(filter.text.clone()));
        }
    }
    sql.push_str(if query.newest_first {
        " ORDER BY seq DESC"
    } else {
        " ORDER BY seq ASC"
    });
    sql.push_str(" LIMIT ?");
    args.push(Sql::Integer(want as i64));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(args), |row| {
        let payload: Option<Vec<u8>> = row.get(9)?;
        let omitted: bool = row.get(10)?;
        Ok(EventLogEntry {
            log_seq: row.get::<_, i64>(0)? as u64,
            receive_time: Some(ms_timestamp(row.get(1)?)),
            metadata: Some(EventMetadata {
                create_time: row.get::<_, Option<i64>>(2)?.map(ms_timestamp),
                event_id: row.get(3)?,
                trace_id: row.get(4)?,
                origin_node_id: row.get(5)?,
                hops: row.get(6)?,
                ..Default::default()
            }),
            attempt: row.get(7)?,
            size: row.get(8)?,
            payload: payload.and_then(|b| PluginPayload::decode(b.as_slice()).ok()),
            payload_omitted: omitted,
        })
    })?;
    rows.collect()
}

fn open_writer(path: &Path, text_search: bool) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let setup = format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE IF NOT EXISTS events (
             seq INTEGER PRIMARY KEY,
             receive_ms INTEGER NOT NULL,
             create_ms INTEGER,
             event_id TEXT NOT NULL,
             trace_id TEXT NOT NULL,
             origin_node_id TEXT NOT NULL,
             hops INTEGER NOT NULL,
             attempt INTEGER NOT NULL,
             size INTEGER NOT NULL,
             payload BLOB,
             payload_omitted INTEGER NOT NULL,
             text TEXT
         );
         CREATE INDEX IF NOT EXISTS events__receive_ms_idx ON events (receive_ms);
         CREATE INDEX IF NOT EXISTS events__event_id_idx ON events (event_id);
         CREATE INDEX IF NOT EXISTS events__trace_id_idx ON events (trace_id);
         CREATE INDEX IF NOT EXISTS events__origin_node_id_idx ON events (origin_node_id);
         {}",
        if text_search {
            "CREATE VIRTUAL TABLE IF NOT EXISTS events_text
                 USING fts5(text, content = '', tokenize = 'trigram');"
        } else {
            ""
        }
    );
    conn.execute_batch(&setup)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

/// The log's files with their periods' starts, oldest first.
fn list(dir: &Path) -> Result<Vec<(PathBuf, i64)>, String> {
    let mut found = vec![];
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stamp) = name
            .strip_prefix(PREFIX)
            .and_then(|n| n.strip_suffix(SUFFIX))
        else {
            continue;
        };
        if let Ok(time) = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%SZ", stamp)
            && let Ok(zoned) = time.to_zoned(jiff::tz::TimeZone::UTC)
        {
            found.push((entry.path(), zoned.timestamp().as_millisecond()));
        }
    }
    found.sort_by_key(|(_, start)| *start);
    Ok(found)
}

fn seq_range(path: &Path) -> rusqlite::Result<(u64, u64)> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.query_row(
        "SELECT coalesce(min(seq), 0), coalesce(max(seq), 0) FROM events",
        [],
        |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
    )
}

pub fn file_name(start_ms: i64) -> String {
    let time = jiff::Timestamp::from_millisecond(start_ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    format!("{PREFIX}{}{SUFFIX}", time.strftime("%Y%m%dT%H%M%SZ"))
}

fn file_bytes(path: &Path) -> u64 {
    ["", "-wal", "-shm"]
        .iter()
        .filter_map(|s| std::fs::metadata(format!("{}{s}", path.display())).ok())
        .map(|m| m.len())
        .sum()
}

fn remove_db(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    log::debug!("removed {}", path.display());
}

/// What text search looks in: the payload as JSON, cut at a limit.
pub fn search_text(payload: &PluginPayload) -> String {
    let value = flwrs_types::value::Value::from_payload(payload);
    let mut text = flwrs_types::json::encode(&value).unwrap_or_default();
    if text.len() > MAX_TEXT_BYTES {
        let mut end = MAX_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

pub fn timestamp_ms(t: &pbjson_types::Timestamp) -> i64 {
    t.seconds * 1000 + i64::from(t.nanos) / 1_000_000
}

pub fn ms_timestamp(ms: i64) -> pbjson_types::Timestamp {
    pbjson_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Settings, TextSearch};
    use flwrs_plugin::schema::payload::{Field, FieldValue, field_value::Value as V};
    use flwrs_plugin::schema::protocol::EventLogFilter;

    const HOUR: i64 = 3_600_000;
    /// 2026-01-01T00:00:00Z
    const T0: i64 = 1_767_225_600_000;

    fn settings(dir: &Path) -> Settings {
        Settings {
            dir: dir.to_path_buf(),
            partition_ms: HOUR,
            max_files: 0,
            max_bytes: 0,
            max_age_ms: None,
            max_payload_bytes: 1024,
            text_search: TextSearch::On,
            log_events: false,
            keep_blobs: true,
            in_schema: Default::default(),
        }
    }

    fn event(ms: i64, trace: &str, text: &str) -> Received {
        Received {
            receive_ms: ms,
            metadata: EventMetadata {
                event_id: format!("e{ms}"),
                trace_id: trace.into(),
                origin_node_id: "n1".into(),
                hops: 1,
                create_time: Some(ms_timestamp(ms - 5)),
                ..Default::default()
            },
            attempt: 1,
            size: 10,
            payload: PluginPayload {
                fields: vec![Field {
                    key: "text".into(),
                    value: Some(FieldValue {
                        value: Some(V::String(text.into())),
                    }),
                }],
            },
            omit: false,
        }
    }

    fn query(newest_first: bool, limit: u32, filter: EventLogFilter) -> EventLogQuery {
        EventLogQuery {
            query_id: 1,
            filter: Some(filter),
            newest_first,
            limit,
            ..Default::default()
        }
    }

    fn seqs(page: &Page) -> Vec<u64> {
        page.entries.iter().map(|e| e.log_seq).collect()
    }

    #[test]
    fn pages_across_files_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(settings(dir.path())).unwrap();
        for i in 0..6 {
            // Two per hour: three files.
            store
                .append(event(T0 + i * HOUR / 2, "t", &format!("n{i}")))
                .unwrap();
        }
        assert_eq!(list(dir.path()).unwrap().len(), 3);
        let all = EventLogFilter::default();
        let page = store.page(&query(true, 4, all.clone())).unwrap();
        assert_eq!((seqs(&page), page.more), (vec![6, 5, 4, 3], true));
        let next = EventLogFilter {
            before_seq: 3,
            ..Default::default()
        };
        let page = store.page(&query(true, 4, next)).unwrap();
        assert_eq!((seqs(&page), page.more), (vec![2, 1], false));
        let page = store.page(&query(false, 3, all)).unwrap();
        assert_eq!((seqs(&page), page.more), (vec![1, 2, 3], true));
        let entry = &page.entries[0];
        assert_eq!(entry.receive_time, Some(ms_timestamp(T0)));
        let meta = entry.metadata.as_ref().unwrap();
        assert_eq!(
            (meta.event_id.as_str(), meta.hops),
            (format!("e{T0}").as_str(), 1)
        );
        assert_eq!(meta.create_time, Some(ms_timestamp(T0 - 5)));
        assert!(entry.payload.is_some() && !entry.payload_omitted);
    }

    #[test]
    fn filters_on_the_common_fields_and_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(settings(dir.path())).unwrap();
        store.append(event(T0, "a", "Hello world")).unwrap();
        store.append(event(T0 + 1000, "b", "goodbye")).unwrap();
        store.append(event(T0 + 2000, "a", "hello again")).unwrap();
        let by = |filter| seqs(&store.page(&query(false, 10, filter)).unwrap());
        assert_eq!(
            by(EventLogFilter {
                trace_ids: vec!["a".into()],
                ..Default::default()
            }),
            vec![1, 3]
        );
        assert_eq!(
            by(EventLogFilter {
                from_time: Some(ms_timestamp(T0 + 1000)),
                to_time: Some(ms_timestamp(T0 + 2000)),
                ..Default::default()
            }),
            vec![2]
        );
        assert_eq!(
            by(EventLogFilter {
                event_ids: vec![format!("e{}", T0 + 2000)],
                ..Default::default()
            }),
            vec![3]
        );
        // Text: the trigram index (3+ characters, any case) and short text.
        let text = |t: &str| {
            by(EventLogFilter {
                text: t.into(),
                ..Default::default()
            })
        };
        assert_eq!(text("HELLO"), vec![1, 3]);
        assert_eq!(text("bye"), vec![2]);
        assert_eq!(text("ag"), vec![3]);
        assert_eq!(text("\"text\""), vec![1, 2, 3]);
        assert_eq!(text("nowhere"), Vec::<u64>::new());
        assert!(
            store.matches_text(
                &store
                    .page(&query(false, 1, Default::default()))
                    .unwrap()
                    .entries[0],
                "WORLD"
            )
        );
    }

    #[test]
    fn large_payloads_are_kept_without_contents() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings(dir.path());
        s.max_payload_bytes = 20;
        let store = Store::open(s).unwrap();
        let small = store.append(event(T0, "t", "tiny")).unwrap();
        let big = store.append(event(T0 + 1, "t", &"x".repeat(100))).unwrap();
        assert!(!small.payload_omitted && small.payload.is_some());
        assert!(big.payload_omitted && big.payload.is_none());
        let page = store.page(&query(false, 10, Default::default())).unwrap();
        assert_eq!(
            page.entries
                .iter()
                .map(|e| e.payload_omitted)
                .collect::<Vec<_>>(),
            [false, true]
        );
    }

    #[test]
    fn seqs_go_on_across_restarts_and_the_log_starts_over_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let store = Store::open(settings(dir.path())).unwrap();
            store.append(event(T0, "t", "a")).unwrap();
            store.append(event(T0 + 1, "t", "b")).unwrap();
            store.log_id()
        };
        let store = Store::open(settings(dir.path())).unwrap();
        assert_eq!(store.log_id(), id);
        assert_eq!(store.append(event(T0 + 2, "t", "c")).unwrap().log_seq, 3);
        drop(store);
        for (path, _) in list(dir.path()).unwrap() {
            remove_db(&path);
        }
        let store = Store::open(settings(dir.path())).unwrap();
        assert_ne!(store.log_id(), id);
        assert_eq!(store.append(event(T0, "t", "d")).unwrap().log_seq, 1);
    }

    #[test]
    fn old_files_go_by_count_and_age_never_the_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings(dir.path());
        s.max_files = 2;
        let store = Store::open(s).unwrap();
        for h in 0..4 {
            store.append(event(T0 + h * HOUR, "t", "x")).unwrap();
        }
        let names: Vec<String> = list(dir.path())
            .unwrap()
            .into_iter()
            .map(|(_, start)| file_name(start))
            .collect();
        assert_eq!(names, [file_name(T0 + 2 * HOUR), file_name(T0 + 3 * HOUR)]);
        assert_eq!(
            seqs(&store.page(&query(false, 10, Default::default())).unwrap()),
            vec![3, 4]
        );
        drop(store);

        let mut s = settings(dir.path());
        s.max_age_ms = Some(HOUR);
        let store = Store::open(s.clone()).unwrap(); // swept at the start: all old
        let left: Vec<i64> = list(dir.path())
            .unwrap()
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        assert!(left.is_empty(), "{left:?}");
        // The current file stays even when it's over the size limit.
        drop(store);
        s.max_age_ms = None;
        s.max_bytes = 1;
        let store = Store::open(s).unwrap();
        store.append(event(T0, "t", "x")).unwrap();
        store.append(event(T0 + 1, "t", "y")).unwrap();
        assert_eq!(list(dir.path()).unwrap().len(), 1);
    }

    #[test]
    fn no_index_without_text_search() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings(dir.path());
        s.text_search = TextSearch::Off;
        let store = Store::open(s).unwrap();
        store.append(event(T0, "t", "x")).unwrap();
        let (path, _) = list(dir.path()).unwrap().remove(0);
        let conn = Connection::open(path).unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'events_text'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }
}
