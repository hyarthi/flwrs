//! `retarget`: a package built for one platform (`platforms: [<os>-<arch>]`,
//! as `trellis package --target` makes it) as a single-target package
//! (manifest version 3), so per-platform builds made on their own can be
//! put together by `merge`. The programs (the executable, the configurator
//! and any other executable file but probes) move into `targets/<key>/`,
//! everything else stays at the root; the target requires the platform's
//! OS and architecture plus what `requires` adds (e.g. a minimum glibc).
//! The manifest's `executable` / `configurator.executable` become the names
//! without `.exe`, and a target whose programs are named otherwise names
//! them itself, so builds for Windows and the rest still merge.

use crate::merge::read;
use crate::package::{Content, write_zip};
use flwrs_plugin::package::{self, Limits, Manifest, Requires};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// What to retarget.
#[derive(Debug, Clone)]
pub struct RetargetOptions {
    /// The package (ZIP), built for one platform.
    pub package: PathBuf,
    /// The target's key (letters, digits, `-`, `_`).
    pub key: String,
    /// More requirements, beyond the platform's OS and architecture.
    pub requires: Requires,
    /// Where the ZIP goes (default: beside the package).
    pub out: Option<PathBuf>,
}

/// A single-target package.
#[derive(Debug, Clone)]
pub struct Retargeted {
    pub path: PathBuf,
    pub manifest: Manifest,
}

fn without_exe(name: &str) -> &str {
    name.strip_suffix(".exe").unwrap_or(name)
}

pub fn retarget(opts: &RetargetOptions) -> Result<Retargeted, String> {
    let (mut value, entries) = read(&opts.package)?;
    let manifest: Manifest = serde_json::from_value(value.clone())
        .map_err(|e| format!("{}: {e}", opts.package.display()))?;
    if manifest.is_remote_only() {
        return Err("a remote plugin definition has no programs: it's the same everywhere".into());
    }
    if manifest.targets.is_some() {
        return Err("the package has targets already: merge it as it is".into());
    }
    let platform = match manifest.platforms.as_deref() {
        Some([one]) => one.clone(),
        _ => {
            return Err(
                "the package must be built for exactly one platform (manifest `platforms`)".into(),
            );
        }
    };
    let (os, arch) = platform
        .split_once('-')
        .ok_or_else(|| format!("platform {platform:?} isn't <os>-<arch>"))?;
    let mut requires = opts.requires.clone();
    for (key, have, want) in [
        ("os", &mut requires.os, os),
        ("arch", &mut requires.arch, arch),
    ] {
        match have {
            Some(h) if h != want => {
                return Err(format!("requires.{key} {h} isn't the package's ({want})"));
            }
            _ => *have = Some(want.to_string()),
        }
    }

    let probes: Vec<String> = manifest
        .file_references()
        .into_iter()
        .filter(|(field, _)| field.starts_with("probes["))
        .map(|(_, path)| path)
        .collect();
    let configurator = manifest
        .configurator
        .as_ref()
        .map(|c| c.executable.clone())
        .filter(|e| !e.is_empty());
    let is_program = |name: &str, mode: u32| {
        name == manifest.executable
            || configurator.as_deref() == Some(name)
            || (mode & 0o111 != 0 && !probes.iter().any(|p| p == name))
    };
    let dir = format!("targets/{}", opts.key);
    let mut list: Vec<(String, Content, u32)> = vec![];
    for (name, (data, mode)) in entries {
        let name = if is_program(&name, mode) {
            package::manifest::join(&dir, &name)
        } else {
            name
        };
        list.push((name, Content::Bytes(data), mode));
    }

    let mut target = serde_json::Map::new();
    target.insert("key".into(), opts.key.clone().into());
    target.insert("dir".into(), dir.into());
    target.insert(
        "requires".into(),
        serde_json::to_value(&requires).map_err(|e| e.to_string())?,
    );
    let map = value
        .as_object_mut()
        .ok_or("the manifest isn't a JSON object")?;
    let exe = &manifest.executable;
    if without_exe(exe) != exe {
        target.insert("executable".into(), exe.clone().into());
        map.insert("executable".into(), without_exe(exe).into());
    }
    if let Some(c) = &configurator
        && without_exe(c) != c
    {
        target.insert("configurator".into(), c.clone().into());
        if let Some(Value::Object(conf)) = map.get_mut("configurator") {
            conf.insert("executable".into(), without_exe(c).into());
        }
    }
    map.insert("manifest_version".into(), package::MANIFEST_VERSION.into());
    map.remove("platforms");
    map.insert("targets".into(), Value::Array(vec![Value::Object(target)]));

    let out_dir = match &opts.out {
        Some(out) => out.clone(),
        None => opts
            .package
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let name = format!("{}-{}-{}", manifest.id, manifest.version, opts.key);
    let out = out_dir.join(format!("{name}.zip"));
    if out.canonicalize().ok().is_some()
        && out.canonicalize().ok() == opts.package.canonicalize().ok()
    {
        return Err(format!(
            "{} is the package: give --out another folder",
            out.display()
        ));
    }
    let partial = out_dir.join(format!(".{name}.zip.partial"));
    let json = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    let checked = write_zip(&partial, &json, &list).and_then(|()| {
        package::validate(&partial, &Limits::default(), None, &|_| vec![])
            .map_err(|e| e.to_string())
    });
    let checked = match checked {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
    };
    std::fs::rename(&partial, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(Retargeted {
        path: out,
        manifest: checked.manifest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{MergeOptions, merge};

    /// A package as `trellis package --target` makes it for `platform`.
    fn built(dir: &Path, platform: &str, exe: &str) -> PathBuf {
        let manifest = serde_json::json!({
            "manifest_version": 2, "id": "demo", "name": "Demo", "version": "1.2.3", "type": "SINK",
            "executable": exe, "platforms": [platform],
            "configurator": {"executable": format!("config{}", if exe.ends_with(".exe") { ".exe" } else { "" }), "fields": ["x"]},
            "launch_args_schema": "schema/launch.json",
            "payload_schemas": {"in": "schema/in.json"},
            "probes": [{"executable": "probes/gpu.sh"}]
        });
        let path = dir.join(format!("demo-1.2.3-{platform}.zip"));
        let cfg = manifest["configurator"]["executable"]
            .as_str()
            .unwrap()
            .to_string();
        write_zip(
            &path,
            &manifest.to_string(),
            &[
                (
                    exe.into(),
                    Content::Bytes(format!("prog {platform}").into_bytes()),
                    0o755,
                ),
                (
                    cfg,
                    Content::Bytes(format!("conf {platform}").into_bytes()),
                    0o755,
                ),
                (
                    "helper".into(),
                    Content::Bytes(format!("helper {platform}").into_bytes()),
                    0o755,
                ),
                (
                    "probes/gpu.sh".into(),
                    Content::Bytes(b"#!/bin/sh\n".to_vec()),
                    0o755,
                ),
                (
                    "schema/launch.json".into(),
                    Content::Bytes(
                        br#"{"type":"object","properties":{"x":{"type":"string"}}}"#.to_vec(),
                    ),
                    0o644,
                ),
                (
                    "schema/in.json".into(),
                    Content::Bytes(br#"{"fields":[{"key":"t","type":"STRING"}]}"#.to_vec()),
                    0o644,
                ),
            ],
        )
        .unwrap();
        path
    }

    #[test]
    fn platform_builds_become_targets_that_merge() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let out = root.join("targets");
        let glibc: Requires =
            serde_json::from_value(serde_json::json!({"libc": {"name": "glibc", "min": "2.28"}}))
                .unwrap();
        let mut zips = vec![];
        for (platform, exe, key, requires) in [
            ("linux-x86_64", "demo", "linux-x86_64", glibc.clone()),
            (
                "windows-x86_64",
                "demo.exe",
                "windows-x86_64",
                Requires::default(),
            ),
        ] {
            let r = retarget(&RetargetOptions {
                package: built(root, platform, exe),
                key: key.into(),
                requires,
                out: Some(out.clone()),
            })
            .unwrap();
            let t = &r.manifest.targets.as_ref().unwrap()[0];
            assert_eq!(
                t.requires.os.as_deref(),
                Some(platform.split('-').next().unwrap())
            );
            assert_eq!(r.manifest.executable, "demo", "without .exe");
            assert_eq!(
                r.manifest.configurator.as_ref().unwrap().executable,
                "config"
            );
            zips.push(r.path);
        }
        let merged = merge(&MergeOptions {
            packages: zips,
            order: vec![],
            out: Some(root.join("multi")),
        })
        .unwrap();
        assert_eq!(merged.targets, ["linux-x86_64", "windows-x86_64"]);
        let m = &merged.manifest;
        let fit = package::Fit::Target(1);
        assert_eq!(m.executable_path(&fit), "targets/windows-x86_64/demo.exe");
        assert_eq!(
            m.configurator_path(&fit).as_deref(),
            Some("targets/windows-x86_64/config.exe")
        );
        let linux = &m.targets.as_ref().unwrap()[0].requires;
        assert_eq!(linux.libc.as_ref().unwrap().min.as_deref(), Some("2.28"));
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&merged.path).unwrap()).unwrap();
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        for want in [
            "targets/linux-x86_64/demo",
            "targets/linux-x86_64/helper",
            "targets/windows-x86_64/helper",
            "probes/gpu.sh",
            "schema/in.json",
        ] {
            assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
        }
    }

    #[test]
    fn only_single_platform_packages() {
        let dir = tempfile::tempdir().unwrap();
        let zip = built(dir.path(), "linux-x86_64", "demo");
        let wrong: Requires = serde_json::from_value(serde_json::json!({"os": "windows"})).unwrap();
        let e = retarget(&RetargetOptions {
            package: zip,
            key: "k".into(),
            requires: wrong,
            out: Some(dir.path().join("out")),
        })
        .unwrap_err();
        assert!(e.contains("requires.os windows"), "{e}");
    }
}
