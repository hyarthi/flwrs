//! Scenarios: `scenarios/<family>/<tier>.toml`, their placeholders, and the
//! phases and load generator set-up they make.

use super::loadgen::spec::{Injector, Load, Payload, Phase, Receiver, Spec};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Ports on the target: `PORT_BASE + replica × 50 + node index`.
pub const PORT_BASE: u16 = 21000;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub id: String,
    /// Raised whenever the scenario's meaning changes: only equal versions
    /// are compared.
    pub version: u32,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub scene: SceneSettings,
    /// Files the scenario reads on the target: name → local path (may be
    /// `${var.NAME}`); `${file.NAME}` is their path there.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub nodes: BTreeMap<String, Node>,
    #[serde(default)]
    pub edges: Vec<Edge>,
    /// The load generator's set-up ([`Load`]), placeholders in it.
    #[serde(default)]
    pub load: Value,
    #[serde(default)]
    pub run: RunSettings,
    #[serde(skip)]
    pub path: PathBuf,
    /// The first 16 hex digits of the file's SHA-256.
    #[serde(skip)]
    pub hash: String,
    #[serde(skip)]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneSettings {
    /// Copies of the graph, each its own scene.
    #[serde(default = "one")]
    pub replicas: u32,
    #[serde(default)]
    pub max_hops: Option<u32>,
}

impl Default for SceneSettings {
    fn default() -> Self {
        Self {
            replicas: 1,
            max_hops: None,
        }
    }
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    /// The installed plugin's id.
    pub plugin: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    /// Settings from a JSON file (merged under `args`).
    #[serde(default)]
    pub args_file: Option<String>,
    /// A setting as a file's text.
    #[serde(default)]
    pub args_text: BTreeMap<String, String>,
    /// A setting as a file's JSON.
    #[serde(default)]
    pub args_json: BTreeMap<String, String>,
    /// The node's run-time settings.
    #[serde(default)]
    pub runtime: Option<Value>,
    /// Files uploaded to the node (pinned in the family's `models.txt`).
    #[serde(default)]
    pub uploads: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub from: String,
    pub to: OneOrMany,
    #[serde(default)]
    pub mapping: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    pub fn list(&self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s.clone()],
            Self::Many(v) => v.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSettings {
    /// The idle phase (0: none).
    #[serde(default = "idle_s")]
    pub idle_s: f64,
    #[serde(default = "warmup_s")]
    pub warmup_s: f64,
    #[serde(default = "duration_s")]
    pub duration_s: f64,
    #[serde(default = "drain_s")]
    pub drain_s: f64,
    /// A steady phase: sources that make their own events.
    #[serde(default)]
    pub steady_s: Option<f64>,
    /// The closed loop's phase.
    #[serde(default)]
    pub max: Option<Max>,
    /// Open-loop phases, events/s.
    #[serde(default)]
    pub rates: Vec<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Max {
    pub concurrency: u32,
}

fn idle_s() -> f64 {
    10.0
}
fn warmup_s() -> f64 {
    3.0
}
fn duration_s() -> f64 {
    15.0
}
fn drain_s() -> f64 {
    5.0
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            idle_s: idle_s(),
            warmup_s: warmup_s(),
            duration_s: duration_s(),
            drain_s: drain_s(),
            steady_s: None,
            max: None,
            rates: Vec::new(),
        }
    }
}

/// `[load]` as written: checked when scenarios are read.
#[derive(Debug, Deserialize)]
#[allow(dead_code, reason = "read only to check the section's shape")]
#[serde(deny_unknown_fields)]
struct LoadSection {
    #[serde(default)]
    broker: bool,
    #[serde(default)]
    injector: Option<Injector>,
    #[serde(default)]
    receivers: Vec<Receiver>,
    #[serde(default)]
    payload: Option<Payload>,
    #[serde(default)]
    copies: Option<u32>,
    #[serde(default)]
    correlate: Option<bool>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

impl Scenario {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let text = String::from_utf8(bytes)?;
        let mut s: Scenario =
            toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        let _: LoadSection = serde_json::from_value(if s.load.is_null() {
            json!({})
        } else {
            s.load.clone()
        })
        .with_context(|| format!("{}: [load]", path.display()))?;
        for e in &s.edges {
            for n in std::iter::once(e.from.clone()).chain(e.to.list()) {
                if !s.nodes.contains_key(&n) {
                    bail!(
                        "{}: an edge names node {n}, which isn't there",
                        path.display()
                    );
                }
            }
        }
        s.hash = sha256::digest(text.as_bytes())[..16].to_string();
        s.path = path.to_path_buf();
        s.text = text;
        Ok(s)
    }

    pub fn folder(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    pub fn replicas(&self) -> u32 {
        self.scene.replicas.max(1)
    }

    /// The `${var.NAME}`s its `[files]` need.
    pub fn needed_vars(&self) -> Vec<String> {
        self.files
            .values()
            .filter_map(|v| v.strip_prefix("${var.")?.strip_suffix('}'))
            .map(String::from)
            .collect()
    }

    /// A node's settings: `args_file` under `args`, then `args_text` and
    /// `args_json`.
    pub fn node_args(&self, node: &Node) -> Result<Value> {
        let mut args = Map::new();
        if let Some(f) = &node.args_file {
            let base: Value = serde_json::from_slice(&std::fs::read(self.folder().join(f))?)
                .with_context(|| format!("{}: {f}", self.id))?;
            if let Value::Object(o) = base {
                args = o;
            }
        }
        args.extend(node.args.clone());
        for (k, f) in &node.args_text {
            args.insert(
                k.clone(),
                Value::String(std::fs::read_to_string(self.folder().join(f))?),
            );
        }
        for (k, f) in &node.args_json {
            let v: Value = serde_json::from_slice(&std::fs::read(self.folder().join(f))?)
                .with_context(|| format!("{}: {f}", self.id))?;
            args.insert(k.clone(), v);
        }
        Ok(Value::Object(args))
    }

    /// The placeholders of replica `r`: `target`, `loadgen`, `replica`,
    /// `port.<node>`, plus `extra` (`file.*`).
    pub fn replica_vars(
        &self,
        target: &str,
        loadgen: &str,
        r: u32,
        extra: &Map<String, Value>,
    ) -> Map<String, Value> {
        let mut v = Map::new();
        v.insert("target".into(), target.into());
        v.insert("loadgen".into(), loadgen.into());
        v.insert("replica".into(), r.into());
        v.extend(extra.clone());
        for (i, name) in self.nodes.keys().enumerate() {
            v.insert(
                format!("port.{name}"),
                (PORT_BASE as u32 + r * 50 + i as u32).into(),
            );
        }
        v
    }

    /// The load generator's set-up: lists whose entries name per-replica
    /// ports get one entry per replica.
    pub fn loadgen_spec(
        &self,
        target: &str,
        loadgen: &str,
        extra: &Map<String, Value>,
        clock_offset_ns: i64,
    ) -> Result<Spec> {
        let load = self.load.as_object().cloned().unwrap_or_default();
        let vars: Vec<_> = (0..self.replicas())
            .map(|r| self.replica_vars(target, loadgen, r, extra))
            .collect();
        let expand = |items: &[Value]| -> Result<Vec<Value>> {
            let mut out = Vec::new();
            for item in items {
                for v in &vars {
                    let x = subst(item, v)?;
                    if !out.contains(&x) {
                        out.push(x);
                    }
                }
            }
            Ok(out)
        };
        let mut spec = Map::new();
        spec.insert("bind_host".into(), "0.0.0.0".into());
        for k in ["broker", "payload", "copies", "correlate", "timeout_ms"] {
            if let Some(v) = load.get(k) {
                spec.insert(k.into(), v.clone());
            }
        }
        let mut receivers = Vec::new();
        for r in load
            .get("receivers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            if r.get("url").is_some() {
                receivers.extend(expand(&[r])?);
            } else {
                receivers.push(r);
            }
        }
        spec.insert("receivers".into(), receivers.into());
        if let Some(Value::Object(mut inj)) = load.get("injector").cloned() {
            if let Some(Value::Array(urls)) = inj.get("urls").cloned() {
                inj.insert("urls".into(), expand(&urls)?.into());
            }
            spec.insert("injector".into(), Value::Object(inj));
        }
        spec.insert("clock_offset_ns".into(), clock_offset_ns.into());
        serde_json::from_value(Value::Object(spec)).with_context(|| format!("{}: [load]", self.id))
    }

    /// The phases, in order: idle, steady, the closed loop, the rates.
    /// `quick`: short ones and the first rate only (a check that the
    /// scenario runs, not a measurement).
    pub fn phases(&self, quick: bool) -> Vec<Phase> {
        let mut run = self.run.clone();
        if quick {
            run.idle_s = run.idle_s.min(2.0);
            run.warmup_s = 1.0;
            run.duration_s = 3.0;
            run.drain_s = 3.0;
            run.steady_s = run.steady_s.map(|_| 5.0);
            run.rates.truncate(1);
        }
        let mut out = Vec::new();
        let phase = |name: String, load: Load, warmup_s, duration_s, drain_s| Phase {
            name,
            load,
            warmup_s,
            duration_s,
            drain_s,
        };
        if run.idle_s > 0.0 {
            out.push(phase("idle".into(), Load::Idle, 1.0, run.idle_s, 0.0));
        }
        if let Some(s) = run.steady_s {
            out.push(phase("steady".into(), Load::Idle, run.warmup_s, s, 0.0));
        }
        if let Some(m) = &run.max {
            out.push(phase(
                format!("max_c{}", m.concurrency),
                Load::Closed {
                    concurrency: m.concurrency,
                },
                run.warmup_s,
                run.duration_s,
                run.drain_s,
            ));
        }
        for &rate in &run.rates {
            out.push(phase(
                format!("rate_{}", number(rate)),
                Load::Open { rate },
                run.warmup_s,
                run.duration_s,
                run.drain_s,
            ));
        }
        out
    }
}

/// `100` for 100.0, `2.5` for 2.5.
pub fn number(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

/// Fills in `${name}` placeholders: a string that is one placeholder takes
/// the value as it is (a number stays a number); otherwise its text.
pub fn subst(v: &Value, vars: &Map<String, Value>) -> Result<Value> {
    Ok(match v {
        Value::String(s) => {
            if let Some(key) = s.strip_prefix("${").and_then(|k| k.strip_suffix('}'))
                && !key.contains("${")
            {
                return vars
                    .get(key)
                    .cloned()
                    .with_context(|| format!("unknown ${{{key}}}"));
            }
            let mut out = String::new();
            let mut rest = s.as_str();
            while let Some(j) = rest.find("${") {
                let k = rest[j..]
                    .find('}')
                    .with_context(|| format!("an unclosed ${{ in {s:?}"))?;
                let key = &rest[j + 2..j + k];
                let val = vars
                    .get(key)
                    .with_context(|| format!("unknown ${{{key}}}"))?;
                out.push_str(&rest[..j]);
                match val {
                    Value::String(x) => out.push_str(x),
                    other => out.push_str(&other.to_string()),
                }
                rest = &rest[j + k + 1..];
            }
            out.push_str(rest);
            Value::String(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| subst(x, vars)).collect::<Result<_>>()?),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| Ok((k.clone(), subst(x, vars)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// Every scenario under `dir` (`<family>/<tier>.toml`), by id.
pub fn load_all(dir: &Path) -> Result<BTreeMap<String, Scenario>> {
    let mut found: BTreeMap<String, Scenario> = BTreeMap::new();
    let pattern = format!("{}/*/*.toml", dir.display());
    let mut paths: Vec<PathBuf> = glob::glob(&pattern)?.filter_map(|p| p.ok()).collect();
    paths.sort();
    for p in paths {
        let s = Scenario::read(&p)?;
        if let Some(other) = found.get(&s.id) {
            bail!(
                "{}: id {} is also {}",
                p.display(),
                s.id,
                other.path.display()
            );
        }
        found.insert(s.id.clone(), s);
    }
    Ok(found)
}

/// The scenarios whose ids match one of the patterns (`*` and `?`), or
/// every one.
pub fn pick(all: &BTreeMap<String, Scenario>, patterns: &[String]) -> Result<Vec<Scenario>> {
    if patterns.is_empty() {
        return Ok(all.values().cloned().collect());
    }
    let pats: Vec<glob::Pattern> = patterns
        .iter()
        .map(|p| glob::Pattern::new(p))
        .collect::<Result<_, _>>()?;
    let chosen: Vec<Scenario> = all
        .values()
        .filter(|s| pats.iter().any(|p| p.matches(&s.id)))
        .cloned()
        .collect();
    if chosen.is_empty() {
        bail!("no scenario matches {patterns:?} (trellis suite list)");
    }
    Ok(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Map<String, Value> {
        let mut v = Map::new();
        v.insert("port.src".into(), 21000.into());
        v.insert("target".into(), "10.0.0.2".into());
        v
    }

    #[test]
    fn placeholders_fill_in_values_and_text() {
        let v = vars();
        assert_eq!(subst(&json!("${port.src}"), &v).unwrap(), json!(21000));
        assert_eq!(
            subst(&json!("ws://${target}:${port.src}/in"), &v).unwrap(),
            json!("ws://10.0.0.2:21000/in")
        );
        assert_eq!(
            subst(&json!({"a": ["${target}", 1]}), &v).unwrap(),
            json!({"a": ["10.0.0.2", 1]})
        );
        assert!(subst(&json!("${nope}"), &v).is_err());
        assert!(subst(&json!("x${target"), &v).is_err());
    }

    #[test]
    fn rates_are_named_without_decimals() {
        assert_eq!(number(100.0), "100");
        assert_eq!(number(2.5), "2.5");
    }

    #[test]
    fn phases_follow_the_run_settings() {
        let s: Scenario = toml::from_str(
            r#"id = "x.s"
version = 1
title = "x"
[run]
max = { concurrency = 4 }
rates = [100, 1000]
"#,
        )
        .unwrap();
        let names: Vec<String> = s.phases(false).into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["idle", "max_c4", "rate_100", "rate_1000"]);
        let quick = s.phases(true);
        assert_eq!(quick.len(), 3);
        assert_eq!(quick[1].duration_s, 3.0);
    }

    /// The repo's own suite (`bench/scenarios`): every file reads, and
    /// makes a load generator set-up.
    #[test]
    fn the_repos_scenarios_read() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bench/scenarios");
        if !dir.exists() {
            return; // a packaged crate
        }
        let all = load_all(&dir).unwrap();
        assert!(all.len() >= 40, "{}", all.len());
        let mut files = Map::new();
        files.insert("file.clip".into(), "/tmp/clip.mjpeg".into());
        for s in all.values() {
            s.loadgen_spec("10.0.0.2", "10.0.0.1", &files, 0)
                .unwrap_or_else(|e| panic!("{}: {e:#}", s.id));
            for n in s.nodes.values() {
                s.node_args(n).unwrap_or_else(|e| panic!("{}: {e:#}", s.id));
            }
            assert!(!s.phases(false).is_empty(), "{}", s.id);
        }
    }
}
