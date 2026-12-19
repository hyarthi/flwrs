//! The accumulator checked with trellis, as a dev-dependency: the
//! protocol audit and the behaviour tests in `tests/trellis/`, against the
//! binary cargo built for this test.

use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-accumulator"))
}

fn launch_args() -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis/sum.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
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

#[tokio::test]
async fn closes_windows_on_time() {
    let mut tester = Tester::new(target());
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis/session.test.toml");
    let result = tester.run_file(&path).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

async fn run_kept(state: serde_json::Value, vars: &[(&str, String)]) {
    let mut args = launch_args();
    args["state"] = state;
    let mut tester = Tester::new(target().with_launch_args(args).unwrap());
    for (k, v) in vars {
        tester = tester.var(*k, v.clone());
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis/session_kept.test.toml");
    let result = tester.run_file(&path).await;
    assert_eq!(
        result.outcome,
        Outcome::Pass,
        "{}",
        flwrs_trellis::testing::report(std::slice::from_ref(&result))
    );
}

#[tokio::test]
async fn closes_windows_with_the_state_on_the_server() {
    run_kept(serde_json::json!({"backend": "server"}), &[]).await;
}

/// Windows closed by the timer task commit through the database too.
#[tokio::test]
async fn closes_windows_with_the_state_in_a_database() {
    use flwrs_plugin_kit::sql::{mysql, postgres, testing::test_name};
    let mut servers = vec![];
    if let Some(pg) = postgres::test_config() {
        let schema = test_name();
        let cleanup = postgres::drop_later(&pg, &schema);
        servers.push(("postgres", pg.url.clone(), schema, cleanup));
    }
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(url) = std::env::var(var) else {
            continue;
        };
        let schema = test_name();
        let cleanup = mysql::drop_later(&url, &schema);
        servers.push(("mysql", url, schema, cleanup));
    }
    for (kind, url, schema, _cleanup) in servers {
        let state = serde_json::json!({"backend": "database", "database": {
            "connection": {"type": kind, "url": url, "tls": "disable"},
            "schema": schema}});
        run_kept(state, &[]).await;
    }
}
