//! The validate transform checked with trellis: the protocol audit and the
//! behaviour tests in `tests/trellis/`, against the binaries cargo built for
//! this test (the configurator writes the payload schemas).

use flwrs_trellis::testing::TestFile;
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-validate"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-validate-config"))
}

fn settings(name: &str) -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/trellis")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
async fn follows_the_plugin_protocol() {
    let target = target()
        .with_launch_args(settings("readings.json"))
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
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".test.toml"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 3);
    for path in files {
        // One event at a time, and several at once.
        for threads in ["1", "4"] {
            let mut tester = Tester::new(target());
            let mut file = TestFile::read(&path).unwrap();
            file.args.extend(["--threads".into(), threads.into()]);
            let result = tester.run(&file).await;
            assert_eq!(
                result.outcome,
                Outcome::Pass,
                "{}",
                flwrs_trellis::testing::report(std::slice::from_ref(&result))
            );
        }
    }
}
