//! The debug sink checked with trellis: the protocol audit (with the
//! event-log case), against the binary cargo built for this test.

use flwrs_trellis::{Audit, Outcome, Target};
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
