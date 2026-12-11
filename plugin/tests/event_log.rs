//! The event log (capability `EVENT_LOG`) against a fake hub: pages,
//! refusals, a follow with new entries, cancelling. The plugin logger is
//! process-wide, so this file runs one plugin, in one test.

mod common;

use common::{FakeHub, connection, listen, payload, text};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest, SchemaDefinition};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::plugin::event_log::{EventLog, EventLogStore, Page, matches};
use flwrs_plugin::schema::protocol::{
    Ack, EventLogCancel, EventLogEntry, EventLogFeatures, EventLogFilter, EventLogQuery,
    EventLogResult, capability::Enum as Capability, log_level::Enum as LogLevel,
    msg_code::Enum as MsgCode,
};
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
use parking_lot::Mutex;
use std::sync::Arc;

/// Entries in memory; text matches the payload's debug form.
#[derive(Default)]
struct Memory(Mutex<Vec<EventLogEntry>>);

impl EventLogStore for Memory {
    fn log_id(&self) -> String {
        "log-1".into()
    }
    fn page(&self, query: &EventLogQuery) -> Result<Page, String> {
        let filter = query.filter.clone().unwrap_or_default();
        let mut found: Vec<EventLogEntry> = self
            .0
            .lock()
            .iter()
            .filter(|e| matches(&filter, e, self))
            .cloned()
            .collect();
        if query.newest_first {
            found.reverse();
        }
        let more = found.len() > query.limit as usize;
        found.truncate(query.limit as usize);
        Ok(Page {
            entries: found,
            more,
        })
    }
    fn matches_text(&self, entry: &EventLogEntry, text: &str) -> bool {
        format!("{:?}", entry.payload).contains(text)
    }
}

struct LogSink {
    store: Arc<Memory>,
    log: EventLog,
}

impl Sink for LogSink {
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(self.version())
            .with_in_schema(SchemaDefinition::new())
            .with_event_log(self.log.clone()))
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        "1.0.0".into()
    }
    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let entry = {
            let mut entries = self.store.0.lock();
            let entry = EventLogEntry {
                log_seq: entries.len() as u64 + 1,
                metadata: event.metadata,
                attempt: event.attempt,
                payload: Some(event.payload),
                ..Default::default()
            };
            entries.push(entry.clone());
            entry
        };
        self.log.appended(&[entry]);
        Ok(())
    }
}

fn query(id: u64, limit: u32, newest_first: bool, follow: bool) -> EventLogQuery {
    EventLogQuery {
        query_id: id,
        filter: Some(EventLogFilter::default()),
        newest_first,
        limit,
        follow,
        max_payload_bytes: 0,
    }
}

async fn result(hub: &mut FakeHub) -> EventLogResult {
    hub.expect::<EventLogResult>().await
}

fn seqs(result: &EventLogResult) -> Vec<u64> {
    result.entries.iter().map(|e| e.log_seq).collect()
}

/// Sends an event and waits for its ACK (and returns any result that came
/// on the way).
async fn send(hub: &mut FakeHub, word: &str) -> Vec<EventLogResult> {
    let seq = hub
        .send_event(payload(vec![text("word", word)]), None)
        .await;
    let mut results = vec![];
    loop {
        let frame = hub.next().await;
        match frame.code() {
            MsgCode::Ack => {
                let ack: Ack = frame.decode().unwrap();
                assert!(ack.up_to >= seq || ack.seqs.contains(&seq));
                return results;
            }
            MsgCode::EventLogResult => results.push(frame.decode().unwrap()),
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn queries_pages_and_follows() {
    let (listener, port) = listen().await;
    let store = Arc::new(Memory::default());
    let log = EventLog::new(store.clone(), EventLogFeatures { text_search: true });
    let plugin = LogSink {
        store: store.clone(),
        log,
    };
    tokio::spawn(async move {
        let mut runner = SinkRunner::initialize(
            plugin,
            SinkRunnerConfig::new("sink-1".into(), LogLevel::Info, connection(port)),
        )
        .await
        .unwrap();
        let _ = runner.run().await;
    });
    let (mut hub, init) = FakeHub::handshake(&listener).await;
    assert!(init.capabilities.contains(&(Capability::EventLog as i32)));
    assert_eq!(init.event_log, Some(EventLogFeatures { text_search: true }));
    hub.accept_plugin(&[Capability::Acks, Capability::EventLog], 0)
        .await;
    for word in ["alpha", "beta", "gamma"] {
        send(&mut hub, word).await;
    }

    // A page, newest first, and the next one.
    hub.send(&query(1, 2, true, false)).await;
    let page = result(&mut hub).await;
    assert_eq!(
        (
            page.query_id,
            seqs(&page),
            page.more,
            page.done,
            page.log_id.as_str()
        ),
        (1, vec![3, 2], true, true, "log-1")
    );
    let mut next = query(2, 2, true, false);
    next.filter = Some(EventLogFilter {
        before_seq: 2,
        ..Default::default()
    });
    hub.send(&next).await;
    let page = result(&mut hub).await;
    assert_eq!((seqs(&page), page.more, page.done), (vec![1], false, true));

    // Text, and payloads left out over max_payload_bytes.
    let mut search = query(3, 10, false, false);
    search.filter = Some(EventLogFilter {
        text: "beta".into(),
        ..Default::default()
    });
    search.max_payload_bytes = 1;
    hub.send(&search).await;
    let page = result(&mut hub).await;
    assert_eq!(seqs(&page), vec![2]);
    assert!(page.entries[0].payload_omitted && page.entries[0].payload.is_none());

    // Refusals end the query with an error.
    for bad in [query(4, 0, true, false), query(0, 10, true, false)] {
        let id = bad.query_id;
        hub.send(&bad).await;
        let refused = result(&mut hub).await;
        assert_eq!(refused.query_id, id);
        assert!(refused.done && !refused.error.is_empty(), "{refused:?}");
    }

    // A follow: the page, then new entries that match, then done.
    let mut follow = query(5, 1, true, true);
    follow.filter = Some(EventLogFilter {
        text: "ta\"".into(), // beta, delta
        ..Default::default()
    });
    hub.send(&follow).await;
    let page = result(&mut hub).await;
    assert_eq!((seqs(&page), page.done), (vec![2], false));
    let mut updates = send(&mut hub, "delta").await;
    send(&mut hub, "xyz")
        .await
        .iter()
        .for_each(|r| updates.push(r.clone()));
    while updates.iter().map(|r| r.entries.len()).sum::<usize>() < 1 {
        updates.push(result(&mut hub).await);
    }
    let got: Vec<u64> = updates.iter().flat_map(seqs).collect();
    assert_eq!(got, vec![4], "xyz doesn't match the text");
    assert!(updates.iter().all(|r| !r.done && r.query_id == 5));
    hub.send(&EventLogCancel { query_id: 5 }).await;
    let end = result(&mut hub).await;
    assert_eq!((end.query_id, end.done, end.entries.len()), (5, true, 0));
    // Cancelled: no more updates.
    let late = send(&mut hub, "epsilon").await;
    assert!(late.is_empty(), "updates after the cancel: {late:?}");
    hub.expect_quiet(std::time::Duration::from_millis(200))
        .await;
}
