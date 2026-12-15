//! Merging packages of one plugin version that carry different targets
//! (manifest version 3): the rules `flwrs-trellis merge` and the server's
//! registry share. The packages must be the same apart from their targets:
//! the manifest without `targets` equal, and every file outside the targets'
//! folders identical. A target found in several must be identical in each
//! (its manifest entry and its folder's files).
//!
//! The inputs are listings (path → content digest), so callers decide how
//! files are read and written: ZIP entries, or unpacked folders.

use super::manifest::Manifest;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// A package's files: path from the root (`/`-separated) → a digest of its
/// contents (any text that's equal exactly when the files are). The
/// manifest itself is left out.
pub type Listing = BTreeMap<String, String>;

/// One package to merge.
#[derive(Debug, Clone)]
pub struct Input {
    /// How messages name it (a file name, "the installed package").
    pub name: String,
    /// Its manifest, as JSON.
    pub manifest: Value,
    pub files: Listing,
}

/// A target of the merged package, and the input whose folder it's taken
/// from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub key: String,
    pub dir: String,
    pub from: usize,
}

/// The merged package: its manifest (the first input's, with every target),
/// its targets, and its root files (the first input's).
#[derive(Debug, Clone)]
pub struct Plan {
    pub manifest: Value,
    pub targets: Vec<Planned>,
    pub root_files: Vec<String>,
}

impl Plan {
    /// The targets taken from input `from`.
    pub fn from_input(&self, from: usize) -> impl Iterator<Item = &Planned> {
        self.targets.iter().filter(move |t| t.from == from)
    }
}

fn targets_of(manifest: &Value) -> Option<&Vec<Value>> {
    manifest
        .get("targets")
        .and_then(Value::as_array)
        .filter(|t| !t.is_empty())
}

fn key_of(target: &Value) -> &str {
    target
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// A target's folder with a trailing `/`.
fn folder(target: &Value) -> String {
    let dir = target
        .get("dir")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_matches('/');
    format!("{dir}/")
}

fn without_targets(manifest: &Value) -> Value {
    let mut m = manifest.clone();
    if let Some(map) = m.as_object_mut() {
        map.remove("targets");
    }
    m
}

/// The files of `files` in `dir` (with its trailing `/`), relative to it.
fn files_in(files: &Listing, dir: &str) -> Listing {
    files
        .iter()
        .filter_map(|(p, d)| p.strip_prefix(dir).map(|r| (r.to_string(), d.clone())))
        .collect()
}

/// Whether two packages' manifests could be merged at all: both with
/// targets, the same id and version. Says nothing about the rest.
pub fn mergeable(a: &Manifest, b: &Manifest) -> bool {
    a.id == b.id && a.version == b.version && a.targets.is_some() && b.targets.is_some()
}

/// Plans the merge of `inputs`. Targets are ordered as `order` names them,
/// then as they're first met. Every reason they don't merge is returned.
pub fn plan(inputs: &[Input], order: &[String]) -> Result<Plan, Vec<String>> {
    let Some(first) = inputs.first() else {
        return Err(vec!["nothing to merge".into()]);
    };
    let mut problems = vec![];
    for input in inputs {
        if targets_of(&input.manifest).is_none() {
            problems.push(format!(
                "{}: it has no targets (only manifest version 3 packages with targets merge)",
                input.name
            ));
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let roots: Vec<Listing> = inputs
        .iter()
        .map(|input| {
            let dirs: Vec<String> = targets_of(&input.manifest)
                .into_iter()
                .flatten()
                .map(folder)
                .collect();
            input
                .files
                .iter()
                .filter(|(p, _)| !dirs.iter().any(|d| p.starts_with(d.as_str())))
                .map(|(p, d)| (p.clone(), d.clone()))
                .collect()
        })
        .collect();
    let base = without_targets(&first.manifest);
    // (target, its files, the input it's from)
    let mut targets: Vec<(Value, Listing, usize)> = vec![];
    for (i, input) in inputs.iter().enumerate() {
        if without_targets(&input.manifest) != base {
            problems.push(format!(
                "{}: its manifest differs from {}'s (apart from targets)",
                input.name, first.name
            ));
        }
        if roots[i] != roots[0] {
            let differing: BTreeSet<&String> = roots[i]
                .keys()
                .chain(roots[0].keys())
                .filter(|k| roots[i].get(*k) != roots[0].get(*k))
                .collect();
            problems.push(format!(
                "{}: files outside the targets differ from {}'s: {}",
                input.name,
                first.name,
                differing
                    .into_iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        for t in targets_of(&input.manifest).into_iter().flatten() {
            let files = files_in(&input.files, &folder(t));
            match targets
                .iter()
                .find(|(seen, _, _)| key_of(seen) == key_of(t))
            {
                Some((seen, seen_files, from)) => {
                    if seen != t || *seen_files != files {
                        problems.push(format!(
                            "{}: target {:?} differs from the one in {}",
                            input.name,
                            key_of(t),
                            inputs[*from].name
                        ));
                    }
                }
                None => targets.push((t.clone(), files, i)),
            }
        }
    }
    for key in order {
        if !targets.iter().any(|(t, _, _)| key_of(t) == key) {
            problems.push(format!("no target {key:?} in the packages"));
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    // The order asked for, then the rest as met (a stable sort).
    targets.sort_by_key(|(t, _, _)| {
        order
            .iter()
            .position(|k| k == key_of(t))
            .unwrap_or(usize::MAX)
    });
    let mut manifest = first.manifest.clone();
    manifest["targets"] = Value::Array(targets.iter().map(|(t, _, _)| t.clone()).collect());
    // The merged package must hold together: folders that don't overlap,
    // root files outside every target's folder.
    match serde_json::from_value::<Manifest>(manifest.clone()) {
        Ok(m) => problems.extend(m.validate()),
        Err(e) => problems.push(format!("the merged manifest: {e}")),
    }
    for (t, _, from) in &targets {
        let dir = folder(t);
        if let Some(clash) = roots[0].keys().find(|p| p.starts_with(&dir)) {
            problems.push(format!(
                "target {:?} from {} is in {dir}, where {} has the shared file {clash}",
                key_of(t),
                inputs[*from].name,
                first.name
            ));
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(Plan {
        manifest,
        targets: targets
            .iter()
            .map(|(t, _, from)| Planned {
                key: key_of(t).to_string(),
                dir: folder(t).trim_end_matches('/').to_string(),
                from: *from,
            })
            .collect(),
        root_files: roots[0].keys().cloned().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input(name: &str, targets: &[(&str, &str)], extra: &[(&str, &str)]) -> Input {
        let manifest = json!({
            "manifest_version": 3, "id": "p", "name": "P", "version": "1.0.0", "type": "SINK",
            "executable": "run", "payload_schemas": {"in": "in.json"},
            "targets": targets.iter().map(|(k, _)| json!({"key": k, "dir": format!("t/{k}")})).collect::<Vec<_>>(),
        });
        let mut files: Listing = [("in.json".to_string(), "schema".to_string())].into();
        for (k, digest) in targets {
            files.insert(format!("t/{k}/run"), digest.to_string());
        }
        for (p, d) in extra {
            files.insert(p.to_string(), d.to_string());
        }
        Input {
            name: name.into(),
            manifest,
            files,
        }
    }

    #[test]
    fn targets_add_up_in_order() {
        let a = input("a", &[("gnu", "1")], &[]);
        let b = input("b", &[("musl", "2"), ("gnu", "1")], &[]);
        let plan = plan(&[a.clone(), b.clone()], &[]).unwrap();
        let keys: Vec<_> = plan
            .targets
            .iter()
            .map(|t| (t.key.as_str(), t.from))
            .collect();
        assert_eq!(keys, [("gnu", 0), ("musl", 1)]);
        assert_eq!(plan.manifest["targets"][1]["dir"], "t/musl");
        assert_eq!(plan.root_files, ["in.json"]);
        let reordered = super::plan(&[a, b], &["musl".into()]).unwrap();
        assert_eq!(reordered.targets[0].key, "musl");
    }

    #[test]
    fn differences_are_all_reported() {
        let a = input("a", &[("gnu", "1")], &[("README.md", "x")]);
        let mut b = input("b", &[("gnu", "changed")], &[("README.md", "y")]);
        b.manifest["name"] = json!("Other");
        let errors = plan(&[a.clone(), b], &["nope".into()]).unwrap_err();
        let text = errors.join("\n");
        assert!(text.contains("manifest differs"), "{text}");
        assert!(text.contains("README.md"), "{text}");
        assert!(text.contains("target \"gnu\" differs"), "{text}");
        assert!(text.contains("no target \"nope\""), "{text}");
        let mut plain = input("c", &[], &[]);
        plain.manifest.as_object_mut().unwrap().remove("targets");
        assert!(plan(&[a, plain], &[]).unwrap_err()[0].contains("has no targets"));
    }

    #[test]
    fn a_target_on_a_shared_file_is_refused() {
        // b's target folder is where a keeps a shared file.
        let a = input("a", &[("gnu", "1")], &[("t/musl/notes.txt", "n")]);
        let b = input("b", &[("musl", "2")], &[("t/musl/notes.txt", "n")]);
        let text = plan(&[a, b], &[]).unwrap_err().join("\n");
        assert!(text.contains("t/musl/notes.txt"), "{text}");
    }
}
