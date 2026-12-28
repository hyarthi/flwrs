//! The file sink checked with trellis: the protocol audit and the behaviour
//! tests in `tests/trellis/`, against the binaries cargo built for this test
//! (the configurator writes the in schema). The node writes into a
//! temporary folder (`${dir}`), or a bucket of an S3 server in the test
//! process, checked here afterwards.

use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-file-sink"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-file-sink-config"))
}

async fn run(file: &str, dir: &Path) {
    run_with(file, &[("dir", dir.to_string_lossy().into_owned())]).await
}

async fn run_with(file: &str, vars: &[(&str, String)]) {
    let mut tester = Tester::new(target());
    for (name, value) in vars {
        tester = tester.var(*name, value);
    }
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
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let target = target()
        .with_launch_args(serde_json::json!({
            "location": { "type": "local", "root": "out" },
            "path": "{event_id}.bin",
        }))
        .unwrap();
    let results = Audit::new(target).run().await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_a_file_per_event() {
    let dir = tempfile::tempdir().unwrap();
    run("per_event.test.toml", dir.path()).await;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pump-1/a.txt")).unwrap(),
        "hello"
    );
    assert!(!dir.path().join("pump-1/b.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_blobs() {
    let dir = tempfile::tempdir().unwrap();
    run("blob.test.toml", dir.path()).await;
    assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(dir.path().join("b.bin")).unwrap(), [0, 255]);
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_objects_to_s3() {
    use flwrs_plugin_kit::storage::s3_test_server::{S3TestServer, SECRET_KEY};
    let dir = tempfile::tempdir().unwrap();
    let server = S3TestServer::start(dir.path()).await;
    server.bucket("data");
    run_with(
        "s3.test.toml",
        &[
            ("endpoint", server.endpoint.clone()),
            ("secret", SECRET_KEY.into()),
        ],
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("data/out/pump-1/a.txt")).unwrap(),
        "hello"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_batches() {
    let dir = tempfile::tempdir().unwrap();
    run("batch.test.toml", dir.path()).await;
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
    assert_eq!(read("readings.csv"), "id,temp\n1,21.5\n2,22.5\n");
    assert_eq!(read("readings-1.csv"), "id,temp\n3,23.5\n4,24.5\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn configures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis");
    for file in [
        "sample.configure.toml",
        "unknown.configure.toml",
        "blob.configure.toml",
    ] {
        // FLWRS_UPDATE=1 writes the expected values anew.
        let mut tester = Tester::new(target())
            .update(std::env::var_os("FLWRS_UPDATE").is_some())
            .var("dir", "out");
        let result = tester.run_file(&dir.join(file)).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}
