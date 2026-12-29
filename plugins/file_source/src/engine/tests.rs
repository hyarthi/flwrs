use super::*;
use crate::settings::Form;
use parking_lot::Mutex;
use serde_json::{Value as Json, json};

/// Collects events; confirms them, or (`lose_after`) loses the connection.
#[derive(Default)]
struct Collect {
    events: Mutex<Vec<Json>>,
    lose_after: Mutex<Option<usize>>,
}

impl Output for Collect {
    async fn send(
        &self,
        payload: PluginPayload,
        _: std::time::SystemTime,
    ) -> Result<Ticket, SourceError> {
        let mut events = self.events.lock();
        let lost = self.lose_after.lock().is_some_and(|n| events.len() >= n);
        let value = flwrs_types::json::to_json(&Value::from_payload(&payload)).unwrap();
        if !lost {
            events.push(value);
        }
        Ok(Box::pin(async move {
            if lost { Err(Unconfirmed::Lost) } else { Ok(()) }
        }))
    }
}

impl Collect {
    fn take(&self) -> Vec<Json> {
        std::mem::take(&mut *self.events.lock())
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    engine: Engine,
}

fn fixture(settings: Json) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("in")).unwrap();
    engine_in(dir, settings)
}

fn engine_in(dir: tempfile::TempDir, mut settings: Json) -> Fixture {
    settings["location"] = json!({"type": "local", "root": dir.path().join("in")});
    let settings = Form::parse(&settings)
        .unwrap()
        .check_in(dir.path())
        .unwrap();
    let record = crate::configure::record_fields(&settings, dir.path(), &mut vec![]).unwrap();
    let location = settings.location.open(dir.path()).unwrap();
    let state = State::open(&dir.path().join(crate::state::FILE)).unwrap();
    Fixture {
        engine: Engine::new(settings, location, state, record),
        dir,
    }
}

impl Fixture {
    fn write(&self, name: &str, text: &str) {
        let path = self.dir.path().join("in").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn append(&self, name: &str, text: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(self.dir.path().join("in").join(name))
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn exists(&self, name: &str) -> bool {
        self.dir.path().join("in").join(name).exists()
    }

    /// The engine again over the same folder and state (a restart).
    fn restart(self, settings: Json) -> Fixture {
        drop(self.engine);
        engine_in(self.dir, settings)
    }
}

fn field<'a>(events: &'a [Json], key: &str) -> Vec<&'a Json> {
    events.iter().map(|e| &e[key]).collect()
}

#[tokio::test]
async fn content_once_per_file_then_changes() {
    let f =
        fixture(json!({"min_age": "0s", "as_text": true, "include": ["*.txt"], "run_end": true}));
    let out = Collect::default();
    f.write("a.txt", "alpha");
    f.write("b.txt", "beta");
    f.write("c.bin", "skipped");
    f.engine.pass(&out).await.unwrap();
    let events = out.take();
    assert_eq!(field(&events, "event_type"), ["file", "file", "run_end"]);
    assert_eq!(
        field(&events, "content")[..2],
        [&json!("alpha"), &json!("beta")]
    );
    assert_eq!(field(&events, "count"), [&json!(2), &json!(2), &json!(2)]);
    assert_eq!(events[1]["index"], 1);
    assert_eq!(events[0]["run_id"], events[2]["run_id"]);
    // emit new: nothing again, even changed.
    f.write("a.txt", "alpha 2");
    f.engine.pass(&out).await.unwrap();
    assert_eq!(field(&out.take(), "event_type"), ["run_end"]);

    let f = f.restart(json!({"min_age": "0s", "as_text": true, "emit": "changes"}));
    // The same state: a.txt changed after it was read, c.bin is new (no
    // include now), b.txt is as it was.
    f.engine.pass(&out).await.unwrap();
    assert_eq!(
        field(&out.take(), "path"),
        [&json!("a.txt"), &json!("c.bin")]
    );
    f.engine.pass(&out).await.unwrap();
    assert!(out.take().is_empty());
}

#[tokio::test]
async fn young_files_wait() {
    let f = fixture(json!({"min_age": "1h", "read": "metadata"}));
    f.write("a", "x");
    let out = Collect::default();
    let young = f.engine.pass(&out).await.unwrap().unwrap();
    assert!(young > Duration::from_secs(3000));
    assert!(out.take().is_empty());
}

#[tokio::test]
async fn lines_follow_a_growing_file() {
    let f = fixture(json!({"read": "lines", "min_age": "0s"}));
    let out = Collect::default();
    f.write("app.log", "one\r\ntwo\n");
    f.engine.pass(&out).await.unwrap();
    let events = out.take();
    assert_eq!(field(&events, "line"), [&json!("one"), &json!("two")]);
    assert_eq!(field(&events, "line_number"), [&json!(1), &json!(2)]);
    f.engine.pass(&out).await.unwrap();
    assert!(out.take().is_empty());
    f.append("app.log", "three\nfou");
    f.engine.pass(&out).await.unwrap();
    // min_age 0: the unfinished last line counts as finished.
    assert_eq!(field(&out.take(), "line"), [&json!("three"), &json!("fou")]);
    // Replaced: from the start.
    f.write("app.log", "new\n");
    f.engine.pass(&out).await.unwrap();
    let events = out.take();
    assert_eq!(field(&events, "line"), [&json!("new")]);
    assert_eq!(events[0]["line_number"], 1);
}

#[tokio::test]
async fn lines_start_at_the_end() {
    let f = fixture(json!({"read": "lines", "start_at": "end", "min_age": "1h"}));
    let out = Collect::default();
    f.write("app.log", "old\n");
    f.engine.pass(&out).await.unwrap();
    assert!(out.take().is_empty());
    f.append("app.log", "new\npart");
    f.engine.pass(&out).await.unwrap();
    // The unfinished line waits (the file isn't still for min_age).
    assert_eq!(field(&out.take(), "line"), [&json!("new")]);
}

#[tokio::test]
async fn records_stream_resume_and_move() {
    let settings = json!({
        "read": "records", "format": "csv", "min_age": "0s", "after": "move", "move_to": "done",
        "record_schema": {"fields": [{"key": "id", "type": "I64"}, {"key": "name", "type": "STRING"}]},
        "max_in_flight": 2, "on_error": "emit"
    });
    let f = fixture(settings.clone());
    let rows: String = (0..10).map(|i| format!("{i},n{i}\n")).collect();
    f.write("rows.csv", &format!("id,name\n{rows}x,bad\n"));
    // The hub goes away after 4 events: what was confirmed is kept.
    let out = Collect::default();
    *out.lose_after.lock() = Some(4);
    assert!(f.engine.pass(&out).await.is_err());
    assert_eq!(out.take().len(), 4);
    assert!(f.exists("rows.csv"));
    let f = f.restart(settings);
    let out = Collect::default();
    f.engine.pass(&out).await.unwrap();
    let events = out.take();
    let ids: Vec<&Json> = events
        .iter()
        .filter(|e| e["event_type"] == "record")
        .map(|e| &e["record"]["id"])
        .collect();
    // Resumed at the first record not confirmed (at least once: no gaps).
    let first = ids[0].as_i64().unwrap();
    assert!(first <= 4, "{ids:?}");
    assert_eq!(ids.last().unwrap(), &&json!(9));
    let error = events.iter().find(|e| e["event_type"] == "error").unwrap();
    assert_eq!(error["record_index"], 10);
    assert!(!f.exists("rows.csv"));
    assert!(f.exists("done/rows.csv"));
    // The moved file isn't read again.
    f.engine.pass(&out).await.unwrap();
    assert!(out.take().is_empty());
}

#[tokio::test]
async fn bad_files_are_skipped_until_they_change() {
    let f = fixture(
        json!({"read": "records", "format": "json", "min_age": "0s", "on_error": "emit",
                           "record_schema": {"fields": [{"key": "a", "type": "I32"}]}}),
    );
    let out = Collect::default();
    f.write("x.json", "[{\"a\": 1}, {");
    f.engine.pass(&out).await.unwrap();
    let events = out.take();
    assert_eq!(field(&events, "event_type"), ["record", "error"]);
    f.engine.pass(&out).await.unwrap();
    assert!(out.take().is_empty());
    std::thread::sleep(Duration::from_millis(5));
    f.write("x.json", "[{\"a\": 2}]");
    let f = f.restart(
        json!({"read": "records", "format": "json", "min_age": "0s", "emit": "changes",
                             "record_schema": {"fields": [{"key": "a", "type": "I32"}]}}),
    );
    f.engine.pass(&out).await.unwrap();
    assert_eq!(field(&out.take(), "record"), [&json!({"a": 2})]);
}

#[tokio::test]
async fn deleted_after_reading() {
    let f =
        fixture(json!({"read": "metadata", "min_age": "0s", "after": "delete", "recursive": true}));
    let out = Collect::default();
    f.write("sub/a", "x");
    f.engine.pass(&out).await.unwrap();
    assert_eq!(field(&out.take(), "path"), [&json!("sub/a")]);
    assert!(!f.exists("sub/a"));
}

#[tokio::test]
async fn parquet_from_an_object_store_is_copied_to_read() {
    use flwrs_plugin_kit::storage::object::ObjectLocation;
    let dir = tempfile::tempdir().unwrap();
    let settings = Form::parse(&json!({
        "location": {"type": "s3", "bucket": "b", "prefix": "in"},
        "read": "records", "format": "parquet", "min_age": "0s", "after": "delete",
        "record_schema": {"fields": [{"key": "id", "type": "I64"}]}
    }))
    .unwrap()
    .check_in(dir.path())
    .unwrap();
    let Read::Records { format, .. } = &settings.read else {
        panic!()
    };
    let fields = settings.record_schema.clone().unwrap().fields;
    let records = (0..3)
        .map(|i| Value::Object(vec![("id".into(), Value::I64(i))]))
        .collect();
    let bytes = stream::encode_batch(format, records, &fields).unwrap();
    let location: Arc<dyn Location> = Arc::new(ObjectLocation::new(
        Arc::new(object_store::memory::InMemory::new()),
        "in",
        "s3://mem/b/in".into(),
        true,
    ));
    location
        .put("rows.parquet", bytes, IfExists::Fail)
        .await
        .unwrap();
    let record = crate::configure::record_fields(&settings, dir.path(), &mut vec![]).unwrap();
    let state = State::open(&dir.path().join(crate::state::FILE)).unwrap();
    let engine = Engine::new(settings, location.clone(), state, record)
        .with_download_dir(dir.path().join("downloads"));
    let out = Collect::default();
    engine.pass(&out).await.unwrap();
    let ids: Vec<Json> = out
        .take()
        .into_iter()
        .filter(|e| e["event_type"] == "record")
        .map(|e| e["record"]["id"].clone())
        .collect();
    assert_eq!(ids, [json!(0), json!(1), json!(2)]);
    assert!(location.stat("rows.parquet").await.unwrap().is_none());
    // The copy is gone once read.
    assert_eq!(
        std::fs::read_dir(dir.path().join("downloads"))
            .unwrap()
            .count(),
        0
    );
}

/// Two hosts over the same folder, each holding half of the slots: each
/// file is read by one of them, by its key's slot (a key of the file's
/// fields).
#[tokio::test]
async fn files_split_by_slot() {
    use flwrs_plugin::plugin::partition::{KeyPath, key_hash, slot_of};
    split_by("path", |path| {
        let payload = flwrs_types::value::Value::Object(vec![(
            "path".into(),
            flwrs_types::value::Value::String(path.into()),
        )])
        .into_payload()
        .unwrap();
        slot_of(key_hash(&payload, &[KeyPath::parse("path").unwrap()]), 4)
    })
    .await;
}

/// A key of what's in the files (not the files' own fields): they're split
/// by path, and the hub sends each event on by its key.
#[tokio::test]
async fn files_split_by_path_for_other_keys() {
    use flwrs_plugin::plugin::partition::{slot_of, text_hash};
    split_by("text", |path| slot_of(text_hash(path), 4)).await;
}

async fn split_by(key: &str, slot: impl Fn(&str) -> u32) {
    use flwrs_plugin::plugin::partition::KeyPath;
    use flwrs_plugin::plugin::slots::{Held, Slots};
    let host = |slots: std::ops::Range<u32>| {
        let s = Slots::new();
        s.hold_for_tests(Held {
            enabled: true,
            slots: 4,
            epochs: slots.map(|slot| (slot, 1)).collect(),
            key: std::sync::Arc::new(vec![KeyPath::parse(key).unwrap()]),
            ..Default::default()
        });
        s
    };
    let settings = json!({"min_age": "0s", "as_text": true});
    let files = fixture(settings.clone());
    let names: Vec<String> = (0..12).map(|i| format!("f{i}.txt")).collect();
    for name in &names {
        files.write(name, name);
    }
    // A host: an engine over the folder, with a state file of its own.
    let engine = |state: &std::path::Path, slots: Slots| {
        let mut form = settings.clone();
        form["location"] = json!({"type": "local", "root": files.dir.path().join("in")});
        let settings = Form::parse(&form).unwrap().check_in(state).unwrap();
        let location = settings.location.open(state).unwrap();
        let state = State::open(&state.join(crate::state::FILE)).unwrap();
        Engine::new(settings, location, state, None).with_slots(slots)
    };
    let (a_dir, b_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a_engine = engine(a_dir.path(), host(0..2));
    let b = engine(b_dir.path(), host(2..4));
    let (out_a, out_b) = (Collect::default(), Collect::default());
    a_engine.pass(&out_a).await.unwrap();
    b.pass(&out_b).await.unwrap();
    let paths = |events: Vec<Json>| -> Vec<String> {
        events
            .iter()
            .map(|e| e["path"].as_str().unwrap().to_string())
            .collect()
    };
    let (pa, pb) = (paths(out_a.take()), paths(out_b.take()));
    assert!(pa.iter().all(|p| slot(p) < 2), "{pa:?}");
    assert!(pb.iter().all(|p| slot(p) >= 2), "{pb:?}");
    let mut all: Vec<String> = pa.into_iter().chain(pb).collect();
    all.sort();
    let mut expected = names.clone();
    expected.sort();
    assert_eq!(all, expected);
    // Nothing again.
    a_engine.pass(&out_a).await.unwrap();
    b.pass(&out_b).await.unwrap();
    assert!(out_a.take().is_empty() && out_b.take().is_empty());
}

#[tokio::test]
async fn content_as_blobs_goes_through_the_hub() {
    let f = fixture(
        json!({"min_age": "0s", "binary_as": "blob", "on_error": "emit",
                           "max_content_bytes": 4}),
    );
    assert_eq!(
        f.engine
            .out_schema()
            .fields
            .iter()
            .find(|d| d.key == "content")
            .unwrap()
            .r#type(),
        flwrs_plugin::schema::payload::field_type::Enum::BlobRef
    );
    let out = Collect::default();
    f.write("a", "abc");
    f.write("b", "too large");
    // No hub here (the plugin's stopping): the blob can't be made, the file
    // fails for good; max_content_bytes is checked first.
    f.engine.pass(&out).await.unwrap();
    let events = out.take();
    assert_eq!(field(&events, "event_type"), ["error", "error"]);
    assert!(
        events[0]["error"].as_str().unwrap().starts_with("blob:"),
        "{events:?}"
    );
    assert!(
        events[1]["error"]
            .as_str()
            .unwrap()
            .contains("max_content_bytes"),
        "{events:?}"
    );
}
