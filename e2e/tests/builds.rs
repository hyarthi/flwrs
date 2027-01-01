//! Builds what the end-to-end tests run, ahead of them.

mod common;

/// The plugins the tests package.
const PLUGINS: [&str; 13] = [
    "crypto",
    "debug_sink",
    "http_push_sink",
    "http_sink",
    "http_source",
    "kv",
    "mqtt_sink",
    "mqtt_source",
    "script_transform",
    "sql_cdc",
    "sql_sink",
    "sql_source",
    "ticker",
];

/// The server and every plugin package. Tests build what they need
/// themselves, but on a cold machine that takes longer than nextest lets a
/// test run, so CI does it first:
/// `cargo test -p flwrs-e2e --test builds -- --ignored`.
///
/// With `FLWRS_E2E_BUILT` they go into that folder, for tests run with the
/// same variable, also on other machines. All of them are then built in one
/// target folder, the workspace's: from scratch, compiling the dependencies
/// once matters more than what `common::target_dir` avoids.
#[test]
#[ignore = "run ahead of the other tests on a cold machine (CI)"]
fn everything_the_tests_run() {
    let Some(built) = common::built() else {
        common::server_binary();
        let out = tempfile::tempdir().unwrap();
        for plugin in PLUGINS {
            common::package(plugin, out.path());
        }
        return;
    };
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| common::root().join("target"));
    std::fs::create_dir_all(&built).unwrap();
    let server = common::build_server(&target);
    std::fs::copy(&server, built.join(server.file_name().unwrap())).unwrap();
    for plugin in PLUGINS {
        let folder = built.join(plugin);
        // Only this build's package in it.
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        common::build_package(plugin, &folder, &target);
        let program = common::program_name(plugin);
        std::fs::copy(target.join("debug").join(&program), folder.join(&program)).unwrap();
    }
}
