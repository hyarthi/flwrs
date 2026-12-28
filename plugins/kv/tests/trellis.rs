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

/// counter.json with `backend` instead of its SQLite file.
fn with_backend(backend: serde_json::Value) -> Target {
    let mut args: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir().join("counter.json")).unwrap())
            .unwrap();
    args["backend"] = backend;
    target().with_launch_args(args).unwrap()
}

async fn run(target: Target, file: &str) {
    let mut tester = Tester::new(target);
    let result = tester.run_file(&dir().join(file)).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

#[tokio::test]
async fn behaves_on_the_server() {
    run(
        with_backend(serde_json::json!({"type": "server"})),
        "node.test.toml",
    )
    .await;
}

/// The node's own tables on every database the test variables name.
#[tokio::test]
async fn behaves_on_databases() {
    use flwrs_plugin_kit::sql::{mysql, postgres, testing::test_name};
    let mut servers = vec![];
    // (The test files name no pooler.)
    if let Some(pg) = postgres::test_config().and_then(|c| c.direct()) {
        let schema = test_name();
        let cleanup = postgres::drop_later(&pg, &schema);
        servers.push(("postgres", pg.url.clone(), schema, cleanup));
    }
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(url) = std::env::var(format!("{var}_DIRECT")).or_else(|_| std::env::var(var)) else {
            continue;
        };
        let schema = test_name();
        let cleanup = mysql::drop_later(&url, &schema);
        servers.push(("mysql", url, schema, cleanup));
    }
    for (kind, url, schema, _cleanup) in servers {
        for (file, name) in [("node.test.toml", "kv"), ("fenced.test.toml", "kv_fenced")] {
            let backend = serde_json::json!({"type": "database", "connection":
                {"type": kind, "url": url, "tls": "disable"}, "schema": schema, "name": name});
            run(with_backend(backend), file).await;
        }
    }
}
