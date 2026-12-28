//! The file operations transform checked with trellis: the protocol audit,
//! its configurator, and the behaviour tests in `tests/trellis/` on a
//! temporary folder (`${dir}`) and on a bucket of an S3 server in the test
//! process, checked here afterwards.

use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-file-ops"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-file-ops-config"))
}

fn dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")
}

async fn run(file: &str, vars: &[(&str, String)]) {
    // FLWRS_UPDATE=1 writes a configurator's expected values anew.
    let update = file.ends_with(".configure.toml") && std::env::var_os("FLWRS_UPDATE").is_some();
    let mut tester = Tester::new(target()).update(update);
    for (name, value) in vars {
        tester = tester.var(*name, value);
    }
    let result = tester.run_file(&dir().join(file)).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol() {
    let settings = std::fs::read_to_string(dir().join("audit.json")).unwrap();
    let target = target()
        .with_launch_args(serde_json::from_str(&settings).unwrap())
        .unwrap();
    let results = Audit::new(target).run().await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_steps_on_local_files() {
    let tmp = tempfile::tempdir().unwrap();
    run(
        "ops.test.toml",
        &[("dir", tmp.path().to_string_lossy().into_owned())],
    )
    .await;
    let read = |p: &str| std::fs::read_to_string(tmp.path().join(p)).ok();
    assert_eq!(read("done/a.txt").as_deref(), Some("hello"));
    assert_eq!(read("copies/b.txt").as_deref(), Some("world"));
    // The second a.txt couldn't be moved: it's still in in/.
    assert_eq!(read("in/a.txt").as_deref(), Some("hello"));
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_and_reads_blobs() {
    let tmp = tempfile::tempdir().unwrap();
    run(
        "blob.test.toml",
        &[("dir", tmp.path().to_string_lossy().into_owned())],
    )
    .await;
    let read = |p: &str| std::fs::read(tmp.path().join(p)).ok();
    assert_eq!(read("in/a.txt").as_deref(), Some(&b"hello"[..]));
    assert_eq!(read("in/b.bin").as_deref(), Some(&[0u8, 255][..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_steps_on_s3() {
    use flwrs_plugin_kit::storage::s3_test_server::{S3TestServer, SECRET_KEY};
    let tmp = tempfile::tempdir().unwrap();
    let server = S3TestServer::start(tmp.path()).await;
    server.bucket("data");
    run(
        "s3.test.toml",
        &[
            ("endpoint", server.endpoint.clone()),
            ("secret", SECRET_KEY.into()),
        ],
    )
    .await;
    let read = |p: &str| std::fs::read_to_string(tmp.path().join("data/ops").join(p)).ok();
    assert_eq!(read("done/a.txt").as_deref(), Some("hello"));
    assert_eq!(read("copies/b.txt").as_deref(), Some("world"));
    assert_eq!(read("in/a.txt").as_deref(), Some("hello"));
}

#[tokio::test(flavor = "multi_thread")]
async fn configures() {
    run("ops.configure.toml", &[("dir", "files".into())]).await;
    run("blob.configure.toml", &[("dir", "files".into())]).await;
}
