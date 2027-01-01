//! The codec checked with trellis: the protocol audit, the behaviour tests
//! and the configurator tests in `tests/trellis/`, against the binaries cargo
//! built for this test (the configurator writes the payload schemas).

use flwrs_trellis::testing::TestFile;
use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-codec"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-codec-config"))
}

fn settings(name: &str) -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/trellis")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
async fn follows_the_plugin_protocol() {
    let target = target().with_launch_args(settings("csv.json")).unwrap();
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
        .filter(|p| {
            let name = p.to_string_lossy();
            name.ends_with(".test.toml") || name.ends_with(".configure.toml")
        })
        .collect();
    files.sort();
    assert!(files.len() >= 5);
    for path in files {
        // One event at a time, and several at once (the configurator: once).
        let configures = path.to_string_lossy().ends_with(".configure.toml");
        for threads in ["1", "4"] {
            let mut tester = Tester::new(target());
            let result = if configures {
                tester.run_file(&path).await
            } else {
                let mut file = TestFile::read(&path).unwrap();
                file.args.extend(["--threads".into(), threads.into()]);
                tester.run(&file).await
            };
            assert_eq!(
                result.outcome,
                Outcome::Pass,
                "{}",
                flwrs_trellis::testing::report(std::slice::from_ref(&result))
            );
            if configures {
                break;
            }
        }
    }
}
