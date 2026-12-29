//! Builds what the end-to-end tests run, ahead of them.

mod common;

/// The plugins the tests package.
const PLUGINS: [&str; 11] = [
    "crypto",
    "debug_sink",
    "http_push_sink",
    "http_sink",
    "http_source",
    "mqtt_sink",
    "mqtt_source",
    "script_transform",
    "sql_sink",
    "sql_source",
    "ticker",
];

/// The server and every plugin package, one after the other. The tests
/// build what they need themselves; on a cold machine that takes longer than
/// nextest lets a test run, so CI does it first:
/// `cargo test -p flwrs-e2e --test builds -- --ignored`.
#[test]
#[ignore = "run ahead of the other tests on a cold machine (CI)"]
fn everything_the_tests_run() {
    common::server_binary();
    let out = tempfile::tempdir().unwrap();
    for plugin in PLUGINS {
        common::package(plugin, out.path());
    }
}
