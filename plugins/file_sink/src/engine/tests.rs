use super::*;
use crate::settings::Form;
use flwrs_plugin_kit::storage::{ErrorKind as StorageErrorKind, IfExists, Result as StorageResult};
use serde_json::{Value as Json, json};

struct Fixture {
    dir: tempfile::TempDir,
    engine: Engine,
    /// The in schema, as one OBJECT (payloads are shaped by it).
    record: FieldDefinition,
}

fn fixture(settings: Json) -> Fixture {
    engine_in(tempfile::tempdir().unwrap(), settings)
}

fn engine_in(dir: tempfile::TempDir, mut settings: Json) -> Fixture {
    settings["location"] = json!({"type": "local", "root": dir.path().join("out")});
    std::fs::create_dir_all(dir.path().join("out")).unwrap();
    let settings = Form::parse(&settings)
        .unwrap()
        .check_in(dir.path())
        .unwrap();
    let schema = crate::configure::in_schema(&settings, dir.path(), &mut vec![]).unwrap();
    let location = settings.location.open(dir.path()).unwrap();
    let record = FieldDefinition {
        r#type: FieldType::Object as i32,
        object_fields: schema.fields.clone(),
        ..Default::default()
    };
    let engine = Engine::new(
        settings,
        location,
        "node-1".into(),
        schema.fields,
        dir.path().join(SPOOL),
    )
    .unwrap();
    Fixture {
        engine,
        dir,
        record,
    }
}

impl Fixture {
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join("out").join(name))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn files(&self) -> Vec<String> {
        let mut out = vec![];
        let root = self.dir.path().join("out");
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                if e.path().is_dir() {
                    stack.push(e.path());
                } else {
                    let rel = e
                        .path()
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push(rel);
                }
            }
        }
        out.sort();
        out
    }

    async fn send(&self, event: Json) -> Result<(), Failure> {
        let value = flwrs_types::value::from_json(&event, Some(&self.record)).unwrap();
        self.engine
            .consume(
                &value,
                Meta {
                    event_id: "e1",
                    trace_id: "t1",
                    create_time: Some("2026-03-01T10:20:00Z".parse().unwrap()),
                },
            )
            .await
    }

    fn restart(self, settings: Json) -> Fixture {
        drop(self.engine);
        engine_in(self.dir, settings)
    }
}

#[tokio::test]
async fn one_file_per_event() {
    let f = fixture(json!({"path": "{device}/{time:%Y-%m}/{event_id}.txt", "as_text": true}));
    f.send(json!({"content": "hello", "device": "pump"}))
        .await
        .unwrap();
    assert_eq!(f.read("pump/2026-03/e1.txt"), "hello");
    // Overwritten by default (a redelivery writes the same file again).
    f.send(json!({"content": "again", "device": "pump"}))
        .await
        .unwrap();
    assert_eq!(f.read("pump/2026-03/e1.txt"), "again");
    // Field values can't climb out of the root: segments are cleaned.
    f.send(json!({"content": "x", "device": "../up"}))
        .await
        .unwrap();
    assert!(
        f.files().iter().all(|p| p.split('/').all(|s| s != "..")),
        "{:?}",
        f.files()
    );
    assert!(!f.dir.path().join("up").exists());
    let e = f.send(json!({"device": "pump"})).await.unwrap_err();
    assert!(e.message.contains("no content"), "{e:?}");

    let f = f.restart(json!({"path": "{device}.txt", "as_text": true, "if_exists": "unique"}));
    f.send(json!({"content": "1", "device": "d"}))
        .await
        .unwrap();
    f.send(json!({"content": "2", "device": "d"}))
        .await
        .unwrap();
    assert_eq!(f.read("d-1.txt"), "2");
    let f = f.restart(json!({"path": "{device}.txt", "as_text": true, "if_exists": "fail"}));
    let e = f
        .send(json!({"content": "3", "device": "d"}))
        .await
        .unwrap_err();
    assert!(!e.retry, "{e:?}");
}

#[tokio::test]
async fn records_per_event() {
    let f = fixture(
        json!({"path": "{id}.json", "write": "record", "format": "json",
                           "record_schema": {"fields": [{"key": "id", "type": "I64"}, {"key": "v", "type": "F64"}]}}),
    );
    f.send(json!({"id": 7, "v": 1.5})).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Json>(&f.read("7.json")).unwrap(),
        json!({"id": 7, "v": 1.5})
    );
}

#[tokio::test]
async fn appends_lines_and_csv_rows() {
    let f = fixture(
        json!({"path": "{time:%Y%m%d}.log", "mode": "append", "as_text": true,
                           "separator": "\n", "max_open_files": 1}),
    );
    for text in ["one", "two"] {
        f.send(json!({"content": text})).await.unwrap();
    }
    assert_eq!(f.read("20260301.log"), "one\ntwo\n");

    let schema =
        json!({"fields": [{"key": "id", "type": "I64"}, {"key": "name", "type": "STRING"}]});
    let f = f.restart(
        json!({"path": "{name}.csv", "mode": "append", "write": "record", "format": "csv",
                             "record_schema": schema, "max_open_files": 1}),
    );
    f.send(json!({"id": 1, "name": "a"})).await.unwrap();
    f.send(json!({"id": 2, "name": "b"})).await.unwrap(); // closes a.csv (one open)
    f.send(json!({"id": 3, "name": "a"})).await.unwrap();
    assert_eq!(f.read("a.csv"), "id,name\n1,a\n3,a\n");
    assert_eq!(f.read("b.csv"), "id,name\n2,b\n");
}

fn batch_settings(extra: Json) -> Json {
    let mut s = json!({"path": "{time:%H}.csv", "mode": "batch", "write": "record", "format": "csv",
                       "record_schema": {"fields": [{"key": "id", "type": "I64"}, {"key": "at", "type": "DATETIME"}]}});
    s.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    s
}

#[tokio::test]
async fn batches_roll_by_count_and_survive_a_restart() {
    let f = fixture(batch_settings(
        json!({"max_records": 3, "if_exists": "unique"}),
    ));
    for id in 1..=4 {
        f.send(json!({"id": id, "at": "2026-03-01T10:00:00Z"}))
            .await
            .unwrap();
    }
    assert_eq!(f.files(), ["10.csv"]);
    assert_eq!(
        f.read("10.csv"),
        "id,at\n1,2026-03-01T10:00:00Z\n2,2026-03-01T10:00:00Z\n3,2026-03-01T10:00:00Z\n"
    );
    assert_eq!(f.engine.pending().await, [("10.csv".to_string(), 1)]);
    // A crash: the spooled record is picked up again, one cut short is dropped.
    let spool = std::fs::read_dir(f.dir.path().join(SPOOL))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&spool)
        .unwrap()
        .write_all(b"{\"id\": 9")
        .unwrap();
    let f = f.restart(batch_settings(
        json!({"max_records": 3, "if_exists": "unique"}),
    ));
    assert_eq!(f.engine.pending().await, [("10.csv".to_string(), 1)]);
    f.send(json!({"id": 5, "at": "2026-03-01T10:00:00Z"}))
        .await
        .unwrap();
    f.engine.flush().await;
    assert_eq!(f.files(), ["10-1.csv", "10.csv"]);
    assert_eq!(
        f.read("10-1.csv"),
        "id,at\n4,2026-03-01T10:00:00Z\n5,2026-03-01T10:00:00Z\n"
    );
    assert!(f.engine.pending().await.is_empty());
    assert_eq!(
        std::fs::read_dir(f.dir.path().join(SPOOL)).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn batches_roll_by_age() {
    let f = fixture(batch_settings(
        json!({"max_age": "10s", "format": "json", "json_lines": true, "path": "b.jsonl"}),
    ));
    f.send(json!({"id": 1, "at": "2026-03-01T10:00:00Z"}))
        .await
        .unwrap();
    f.engine.tick().await;
    assert!(f.files().is_empty());
    f.engine
        .tick_at(Instant::now() + Duration::from_secs(11))
        .await;
    let text = f.read("b.jsonl");
    assert_eq!(text.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<Json>(&text).unwrap(),
        json!({"id": 1, "at": "2026-03-01T10:00:00Z"})
    );
}

#[tokio::test]
async fn a_batch_that_cant_be_written_is_kept_aside() {
    let f = fixture(batch_settings(
        json!({"if_exists": "fail", "path": "x.csv"}),
    ));
    std::fs::write(f.dir.path().join("out/x.csv"), "there").unwrap();
    f.send(json!({"id": 1, "at": "2026-03-01T10:00:00Z"}))
        .await
        .unwrap();
    f.engine.flush().await;
    assert_eq!(f.read("x.csv"), "there");
    assert_eq!(
        std::fs::read_dir(f.dir.path().join(SPOOL).join("failed"))
            .unwrap()
            .count(),
        1
    );
}

/// A location whose resumable uploads fail (retryably) a number of times,
/// noting what each was given.
struct FailingUploads {
    inner: Arc<dyn Location>,
    fails: parking_lot::Mutex<u32>,
    seen: parking_lot::Mutex<Vec<(Vec<u8>, std::path::PathBuf)>>,
}

#[async_trait::async_trait]
impl Location for FailingUploads {
    fn describe(&self) -> String {
        self.inner.describe()
    }
    fn capabilities(&self) -> flwrs_plugin_kit::storage::Capabilities {
        self.inner.capabilities()
    }
    fn reservation(&self, p: &str) -> Option<flwrs_plugin_kit::storage::Reservation> {
        self.inner.reservation(p)
    }
    async fn list(&self, p: &str, r: bool) -> StorageResult<Vec<flwrs_plugin_kit::storage::Entry>> {
        self.inner.list(p, r).await
    }
    async fn stat(&self, k: &str) -> StorageResult<Option<flwrs_plugin_kit::storage::Entry>> {
        self.inner.stat(k).await
    }
    async fn read(
        &self,
        k: &str,
        o: u64,
    ) -> StorageResult<Box<dyn tokio::io::AsyncRead + Send + Unpin>> {
        self.inner.read(k, o).await
    }
    fn local_path(&self, _: &str) -> Option<std::path::PathBuf> {
        None
    }
    async fn put(&self, k: &str, d: Vec<u8>, i: IfExists) -> StorageResult<Written> {
        self.inner.put(k, d, i).await
    }
    async fn put_file(&self, k: &str, f: &Path, i: IfExists) -> StorageResult<Written> {
        self.inner.put_file(k, f, i).await
    }
    async fn put_file_resumable(
        &self,
        k: &str,
        f: &Path,
        i: IfExists,
        state: &Path,
    ) -> StorageResult<Written> {
        self.seen
            .lock()
            .push((std::fs::read(f).unwrap(), state.to_path_buf()));
        {
            let mut fails = self.fails.lock();
            if *fails > 0 {
                *fails -= 1;
                return Err(StorageError::new(
                    StorageErrorKind::Retryable,
                    "the network",
                ));
            }
        }
        self.inner.put_file_resumable(k, f, i, state).await
    }
    async fn appender(
        &self,
        k: &str,
    ) -> StorageResult<Box<dyn flwrs_plugin_kit::storage::Appender>> {
        self.inner.appender(k).await
    }
    async fn delete(&self, k: &str) -> StorageResult<()> {
        self.inner.delete(k).await
    }
    async fn rename(&self, f: &str, t: &str, i: IfExists) -> StorageResult<Written> {
        self.inner.rename(f, t, i).await
    }
}

#[tokio::test]
async fn a_batch_upload_that_fails_resumes_with_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("out")).unwrap();
    let mut settings = batch_settings(json!({"path": "x.csv"}));
    settings["location"] = json!({"type": "local", "root": dir.path().join("out")});
    let settings = Form::parse(&settings)
        .unwrap()
        .check_in(dir.path())
        .unwrap();
    let schema = crate::configure::in_schema(&settings, dir.path(), &mut vec![]).unwrap();
    let location = Arc::new(FailingUploads {
        inner: settings.location.open(dir.path()).unwrap(),
        fails: parking_lot::Mutex::new(2),
        seen: Default::default(),
    });
    let record = FieldDefinition {
        r#type: FieldType::Object as i32,
        object_fields: schema.fields.clone(),
        ..Default::default()
    };
    let f = Fixture {
        engine: Engine::new(
            settings,
            location.clone(),
            "node-1".into(),
            schema.fields,
            dir.path().join(SPOOL),
        )
        .unwrap(),
        dir,
        record,
    };
    f.send(json!({"id": 1, "at": "2026-03-01T10:00:00Z"}))
        .await
        .unwrap();
    f.engine.flush().await;
    f.engine.flush().await;
    // Kept between attempts: the encoded file and the state's place.
    {
        let seen = location.seen.lock();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], seen[1]);
    }
    // A record joins: encoded again.
    f.send(json!({"id": 2, "at": "2026-03-01T10:00:00Z"}))
        .await
        .unwrap();
    f.engine.flush().await;
    assert_eq!(
        String::from_utf8(location.seen.lock()[2].0.clone()).unwrap(),
        "id,at\n1,2026-03-01T10:00:00Z\n2,2026-03-01T10:00:00Z\n"
    );
    assert_eq!(
        f.read("x.csv"),
        "id,at\n1,2026-03-01T10:00:00Z\n2,2026-03-01T10:00:00Z\n"
    );
    assert_eq!(
        std::fs::read_dir(f.dir.path().join(SPOOL)).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn blob_content_is_read_through_the_hub() {
    let blob = Value::Blob(flwrs_plugin::schema::payload::BlobRef {
        id: "x".into(),
        size: 2,
        ..Default::default()
    });
    let payload = Value::Object(vec![
        ("name".into(), Value::String("a".into())),
        ("content".into(), blob),
    ]);
    // binary_as blob declares it; bytes are still taken.
    let f = fixture(json!({"path": "{name}", "binary_as": "blob"}));
    f.engine
        .consume(
            &Value::Object(vec![
                ("name".into(), Value::String("b".into())),
                ("content".into(), Value::Bytes(b"hi".to_vec())),
            ]),
            Meta::default(),
        )
        .await
        .unwrap();
    assert_eq!(f.read("b"), "hi");
    // No hub here (the plugin's stopping): a failure for good, nothing written.
    for f in [
        f,
        fixture(json!({"path": "{name}", "mode": "append", "separator": "\n"})),
    ] {
        let e = f
            .engine
            .consume(&payload, Meta::default())
            .await
            .unwrap_err();
        assert!(e.message.starts_with("blob:") && !e.retry, "{e:?}");
        assert!(!f.files().contains(&"a".to_string()), "{:?}", f.files());
    }
}
