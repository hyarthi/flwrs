//! The machine under test (a *target*): its file, commands run on it (over
//! ssh, or here for `local`), its facts, its clock, and its sampler.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

/// The sampler, copied to the target at deploy (`remote/sample.py`).
pub const SAMPLER: &str = include_str!("sample.py");
const FACTS: &str = include_str!("facts.py");

/// `targets/<name>.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    #[serde(skip)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// What packages are built for: `linux-aarch64`, `macos-aarch64`, ...
    pub platform: String,
    /// How the load machine reaches the target.
    pub address: String,
    /// How the target reaches the load machine (sinks, the MQTT broker).
    pub loadgen_address: String,
    /// The suite's folder on the target (relative to the login's home).
    pub dir: String,
    #[serde(default)]
    pub ssh: Option<Ssh>,
    /// The CPU frequency governor runs need (Linux), e.g. `performance`:
    /// checked before a run, set for it if `sudo -n` may, and put back after.
    #[serde(default)]
    pub cpu_governor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ssh {
    pub host: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
}

/// This machine's platform, as packages name it.
pub fn host_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

impl Machine {
    /// `local`, or `<targets>/<name>.toml`.
    pub fn load(targets: &Path, state: &Path, name: &str) -> Result<Self> {
        if name == "local" {
            return Ok(Self {
                name: "local".into(),
                description: Some("this machine (load generator on the same machine)".into()),
                platform: host_platform(),
                address: "127.0.0.1".into(),
                loadgen_address: "127.0.0.1".into(),
                dir: state.join("local").display().to_string(),
                ssh: None,
                cpu_governor: None,
            });
        }
        let path = targets.join(format!("{name}.toml"));
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "no target {} (copy {})",
                path.display(),
                targets.join("example.toml").display()
            )
        })?;
        let mut m: Machine =
            toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        m.name = name.into();
        Ok(m)
    }
}

fn expand_home(p: &str) -> String {
    match (p.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => p.into(),
    }
}

/// Runs commands on the target: over ssh, or here (`sh -c`) for `local`.
#[derive(Clone)]
pub struct Shell {
    pub machine: Arc<Machine>,
    /// `ssh [options] [user@]host`, without the command.
    ssh: Option<Vec<String>>,
}

pub fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c))
    {
        return s.into();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Shell {
    pub fn new(machine: Machine) -> Self {
        let ssh = machine.ssh.as_ref().map(|s| {
            let mut a: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=5"]
                .map(String::from)
                .into();
            a.extend(ssh_options(s));
            a.push(login(s));
            a
        });
        Self {
            machine: Arc::new(machine),
            ssh,
        }
    }

    pub fn is_local(&self) -> bool {
        self.ssh.is_none()
    }

    /// The suite's folder on the target, quoted for the shell.
    pub fn dir(&self) -> String {
        quote(&self.machine.dir)
    }

    fn command(&self, command: &str) -> Command {
        match &self.ssh {
            None => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(command);
                c
            }
            Some(a) => {
                let mut c = Command::new(&a[0]);
                c.args(&a[1..]).arg(command);
                c
            }
        }
    }

    /// Runs a command; its stdout, or an error with its output.
    pub async fn run(&self, command: &str) -> Result<String> {
        let out = self
            .command(command)
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("running {command:?}"))?;
        if !out.status.success() {
            bail!(
                "{command:?} on {}: {}\n{}{}",
                self.machine.name,
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Runs a command whose failure doesn't matter; its stdout.
    pub async fn try_run(&self, command: &str) -> String {
        match self.command(command).stdin(Stdio::null()).output().await {
            Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
            Err(_) => String::new(),
        }
    }

    /// A long-lived command with its stdin and stdout piped.
    pub fn spawn(&self, command: &str) -> Result<Child> {
        Ok(self
            .command(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?)
    }

    /// Copies files into `dest` (relative to the target's folder).
    pub async fn push(&self, sources: &[PathBuf], dest: &str) -> Result<()> {
        let mut c = Command::new("rsync");
        match &self.machine.ssh {
            None => {
                let d = Path::new(&self.machine.dir).join(dest);
                std::fs::create_dir_all(&d)?;
                c.arg("-a").args(sources).arg(format!("{}/", d.display()));
            }
            Some(s) => {
                self.run(&format!("mkdir -p {}/{}", self.dir(), quote(dest)))
                    .await?;
                let mut e = vec!["ssh".to_string()];
                e.extend(ssh_options(s).iter().map(|o| quote(o)));
                c.arg("-az")
                    .arg("-e")
                    .arg(e.join(" "))
                    .args(sources)
                    .arg(format!("{}:{}/{}/", login(s), self.machine.dir, dest));
            }
        }
        let status = c.status().await.context("running rsync")?;
        if !status.success() {
            bail!(
                "copying {sources:?} to {}: rsync {status}",
                self.machine.name
            );
        }
        Ok(())
    }

    /// The target's hardware and OS (`facts.py`).
    pub async fn facts(&self) -> Result<Value> {
        let out = self.run(&format!("python3 -c {}", quote(FACTS))).await?;
        Ok(serde_json::from_str(&out)?)
    }

    /// The target's clock minus this one's (ns), by the closest of 20 round
    /// trips over one session.
    pub async fn clock_offset(&self) -> Result<i64> {
        if self.is_local() {
            return Ok(0);
        }
        let mut child = self.spawn(
            "exec python3 -u -c 'import sys,time\nfor _ in sys.stdin: print(time.time_ns(), flush=True)'",
        )?;
        let mut stdin = child.stdin.take().context("stdin")?;
        let mut lines = BufReader::new(child.stdout.take().context("stdout")?).lines();
        let mut best: Option<(i128, i128)> = None;
        for _ in 0..20 {
            let t0 = wall_ns();
            stdin.write_all(b"x\n").await?;
            stdin.flush().await?;
            let theirs: i128 = lines
                .next_line()
                .await?
                .context("the target's clock didn't answer")?
                .trim()
                .parse()?;
            let t1 = wall_ns();
            if best.is_none_or(|b| t1 - t0 < b.0) {
                best = Some((t1 - t0, theirs - (t0 + t1) / 2));
            }
        }
        let _ = child.kill().await;
        Ok(best.map(|b| b.1).unwrap_or(0) as i64)
    }

    /// The CPU frequency governor of every core (Linux; none elsewhere).
    pub async fn governors(&self) -> Vec<String> {
        self.try_run("cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor 2>/dev/null")
            .await
            .split_whitespace()
            .map(String::from)
            .collect()
    }

    /// Sets every core's governor with `sudo -n` (no password asked).
    pub async fn set_governor(&self, governor: &str) -> Result<()> {
        let g = quote(governor);
        self.run(&format!(
            "sudo -n sh -c 'for f in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do echo {g} > $f; done'"
        ))
        .await
        .map(|_| ())
    }
}

fn ssh_options(s: &Ssh) -> Vec<String> {
    let mut a = Vec::new();
    if let Some(i) = &s.identity {
        a.push("-i".into());
        a.push(expand_home(i));
    }
    a.extend(s.options.iter().cloned());
    a
}

fn login(s: &Ssh) -> String {
    match &s.user {
        Some(u) => format!("{u}@{}", s.host),
        None => s.host.clone(),
    }
}

pub fn wall_ns() -> i128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// Seconds since the epoch, as the sampler's times are.
pub fn wall_s() -> f64 {
    wall_ns() as f64 / 1e9
}

/// The target's sampler (`sample.py`, one JSON line a second) over a
/// long-lived session.
pub struct Sampler {
    child: Child,
    pub samples: Arc<parking_lot::Mutex<Vec<Value>>>,
}

impl Sampler {
    pub fn start(shell: &Shell) -> Result<Self> {
        let mut child = shell.spawn(&format!(
            "exec python3 -u {}/remote/sample.py 1 flwrs-app",
            shell.dir()
        ))?;
        let samples = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut lines = BufReader::new(child.stdout.take().context("stdout")?).lines();
        let s = samples.clone();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    s.lock().push(v);
                }
            }
        });
        Ok(Self { child, samples })
    }

    pub async fn stop(mut self) {
        let _ = self.child.kill().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_keeps_plain_words_and_quotes_the_rest() {
        assert_eq!(quote("flwrs-bench"), "flwrs-bench");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
    }
}
