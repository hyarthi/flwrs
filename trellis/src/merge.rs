//! `merge`: several multi-target (manifest version 3) packages of one plugin
//! version into one package with all their targets, e.g. the per-target ZIPs
//! that builds on different machines made. The rules are the server
//! registry's (`flwrs_plugin::package::merge`): the packages must be the same
//! apart from their targets, and a target in several must be identical in
//! each. The merged package lists the targets in the order they're first met
//! (the order of preference), unless `order` names them.

use crate::package::{Content, write_zip};
use flwrs_plugin::package::{self, Limits, MANIFEST_FILE, Manifest, merge};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// What to merge.
#[derive(Debug, Clone)]
pub struct MergeOptions {
    /// The packages (ZIPs).
    pub packages: Vec<PathBuf>,
    /// The targets' order in the merged package, by key; those it leaves out
    /// follow in the order they're met. Empty: the order they're met.
    pub order: Vec<String>,
    /// Where the ZIP goes (default: beside the first package).
    pub out: Option<PathBuf>,
}

/// A merged package.
#[derive(Debug, Clone)]
pub struct Merged {
    pub path: PathBuf,
    pub manifest: Manifest,
    pub targets: Vec<String>,
}

/// A package's entries: path → (content, mode), the manifest left out.
type Entries = BTreeMap<String, (Vec<u8>, u32)>;

pub(crate) fn read(path: &Path) -> Result<(Value, Entries), String> {
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let file = std::fs::File::open(path).map_err(|e| at(&e))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| at(&e))?;
    let mut manifest = None;
    let mut entries = Entries::new();
    let limits = Limits::default();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| at(&e))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().map_err(|e| at(&e))?.to_string();
        if entry.size() > limits.max_unpacked_bytes {
            return Err(at(&format!("{name} is too large")));
        }
        let mode = entry.unix_mode().unwrap_or(0o644) & 0o777;
        let mut data = vec![];
        entry.read_to_end(&mut data).map_err(|e| at(&e))?;
        if name == MANIFEST_FILE {
            manifest = Some(serde_json::from_slice::<Value>(&data).map_err(|e| at(&e))?);
        } else {
            entries.insert(name, (data, mode));
        }
    }
    let manifest = manifest.ok_or_else(|| at(&format!("no {MANIFEST_FILE}")))?;
    Ok((manifest, entries))
}

/// Merges the packages; every reason they don't merge is reported.
pub fn merge(opts: &MergeOptions) -> Result<Merged, String> {
    if opts.packages.len() < 2 {
        return Err("merge needs at least two packages".into());
    }
    let packages: Vec<(Value, Entries)> = opts
        .packages
        .iter()
        .map(|p| read(p))
        .collect::<Result<_, _>>()?;
    let inputs: Vec<merge::Input> = opts
        .packages
        .iter()
        .zip(&packages)
        .map(|(path, (manifest, entries))| merge::Input {
            name: path.display().to_string(),
            manifest: manifest.clone(),
            // The mode counts: a program must stay executable.
            files: entries
                .iter()
                .map(|(n, (data, mode))| (n.clone(), format!("{}:{mode:o}", sha256::digest(data))))
                .collect(),
        })
        .collect();
    let plan = merge::plan(&inputs, &opts.order).map_err(|e| e.join("\n"))?;

    let mut entries = Entries::new();
    for name in &plan.root_files {
        entries.insert(name.clone(), packages[0].1[name].clone());
    }
    for t in &plan.targets {
        let prefix = format!("{}/", t.dir);
        for (name, file) in &packages[t.from].1 {
            if name.starts_with(&prefix) {
                entries.insert(name.clone(), file.clone());
            }
        }
    }
    let parsed: Manifest =
        serde_json::from_value(plan.manifest.clone()).map_err(|e| e.to_string())?;
    let out_dir = match &opts.out {
        Some(out) => out.clone(),
        None => opts.packages[0]
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let name = format!("{}-{}-multi", parsed.id, parsed.version);
    let out = out_dir.join(format!("{name}.zip"));
    if out.exists()
        && opts
            .packages
            .iter()
            .any(|p| p.canonicalize().ok() == out.canonicalize().ok())
    {
        return Err(format!(
            "{} is one of the packages: give --out another folder",
            out.display()
        ));
    }
    let partial = out_dir.join(format!(".{name}.zip.partial"));
    let json = serde_json::to_string_pretty(&plan.manifest).map_err(|e| e.to_string())?;
    let list: Vec<(String, Content, u32)> = entries
        .into_iter()
        .map(|(n, (data, mode))| (n, Content::Bytes(data), mode))
        .collect();
    let checked = write_zip(&partial, &json, &list).and_then(|()| {
        package::validate(&partial, &Limits::default(), None, &|_| vec![])
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    if let Err(e) = checked {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    std::fs::rename(&partial, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(Merged {
        path: out,
        targets: plan.targets.iter().map(|t| t.key.clone()).collect(),
        manifest: parsed,
    })
}
