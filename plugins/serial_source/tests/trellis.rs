//! The serial source checked with trellis: the protocol audit (with no port:
//! the plugin keeps trying to open it), and messages written to a
//! pseudo-terminal standing in for a serial port (Unix only), decoded or not;
//! and the configurator.

use flwrs_trellis::{Audit, Outcome, StimulusCtx, Target, Tester};
use std::path::{Path, PathBuf};

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_flwrs-serial-source"))
        .with_configurator_executable(env!("CARGO_BIN_EXE_flwrs-serial-source-config"))
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_plugin_protocol_without_a_port() {
    let args = serde_json::json!({ "device": "/dev/flwrs-serial-source-audit-no-such-port" });
    let target = target().with_launch_args(args).unwrap();
    let results = Audit::new(target).run().await;
    // No port, so no events: data-events is skipped, everything else passes.
    assert!(
        results
            .iter()
            .all(|r| matches!(r.outcome, Outcome::Pass | Outcome::Skip(_))),
        "{}",
        flwrs_trellis::report(&results)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_configurator_derives_the_out_schema() {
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
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::sync::Arc;
    use std::time::Duration;

    /// A pseudo-terminal: the plugin opens its other end by path.
    struct Pty {
        master: Arc<Mutex<std::fs::File>>,
        path: String,
        _slave: OwnedFd,
    }

    fn pty() -> Pty {
        let pair = nix::pty::openpty(None, None).unwrap();
        let path = nix::unistd::ttyname(&pair.slave).unwrap();
        Pty {
            master: Arc::new(Mutex::new(std::fs::File::from(pair.master))),
            path: path.to_string_lossy().into(),
            _slave: pair.slave,
        }
    }

    /// Runs a test file; each stimulus writes the next of `writes`.
    async fn run(file: &str, writes: Vec<Vec<u8>>) {
        let pty = pty();
        let master = pty.master.clone();
        let mut next = 0usize;
        let mut tester =
            Tester::new(target())
                .var("pty", pty.path.clone())
                .stimulus(move |_: StimulusCtx| {
                    let bytes = writes.get(next).cloned().unwrap_or_default();
                    let first = next == 0;
                    next += 1;
                    let master = master.clone();
                    async move {
                        // The port is opened as the plugin starts, and what came
                        // before that is flushed: give it a moment the first time.
                        if first {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        master.lock().write_all(&bytes).map_err(|e| e.to_string())?;
                        Ok(None)
                    }
                });
        let result = tester.run_file(&dir().join(file)).await;
        assert_eq!(
            result.outcome,
            Outcome::Pass,
            "{}",
            flwrs_trellis::testing::report(std::slice::from_ref(&result))
        );
    }

    const GY: [u8; 9] = [0x5A, 0x5A, 0x45, 0x04, 0x09, 0x74, 0x0A, 0x6B, 0xEF];

    #[tokio::test(flavor = "multi_thread")]
    async fn decodes_the_thermometer() {
        let mut corrupt = GY;
        corrupt[8] ^= 0x10;
        let mut noisy = vec![0x00, 0x14, 0x5A];
        noisy.extend(corrupt);
        noisy.extend(GY);
        let mut other = GY;
        other[2] = 0x15;
        other[8] = other[8].wrapping_sub(0x30);
        run("gy906.test.toml", vec![GY.to_vec(), noisy, other.to_vec()]).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn message_types_in_lines() {
        let lines = ["T=-1.5\r\n", "S ready\n", "hello\n", "T=3\n"];
        run(
            "lines.test.toml",
            lines.iter().map(|l| l.as_bytes().to_vec()).collect(),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn raw_lines() {
        let lines = ["T=-1.5\n", "S ready\n"];
        run(
            "raw_lines.test.toml",
            lines.iter().map(|l| l.as_bytes().to_vec()).collect(),
        )
        .await;
    }
}
