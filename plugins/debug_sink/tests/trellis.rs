//! The debug sink checked with trellis: the protocol audit (with the
//! event-log case), and blob references kept with their contents (or
//! alone), read back from the log's files, against the binary cargo built
//! for this test.

use flwrs_trellis::{Audit, Outcome, Target, Tester};
use prost::Message;
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-debug-sink"))
}

#[tokio::test]
async fn follows_the_plugin_protocol() {
    let results = Audit::new(target()).run().await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
    assert!(results.iter().any(|r| r.name == "event-log"));
}

/// Runs a test file with its log in `dir`; returns the logged payloads as
/// JSON, in order.
async fn logged(file: &str, dir: &Path) -> Vec<serde_json::Value> {
    let mut tester = Tester::new(target()).var("dir", dir.to_string_lossy());
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/trellis")
        .join(file);
    let result = tester.run_file(&path).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
    let mut out = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "db") {
            continue;
        }
        let db = rusqlite::Connection::open(&path).unwrap();
        let mut rows = db
            .prepare("SELECT payload FROM events ORDER BY seq")
            .unwrap();
        let payloads = rows
            .query_map([], |r| r.get::<_, Vec<u8>>(0))
            .unwrap()
            .map(|p| {
                let p = flwrs_plugin::schema::payload::PluginPayload::decode(p.unwrap().as_slice())
                    .unwrap();
                flwrs_types::json::to_json(&flwrs_types::value::Value::from_payload(&p)).unwrap()
            });
        out.extend(payloads);
    }
    out
}

#[tokio::test]
async fn keeps_blobs_contents() {
    let dir = tempfile::tempdir().unwrap();
    let got = logged("blobs.test.toml", dir.path()).await;
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0]["file"]["text"], "hello blob");
    assert_eq!(got[0]["file"]["blob"]["size"], 10);
    assert_eq!(got[0]["n"], 1);
    // 0, 1, 255: not UTF-8, so base64.
    assert_eq!(got[1]["file"]["base64"], "AAH/");
}

#[tokio::test]
async fn keeps_only_references_when_told_to() {
    let dir = tempfile::tempdir().unwrap();
    let got = logged("refs.test.toml", dir.path()).await;
    assert_eq!(got.len(), 1, "{got:?}");
    // The reference's JSON form alone.
    assert_eq!(got[0]["file"]["blob"]["size"], 10, "{got:?}");
    assert!(got[0]["file"].get("text").is_none());
}
