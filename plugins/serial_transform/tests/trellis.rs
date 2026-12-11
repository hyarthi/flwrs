//! The serial transform checked with trellis: the protocol audit (with no port:
//! the plugin keeps trying to open it), and commands to a made-up line device
//! on a pseudo-terminal (Unix only), which this file plays.

use flwrs_trellis::{Audit, Outcome, Target, Tester};
use std::path::{Path, PathBuf};

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-serial-transform"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-serial-transform-config"))
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol_without_a_port() {
    let args = serde_json::json!({ "device": "/dev/flwrs-serial-transform-audit-no-such-port" });
    let target = target().with_launch_args(args).unwrap();
    let results = Audit::new(target).run().await;
    // No port: every command is refused as retryable; the protocol holds.
    assert!(
        results
            .iter()
            .all(|r| matches!(r.outcome, Outcome::Pass | Outcome::Skip(_))),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_configurator_derives_the_schemas() {
    let mut tester = Tester::new(target());
    for file in ["gy906.configure.toml", "bad_packet.configure.toml"] {
        let result = tester.run_file(&dir().join(file)).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }
}

#[cfg(unix)]
mod pty {
    use super::*;
    use parking_lot::Mutex;
    use std::io::{Read, Write};
    use std::sync::Arc;

    /// Plays the device on a pseudo-terminal: reads lines (ending in CR) and
    /// answers PING with VAL 7 and OK, BAD with ERROR 3, anything else not at
    /// all. Returns the port's path and the lines it read.
    fn device() -> (String, Arc<Mutex<Vec<String>>>, std::fs::File) {
        let pair = nix::pty::openpty(None, None).unwrap();
        let path = nix::unistd::ttyname(&pair.slave).unwrap();
        let mut master = std::fs::File::from(pair.master);
        let writer = master.try_clone().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let lines = seen.clone();
        std::thread::spawn(move || {
            // Keeps the terminal's other end open while the device runs.
            let _slave = pair.slave;
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            while let Ok(1) = master.read(&mut byte) {
                if byte[0] != b'\r' {
                    line.push(byte[0]);
                    continue;
                }
                let text = String::from_utf8_lossy(&line).into_owned();
                line.clear();
                let answer: &[u8] = match text.as_str() {
                    "PING" => b"VAL 7\rOK\r",
                    "BAD" => b"ERROR 3\r",
                    _ => b"",
                };
                lines.lock().push(text);
                if master.write_all(answer).is_err() {
                    break;
                }
            }
        });
        (path.to_string_lossy().into(), seen, writer)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commands_and_replies() {
        let (path, seen, writer) = device();
        let writer = Arc::new(Mutex::new(writer));
        // The stimulus: the device says something nobody asked for.
        let mut tester = Tester::new(target()).var("pty", path).stimulus(
            move |_: flwrs_trellis::StimulusCtx| {
                let writer = writer.clone();
                async move {
                    writer
                        .lock()
                        .write_all(b"RING\r")
                        .map_err(|e| e.to_string())?;
                    Ok(None)
                }
            },
        );
        let result = tester.run_file(&dir().join("at.test.toml")).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
        // The redelivered PING wasn't written again.
        let seen = seen.lock().clone();
        assert_eq!(seen.iter().filter(|l| *l == "PING").count(), 2, "{seen:?}");
        assert!(
            seen.ends_with(&["BAD".to_string(), "SLOW".to_string()]),
            "{seen:?}"
        );
    }
}
