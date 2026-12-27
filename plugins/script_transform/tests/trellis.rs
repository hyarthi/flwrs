//! The script transform checked with trellis, as a dev-dependency: the
//! protocol audit and the behaviour tests in `tests/trellis/`, against the
//! binary cargo built for this test.

use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-script-transform"))
}

fn launch_args() -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis/counter.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// With its state on the server it offers `SLOTS`: the audit's slots case
/// (and the state case) run.
#[tokio::test]
async fn follows_the_plugin_protocol_with_its_state_on_the_server() {
    let args: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis/server.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let target = target().with_launch_args(args).unwrap();
    let results = Audit::new(target)
        .only(&["slots".into(), "state".into(), "handshake".into()])
        .run()
        .await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test]
async fn follows_the_plugin_protocol() {
    let target = target().with_launch_args(launch_args()).unwrap();
    let results = Audit::new(target).run().await;
    assert!(
        results.iter().all(|r| r.outcome == Outcome::Pass),
        "{}",
        flwrs_trellis::report(&results)
    );
}

async fn run(tester: Tester, file: &str) {
    let mut tester = tester;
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

#[tokio::test]
async fn keeps_state_exactly_once() {
    run(Tester::new(target()), "counter.test.toml").await;
}

#[tokio::test]
async fn keeps_state_on_the_server() {
    run(Tester::new(target()), "server.test.toml").await;
}

/// The `database` backend on every server the test variables name: a
/// schema of the test's own, made by the plugin and dropped afterwards.
#[tokio::test]
async fn keeps_state_in_a_database() {
    use flwrs_plugin_kit::sql::{mysql, postgres, testing::test_name};
    let mut servers = vec![];
    if let Some(pg) = postgres::test_config() {
        let schema = test_name();
        let cleanup = postgres::drop_later(&pg, &schema);
        let connection = ("postgres", pg.url.clone());
        servers.push(("postgres", connection, schema, cleanup));
    }
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(url) = std::env::var(var) else {
            continue;
        };
        let schema = test_name();
        let cleanup = mysql::drop_later(&url, &schema);
        let connection = ("mysql", url.clone());
        servers.push((var, connection, schema, cleanup));
    }
    for (name, connection, schema, _cleanup) in servers {
        eprintln!("{name}");
        let tester = Tester::new(target())
            .var("db_type", connection.0)
            .var("db_url", connection.1)
            .var("schema", schema);
        run(tester, "database.test.toml").await;
    }
}
