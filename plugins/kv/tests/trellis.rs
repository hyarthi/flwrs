//! The kv transform checked with trellis: the protocol audit and the
//! behaviour tests in `tests/trellis/`, against the binaries cargo built for
//! this test (the configurator writes the payload schemas). The Redis test
//! runs when `FLWRS_TEST_REDIS` names a server (`redis://127.0.0.1:6379`).

use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-kv"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-kv-config"))
}

fn dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")
}

#[tokio::test]
async fn follows_the_plugin_protocol() {
    let settings = std::fs::read_to_string(dir().join("counter.json")).unwrap();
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

#[tokio::test]
async fn behaves() {
    let mut tester = Tester::new(target());
    let result = tester.run_file(&dir().join("counter.test.toml")).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

#[tokio::test]
async fn behaves_on_redis() {
    let Ok(url) = std::env::var("FLWRS_TEST_REDIS") else {
        eprintln!("FLWRS_TEST_REDIS isn't set: skipped");
        return;
    };
    let ns = format!("flwrs-trellis-{}-{}", std::process::id(), unique());
    let mut tester = Tester::new(target()).var("redis", &url).var("ns", &ns);
    let result = tester.run_file(&dir().join("redis.toml")).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

/// A namespace per run: the server keeps what earlier runs wrote.
fn unique() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

#[tokio::test(flavor = "multi_thread")]
async fn configures() {
    for file in ["counter.configure.toml", "bad_key.configure.toml"] {
        // FLWRS_UPDATE=1 writes the expected values anew.
        let mut tester = Tester::new(target()).update(std::env::var_os("FLWRS_UPDATE").is_some());
        let result = tester.run_file(&dir().join(file)).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}
