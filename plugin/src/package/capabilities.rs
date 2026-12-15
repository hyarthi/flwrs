//! A machine's capabilities: what the process can find out itself
//! ([`detect`]) and what **probes** report ([`run_probe`]): programs that
//! print a JSON document of the libraries, accelerators, devices and labels
//! they found. Manifest version 3 targets are matched against the result
//! (see [`super::targets`]).
//!
//! Probe output (`version` 1):
//!
//! ```json
//! { "version": 1,
//!   "capabilities": {
//!     "libraries":    { "gstreamer-1.0": "1.22.0" },
//!     "accelerators": { "cuda": "12.4" },
//!     "devices":      [ { "class": "camera", "name": "/dev/video0" } ],
//!     "labels":       { "rack": "r12" } },
//!   "warnings": [] }
//! ```

use super::targets::{Capabilities, Device, Libc, is_name, text_values};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The probe output format this code reads.
pub const PROBE_FORMAT: u32 = 1;
/// A probe's time unless the caller says otherwise.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most a probe may print.
pub const MAX_PROBE_OUTPUT: usize = 1024 * 1024;
const MAX_DEVICES: usize = 4096;
const MAX_ENTRIES: usize = 1024;

/// What the process can find out about its machine without help: OS,
/// architecture, libc (Linux), CPU features and cores.
pub fn detect() -> Capabilities {
    Capabilities {
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        libc: detect_libc(),
        cpu_features: cpu_features().into_iter().map(String::from).collect(),
        cores: std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1),
        ..Capabilities::default()
    }
}

/// The machine's libc on Linux: glibc's version from `getconf`, else musl's
/// from its loader. Not the libc this program was built against: a static
/// (musl) server still reports the host's glibc.
fn detect_libc() -> Option<Libc> {
    if std::env::consts::OS != "linux" {
        return None;
    }
    if let Some(out) = capture("getconf", &["GNU_LIBC_VERSION"])
        && let Some(version) = out.trim().strip_prefix("glibc ")
    {
        return Some(Libc {
            name: "glibc".into(),
            version: Some(version.trim().into()),
        });
    }
    // musl's loader prints its version on stderr when run as a program.
    for dir in ["/lib", "/usr/lib"] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("ld-musl-") && name.ends_with(".so.1") {
                let version =
                    capture_stderr(&entry.path().to_string_lossy(), &[]).and_then(|text| {
                        text.lines()
                            .find_map(|l| l.trim().strip_prefix("Version ").map(String::from))
                    });
                return Some(Libc {
                    name: "musl".into(),
                    version,
                });
            }
        }
    }
    if let Some(out) = capture("ldd", &["--version"])
        && let Some(line) = out.lines().next()
        && (line.contains("GLIBC") || line.contains("GNU libc"))
    {
        let version = line.split_whitespace().last().map(String::from);
        return Some(Libc {
            name: "glibc".into(),
            version,
        });
    }
    None
}

#[cfg(target_arch = "x86_64")]
fn cpu_features() -> Vec<&'static str> {
    let mut found = vec![];
    macro_rules! check {
        ($($f:tt),*) => {$(
            if std::arch::is_x86_feature_detected!($f) {
                found.push($f);
            }
        )*};
    }
    check!(
        "sse3",
        "ssse3",
        "sse4.1",
        "sse4.2",
        "popcnt",
        "aes",
        "pclmulqdq",
        "avx",
        "avx2",
        "fma",
        "f16c",
        "bmi1",
        "bmi2",
        "avx512f",
        "avx512bw",
        "avx512vl",
        "avx512dq",
        "avx512vnni"
    );
    found
}

#[cfg(target_arch = "aarch64")]
fn cpu_features() -> Vec<&'static str> {
    let mut found = vec![];
    macro_rules! check {
        ($($f:tt),*) => {$(
            if std::arch::is_aarch64_feature_detected!($f) {
                found.push($f);
            }
        )*};
    }
    check!(
        "neon", "aes", "sha2", "crc", "lse", "fp16", "dotprod", "i8mm", "bf16", "sve", "sve2"
    );
    found
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn cpu_features() -> Vec<&'static str> {
    vec![]
}

/// A small system command's stdout, if it ran and succeeded within 2 s.
fn capture(program: &str, args: &[&str]) -> Option<String> {
    let out = run(
        Command::new(program).args(args),
        Duration::from_secs(2),
        64 * 1024,
    )
    .ok()?;
    out.success.then_some(out.stdout)
}

fn capture_stderr(program: &str, args: &[&str]) -> Option<String> {
    let out = run(
        Command::new(program).args(args),
        Duration::from_secs(2),
        64 * 1024,
    )
    .ok()?;
    Some(out.stderr)
}

/// What a probe reported.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProbeReport {
    pub version: u32,
    #[serde(default)]
    pub capabilities: Probed,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The capabilities a probe may add.
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
pub struct Probed {
    #[serde(default, deserialize_with = "text_values")]
    pub libraries: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "text_values")]
    pub accelerators: BTreeMap<String, String>,
    #[serde(default)]
    pub devices: Vec<Device>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Sections this version doesn't know: kept and shown, matched by nothing.
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

impl ProbeReport {
    /// Reads and checks a probe's output.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let report: ProbeReport = serde_json::from_slice(bytes)
            .map_err(|e| format!("its output isn't a probe report: {e}"))?;
        if report.version != PROBE_FORMAT {
            return Err(format!(
                "its output has version {}; this server reads version {PROBE_FORMAT}",
                report.version
            ));
        }
        let c = &report.capabilities;
        let mut errors = vec![];
        for (section, map) in [
            ("libraries", &c.libraries),
            ("accelerators", &c.accelerators),
            ("labels", &c.labels),
        ] {
            if map.len() > MAX_ENTRIES {
                errors.push(format!("{section}: more than {MAX_ENTRIES} entries"));
            }
            for (key, value) in map {
                if !is_name(key) || value.is_empty() || value.len() > 256 {
                    errors.push(format!("{section}: {key:?} = {value:?} is malformed"));
                }
            }
        }
        if c.devices.len() > MAX_DEVICES {
            errors.push(format!("devices: more than {MAX_DEVICES}"));
        }
        for d in &c.devices {
            if !is_name(&d.class) || d.name.is_empty() || d.name.len() > 1024 {
                errors.push(format!("devices: {}/{} is malformed", d.class, d.name));
            }
        }
        if errors.is_empty() {
            Ok(report)
        } else {
            Err(errors.join("; "))
        }
    }
}

/// What [`Capabilities::apply`] did.
#[derive(Debug, Default, PartialEq)]
pub struct Applied {
    /// Keys added (`libraries.gstreamer-1.0`, `devices.camera:/dev/video0`).
    pub added: Vec<String>,
    /// Keys the capabilities already had with another value: kept as they were.
    pub clashes: Vec<String>,
}

impl Capabilities {
    /// Adds what a probe reported. What's already known wins: the machine's
    /// own findings first, then earlier probes; a different value is a clash.
    pub fn apply(&mut self, probed: &Probed) -> Applied {
        let mut applied = Applied::default();
        for (section, have, new) in [
            ("libraries", &mut self.libraries, &probed.libraries),
            ("accelerators", &mut self.accelerators, &probed.accelerators),
            ("labels", &mut self.labels, &probed.labels),
        ] {
            for (key, value) in new {
                match have.get(key) {
                    None => {
                        have.insert(key.clone(), value.clone());
                        applied.added.push(format!("{section}.{key}"));
                    }
                    Some(v) if v == value => {}
                    Some(v) => applied
                        .clashes
                        .push(format!("{section}.{key}: {value:?}, already {v:?}")),
                }
            }
        }
        for device in &probed.devices {
            if !self
                .devices
                .iter()
                .any(|d| d.class == device.class && d.name == device.name)
            {
                self.devices.push(device.clone());
                applied
                    .added
                    .push(format!("devices.{}:{}", device.class, device.name));
            }
        }
        self.devices.sort();
        applied
    }
}

/// How a probe is started: by its file name's extension (`.sh` through `sh`,
/// `.ps1` through PowerShell), else as a program.
pub fn probe_command(executable: &Path) -> Command {
    let ext = executable
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    match ext.as_deref() {
        Some("sh") => {
            let mut c = Command::new("sh");
            c.arg(executable);
            c
        }
        Some("ps1") => {
            let shell = if cfg!(windows) { "powershell" } else { "pwsh" };
            let mut c = Command::new(shell);
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(executable);
            c
        }
        _ => Command::new(executable),
    }
}

/// Runs a probe: a clean environment (`PATH` and Windows' system variables
/// kept), in `work_dir`, within `timeout`, its output at most
/// [`MAX_PROBE_OUTPUT`]. Blocks; run it on a blocking thread.
pub fn run_probe(
    executable: &Path,
    work_dir: &Path,
    timeout: Duration,
) -> Result<ProbeReport, String> {
    let executable = std::path::absolute(executable).unwrap_or(executable.to_path_buf());
    let mut command = probe_command(&executable);
    command.current_dir(work_dir).env_clear();
    for name in ["PATH", "SystemRoot", "SYSTEMROOT", "windir", "PATHEXT"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("FLWRS_PROBE_FORMAT", PROBE_FORMAT.to_string());
    let out = run(&mut command, timeout, MAX_PROBE_OUTPUT).map_err(|e| e.to_string())?;
    if out.truncated {
        return Err(format!("it printed more than {MAX_PROBE_OUTPUT} bytes"));
    }
    if !out.success {
        let detail = out.stderr.trim();
        return Err(if detail.is_empty() {
            "it failed".into()
        } else {
            format!("it failed: {detail}")
        });
    }
    ProbeReport::parse(out.stdout.as_bytes())
}

struct Output {
    success: bool,
    stdout: String,
    stderr: String,
    truncated: bool,
}

#[derive(Debug)]
enum RunError {
    Start(String),
    Timeout(Duration),
    Wait(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Start(e) => write!(f, "it couldn't start: {e}"),
            RunError::Timeout(t) => write!(f, "it didn't finish within {} s", t.as_secs_f64()),
            RunError::Wait(e) => write!(f, "waiting for it: {e}"),
        }
    }
}

/// Runs a command until it exits or its time is up (then it's killed),
/// keeping up to `max` bytes of stdout and the end of stderr.
fn run(command: &mut Command, timeout: Duration, max: usize) -> Result<Output, RunError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| RunError::Start(e.to_string()))?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out_reader = std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut truncated = false;
        let mut buf = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            if kept.len() + n > max {
                truncated = true;
                kept.extend_from_slice(&buf[..max.saturating_sub(kept.len())]);
            } else {
                kept.extend_from_slice(&buf[..n]);
            }
        }
        (kept, truncated)
    });
    let err_reader = std::thread::spawn(move || {
        let mut tail = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 8192 {
                tail.drain(..tail.len() - 4096);
            }
        }
        tail
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Timeout(timeout));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(RunError::Wait(e.to_string())),
        }
    };
    // A process the program left behind may hold the pipes open: don't wait
    // for them past a moment.
    let deadline = Instant::now() + Duration::from_millis(500);
    while !(out_reader.is_finished() && err_reader.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let (stdout, truncated) = if out_reader.is_finished() {
        out_reader.join().unwrap_or_default()
    } else {
        (Vec::new(), false)
    };
    let stderr = if err_reader.is_finished() {
        err_reader.join().unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(Output {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_machine_is_detected() {
        let caps = detect();
        assert_eq!(caps.os, std::env::consts::OS);
        assert_eq!(caps.arch, std::env::consts::ARCH);
        assert!(caps.cores >= 1);
        #[cfg(target_arch = "aarch64")]
        assert!(caps.cpu_features.contains("neon"));
        #[cfg(target_arch = "x86_64")]
        assert!(caps.cpu_features.contains("sse3"));
        if cfg!(target_os = "linux") {
            assert!(caps.libc.is_some(), "a Linux machine has a libc");
        } else {
            assert!(caps.libc.is_none());
        }
    }

    #[test]
    fn reports_are_read_and_checked() {
        let report = ProbeReport::parse(
            br#"{"version": 1, "capabilities": {
                "libraries": {"gstreamer-1.0": "1.22.0"},
                "accelerators": {"nvidia-gpu": 2},
                "devices": [{"class": "camera", "name": "/dev/video0", "label": "door"}],
                "labels": {"rack": "r12"},
                "thermal": {"max_c": 85}},
              "warnings": ["no NPU driver"]}"#,
        )
        .unwrap();
        assert_eq!(report.capabilities.accelerators["nvidia-gpu"], "2");
        assert!(report.capabilities.other.contains_key("thermal"));
        assert_eq!(report.warnings, ["no NPU driver"]);
        assert!(
            ProbeReport::parse(br#"{"version": 2}"#)
                .unwrap_err()
                .contains("version 2")
        );
        assert!(ProbeReport::parse(b"not json").is_err());
        assert!(
            ProbeReport::parse(br#"{"version": 1, "capabilities": {"labels": {"a b": "x"}}}"#)
                .is_err()
        );
        assert!(ProbeReport::parse(br#"{"version": 1, "extra": 1}"#).is_err());
    }

    #[test]
    fn what_is_known_wins() {
        let mut caps = Capabilities::of_platform("linux", "x86_64");
        caps.labels.insert("zone".into(), "a".into());
        let probed = Probed {
            libraries: [("gst".to_string(), "1.22".to_string())].into(),
            labels: [
                ("zone".to_string(), "b".to_string()),
                ("rack".to_string(), "r1".to_string()),
            ]
            .into(),
            devices: vec![Device {
                class: "camera".into(),
                name: "/dev/video0".into(),
                label: None,
            }],
            ..Probed::default()
        };
        let applied = caps.apply(&probed);
        assert_eq!(
            applied.added,
            ["libraries.gst", "labels.rack", "devices.camera:/dev/video0"]
        );
        assert_eq!(applied.clashes, ["labels.zone: \"b\", already \"a\""]);
        assert_eq!(caps.labels["zone"], "a");
        // The same again adds nothing and clashes the same.
        let again = caps.apply(&probed);
        assert!(again.added.is_empty());
        assert_eq!(caps.devices.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn probes_run_and_fail_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let ok = write(
            "ok.sh",
            r#"printf '{"version": %s, "capabilities": {"labels": {"env": "%s"}}}' "$FLWRS_PROBE_FORMAT" "${HOME:-none}""#,
        );
        let report = run_probe(&ok, dir.path(), DEFAULT_PROBE_TIMEOUT).unwrap();
        assert_eq!(
            report.capabilities.labels["env"], "none",
            "a clean environment"
        );

        let fails = write("fails.sh", "echo broken >&2; exit 3");
        assert_eq!(
            run_probe(&fails, dir.path(), DEFAULT_PROBE_TIMEOUT).unwrap_err(),
            "it failed: broken"
        );
        let slow = write("slow.sh", "sleep 5");
        assert!(
            run_probe(&slow, dir.path(), Duration::from_millis(200))
                .unwrap_err()
                .contains("didn't finish")
        );
        let missing = dir.path().join("missing");
        assert!(
            run_probe(&missing, dir.path(), DEFAULT_PROBE_TIMEOUT)
                .unwrap_err()
                .contains("couldn't start")
        );
        let garbage = write("garbage.sh", "echo hello");
        assert!(
            run_probe(&garbage, dir.path(), DEFAULT_PROBE_TIMEOUT)
                .unwrap_err()
                .contains("isn't a probe report")
        );
    }
}
