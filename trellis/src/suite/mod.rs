//! The benchmark suite: a flwrs server and its plugins measured on a machine
//! (the *target*), with the load generated and timed on this one.
//!
//! A suite folder holds `scenarios/<family>/<tier>.toml` (files with
//! versions, so runs on different machines compare like for like),
//! `targets/<name>.toml` (the machines), `results/<target>/<run>/`, and the
//! git-ignored `.build/` (kits per platform) and `.state/` (deploys, models,
//! quick runs). Commands: [`build::build`] (a kit from a flwrs checkout),
//! [`run::deploy`], [`run::run`], [`list`], [`results::report`].
//!
//! The target runs only the server and its plugins (plus `sample.py`, a
//! once-a-second sampler, and `curl` for installs); it needs Python 3. Every
//! event the load generator ([`loadgen`]) sends carries its id and send time,
//! and comes back through a sink, so latency is measured end to end on one
//! clock.

pub mod build;
pub mod loadgen;
pub mod machine;
pub mod results;
pub mod run;
pub mod scenario;
pub mod server;

use std::path::{Path, PathBuf};

pub(crate) fn log(msg: &str) {
    eprintln!("{msg}");
}

/// A suite folder.
#[derive(Clone, Debug)]
pub struct Suite {
    pub dir: PathBuf,
}

impl Suite {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
    pub fn scenarios(&self) -> PathBuf {
        self.dir.join("scenarios")
    }
    pub fn targets(&self) -> PathBuf {
        self.dir.join("targets")
    }
    pub fn results(&self) -> PathBuf {
        self.dir.join("results")
    }
    pub fn state(&self) -> PathBuf {
        self.dir.join(".state")
    }
    pub fn builds(&self) -> PathBuf {
        self.dir.join(".build")
    }
    pub fn models(&self) -> PathBuf {
        self.state().join("models")
    }

    pub fn machine(&self, name: &str) -> anyhow::Result<machine::Machine> {
        machine::Machine::load(&self.targets(), &self.state(), name)
    }
}

/// The scenarios, one line each: id, version, title.
pub fn list(suite: &Suite) -> anyhow::Result<String> {
    let mut out = String::new();
    for s in scenario::load_all(&suite.scenarios())?.values() {
        out += &format!("{:<24} v{}  {}\n", s.id, s.version, s.title);
    }
    Ok(out)
}

/// For the docs: is this a suite folder?
pub fn is_suite(dir: &Path) -> bool {
    dir.join("scenarios").is_dir()
}
