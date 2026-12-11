//! The file source checked with trellis: the protocol audit and the
//! behaviour tests in `tests/trellis/`, against the binaries cargo built for
//! this test (the configurator writes the out schema). A stimulus writes
//! files into a temporary folder the node reads (`${dir}`), or that an S3
//! server in the test process serves.

use flwrs_trellis::stimulus::Stimulus;
use flwrs_trellis::{Audit, Outcome, StimulusCtx, Target, Tester};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-file-source"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-file-source-config"))
}

/// A stimulus calling `write(dir, n)` for n = 1, 2, …
fn writer(dir: PathBuf, write: fn(&Path, u32)) -> impl Stimulus {
    let n = Arc::new(AtomicU32::new(0));
    move |_: StimulusCtx| {
        let n = n.fetch_add(1, Ordering::SeqCst) + 1;
        let dir = dir.clone();
        Box::pin(async move {
            write(&dir, n);
            Ok(None)
        })
    }
}

/// in<n>.csv with two rows, written beside and renamed (never seen half
/// written).
fn csv_file(dir: &Path, n: u32) {
    let (a, b) = (2 * n - 1, 2 * n);
    let tmp = dir.join(format!(".in{n}.tmp"));
    std::fs::write(&tmp, format!("id,name\n{a},a{a}\n{b},a{b}\n")).unwrap();
    std::fs::rename(tmp, dir.join(format!("in{n}.csv"))).unwrap();
}

fn log_line(dir: &Path, n: u32) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("app.log"))
        .unwrap();
    writeln!(f, "line {n}").unwrap();
}

async fn run(file: &str, write: fn(&Path, u32)) {
    let dir = tempfile::tempdir().unwrap();
    let mut tester = Tester::new(target())
        .var("dir", dir.path().to_string_lossy())
        .stimulus(writer(dir.path().to_path_buf(), write));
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
    let dir = tempfile::tempdir().unwrap();
    let args = serde_json::json!({
        "location": { "type": "local", "root": dir.path() },
        "read": "metadata",
        "min_age": "0s",
    });
    let target = target().with_launch_args(args).unwrap();
    let results = Audit::new(target)
        .stimulus(writer(dir.path().to_path_buf(), csv_file))
        .run()
        .await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_records_and_moves_files() {
    run("records.test.toml", csv_file).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_records_from_s3() {
    use flwrs_plugin_kit::storage::s3_test_server::{S3TestServer, SECRET_KEY};
    let root = tempfile::tempdir().unwrap();
    let server = S3TestServer::start(root.path()).await;
    let prefix = root.path().join("data/in");
    std::fs::create_dir_all(&prefix).unwrap();
    let mut tester = Tester::new(target())
        .var("endpoint", &server.endpoint)
        .var("secret", SECRET_KEY)
        .stimulus(writer(prefix.clone(), csv_file));
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis/s3.test.toml");
    let result = tester.run_file(&path).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
    // The first was moved before the restart (the second may not be yet).
    assert!(prefix.join("done/in1.csv").exists());
    assert!(!prefix.join("in1.csv").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_a_growing_file() {
    run("lines.test.toml", log_line).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn configures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis");
    for file in ["sample.configure.toml", "unknown.configure.toml"] {
        // FLWRS_UPDATE=1 writes the expected values anew.
        let mut tester = Tester::new(target()).update(std::env::var_os("FLWRS_UPDATE").is_some());
        let result = tester.run_file(&dir.join(file)).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}
