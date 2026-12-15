//! `trellis.toml`: the plugin developer's settings, next to `manifest.json`.
//! Optional; every section has defaults. The manifest stays a runtime file
//! (the server reads it strictly), so build and test settings live here.
//!
//! ```toml
//! [build]                         # omitted for a Rust crate (cargo build)
//! command = ["./build.sh"]        # any language: run from the plugin folder
//! executable = "dist/plugin.py"   # what becomes manifest.executable in the ZIP
//!
//! [package]
//! include = ["models/**"]         # extra files, besides the manifest's references
//! exclude = ["**/__pycache__/**"]
//!
//! [flavors.edge]                  # trellis package --flavor edge
//! features = []
//! no_default_features = true
//! manifest = "manifest.edge.json"
//! binaries = []                   # more binaries of the crate, packed beside the executable
//!
//! [[targets]]                     # trellis package --targets <key>,… / --all-targets:
//! key = "linux-x86_64-gnu"        # one manifest version 3 package, a folder per target
//! triple = "x86_64-unknown-linux-gnu"   # cargo --target (`[build]`: TRELLIS_TARGET)
//! requires = { libc = { name = "glibc", min = "2.28" } }   # os / arch from the triple
//! features = []                   # added to the flavor's
//! executable = "dist/linux/plugin"   # `[build]`: what it built for this target
//!
//! [uploads]                       # files uploaded to the node (manifest v2)
//! "model.onnx" = "tests/model.onnx"
//!
//! [audit]
//! launch_args = "tests/node.json"
//! args = ["--verbose"]
//! stimulus = ["curl", "-s", "-d", "{}", "http://127.0.0.1:${port}/in"]
//!
//! [remote]                       # a plugin that runs elsewhere (see `remote`)
//! start = ["./connect.sh", "${hub_host}", "${hub_port}"]
//!
//! [test]
//! files = ["tests/*.test.toml"]
//!
//! [bench]
//! files = ["benches/*.bench.toml"]
//! ```

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const CONFIG_FILE: &str = "trellis.toml";

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub build: Option<Build>,
    pub package: PackageSection,
    pub flavors: BTreeMap<String, Flavor>,
    /// Targets of a multi-target (manifest version 3) package, in order of
    /// preference: a machine runs the first it meets.
    pub targets: Vec<TargetSection>,
    /// Files uploaded to the node, by name (paths relative to this file), for
    /// `"source": "upload"` launch args. Used by audit, test and bench.
    pub uploads: BTreeMap<String, String>,
    pub audit: AuditSection,
    /// A plugin that runs elsewhere: how it's made to connect, its
    /// configurator endpoint (see [`crate::remote`]).
    pub remote: Option<crate::remote::RemoteLaunch>,
    pub test: FilesSection,
    pub bench: FilesSection,
    /// The folder the file was read from: relative paths start there.
    #[serde(skip)]
    pub dir: PathBuf,
}

/// A build command for plugins that aren't a Rust crate.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub command: Vec<String>,
    /// The built executable, relative to the plugin folder.
    pub executable: String,
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields, default)]
pub struct PackageSection {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

/// A build variant (e.g. edge vs data centre).
#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Flavor {
    /// Cargo features (Rust crates).
    pub features: Vec<String>,
    pub no_default_features: bool,
    /// A manifest to use instead of `manifest.json`.
    pub manifest: Option<String>,
    /// More binaries of the crate (Rust crates), built with the plugin and
    /// packed beside its executable, e.g. a helper the plugin runs.
    pub binaries: Vec<String>,
}

/// A target of a multi-target package (`[[targets]]`).
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct TargetSection {
    /// Its key in the manifest (`targets[].key`), and its folder
    /// `targets/<key>/` in the package.
    pub key: String,
    /// The Rust target triple it's built for (`cargo build --target`; a
    /// `[build]` command gets it as `TRELLIS_TARGET`). None: the host.
    pub triple: Option<String>,
    /// What a machine needs to run it (the manifest's `requires`); `os` and
    /// `arch` default to the triple's.
    #[serde(default)]
    pub requires: flwrs_plugin::package::Requires,
    /// Cargo features added to the flavor's (Rust crates).
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub no_default_features: bool,
    /// With `[build]`: the executable it built for this target, relative to
    /// the plugin folder (default `[build] executable`, rebuilt per target).
    pub executable: Option<String>,
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields, default)]
pub struct AuditSection {
    /// A JSON file with the node's `launch_args`.
    pub launch_args: Option<String>,
    /// Extra plugin arguments.
    pub args: Vec<String>,
    /// A command that makes a source emit.
    pub stimulus: Option<Vec<String>>,
}

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields, default)]
pub struct FilesSection {
    /// Glob patterns, relative to the plugin folder.
    pub files: Vec<String>,
}

impl Config {
    /// `trellis.toml` in `dir` if it's there, else the defaults.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(CONFIG_FILE);
        if !path.is_file() {
            return Ok(Self {
                dir: dir.to_path_buf(),
                ..Self::default()
            });
        }
        Self::read(&path)
    }

    /// A config file at `path`.
    pub fn read(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut config: Config =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        config.dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        if let Some(remote) = config.remote.take() {
            config.remote = Some(
                remote
                    .resolve(&config.dir)
                    .map_err(|e| format!("{}: [remote] {e}", path.display()))?,
            );
        }
        Ok(config)
    }

    /// Test files: the config's patterns (default `tests/*.test.toml`).
    pub fn test_files(&self) -> Result<Vec<PathBuf>, String> {
        expand(&self.dir, &self.test.files, "tests/*.test.toml")
    }

    /// Bench files: the config's patterns (default `benches/*.bench.toml`).
    pub fn bench_files(&self) -> Result<Vec<PathBuf>, String> {
        expand(&self.dir, &self.bench.files, "benches/*.bench.toml")
    }
}

/// Files matching `patterns` (or `default`) under `dir`, sorted.
pub(crate) fn expand(
    dir: &Path,
    patterns: &[String],
    default: &str,
) -> Result<Vec<PathBuf>, String> {
    let defaults = [default.to_string()];
    let patterns = if patterns.is_empty() {
        &defaults[..]
    } else {
        patterns
    };
    let mut files = vec![];
    for pattern in patterns {
        // `dir/**` means everything under dir (the glob crate would match folders only).
        let pattern = match pattern.strip_suffix("**") {
            Some(base) if base.is_empty() || base.ends_with('/') => format!("{pattern}/*"),
            _ => pattern.clone(),
        };
        let full = dir.join(&pattern);
        let entries = glob::glob(&full.to_string_lossy()).map_err(|e| format!("{pattern}: {e}"))?;
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?;
            if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}
