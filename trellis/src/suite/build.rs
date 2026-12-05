//! `suite build`: the server and plugin packages from a flwrs checkout, for
//! a target's platform: natively, or in a `linux/arm64` container on an
//! Apple Silicon Mac. The output (a *kit*: `bin/flwrs-app`, `packages/`,
//! `build.json`) is what `deploy` copies; a kit made another way (a released
//! server, packages from `trellis package`) works the same.

use super::machine::{Machine, host_platform};
use super::{Suite, log};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const BUILD_SH: &str = include_str!("build.sh");
const CONTAINERFILE: &str = include_str!("Containerfile");

pub struct BuildOptions {
    pub flwrs: PathBuf,
    /// Plugin folders under `plugins/` (default: every one with a manifest).
    pub plugins: Vec<String>,
    /// Container volumes `<prefix>-target`, `-cargo`, `-cache`, kept between
    /// builds.
    pub volume_prefix: String,
    /// `flwrs-app` features (default `edge`).
    pub server_features: String,
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {args:?} in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A checkout's commit and whether it has changes, leaving out `except` (the
/// suite's own folder, whose results change with every run). With changes,
/// also the diff.
pub fn git_facts(
    repo: &Path,
    only: Option<&Path>,
    except: Option<&Path>,
) -> (Value, Option<String>) {
    let mut spec: Vec<String> = vec!["--".into()];
    let root = git(repo, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .ok();
    let rel = |p: &Path| -> Option<String> {
        let (root, p) = (root.as_ref()?.canonicalize().ok()?, p.canonicalize().ok()?);
        p.strip_prefix(&root).ok().map(|r| r.display().to_string())
    };
    match (only.and_then(rel), except.and_then(rel)) {
        (Some(o), _) => spec.push(format!(":(top){o}")),
        (None, Some(e)) if !e.is_empty() => {
            spec.push(":(top).".into());
            spec.push(format!(":(top,exclude){e}"));
        }
        _ => {}
    }
    let spec: Vec<&str> = spec.iter().map(String::as_str).collect();
    let commit = git(repo, &["rev-parse", "HEAD"]).unwrap_or_default();
    let status = git(
        repo,
        &[
            &["status", "--porcelain", "--untracked-files=no"],
            &spec[..],
        ]
        .concat(),
    )
    .unwrap_or_default();
    let dirty = !status.is_empty();
    let short = commit.get(..7).unwrap_or("").to_string();
    let diff = dirty
        .then(|| git(repo, &[&["diff", "HEAD"], &spec[..]].concat()).ok())
        .flatten();
    let mut facts = json!({
        "commit": commit,
        "describe": if dirty { format!("{short}-dirty") } else { short },
        "dirty": dirty,
    });
    if let Some(d) = &diff {
        facts["diff_sha256"] = sha256::digest(d.as_bytes()).into();
    }
    (facts, diff)
}

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status().with_context(|| format!("running {cmd:?}"))?;
    if !status.success() {
        bail!("{cmd:?}: {status}");
    }
    Ok(())
}

pub fn build(suite: &Suite, machine: &Machine, o: &BuildOptions) -> Result<()> {
    let flwrs = o
        .flwrs
        .canonicalize()
        .with_context(|| format!("{}", o.flwrs.display()))?;
    if !flwrs.join("app/Cargo.toml").exists() {
        bail!("{} isn't a flwrs checkout (use --flwrs)", flwrs.display());
    }
    let plat = &machine.platform;
    let out = suite.builds().join(plat);
    for d in ["bin", "packages"] {
        let _ = std::fs::remove_dir_all(out.join(d));
    }
    std::fs::create_dir_all(&out)?;
    let out = out.canonicalize()?;
    let context = suite.builds().join("context");
    std::fs::create_dir_all(&context)?;
    let context = context.canonicalize()?;
    std::fs::write(context.join("build.sh"), BUILD_SH)?;
    std::fs::write(context.join("Containerfile"), CONTAINERFILE)?;
    let plugins = if o.plugins.is_empty() {
        let mut found: Vec<String> = std::fs::read_dir(flwrs.join("plugins"))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("manifest.json").exists())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        found
    } else {
        o.plugins.clone()
    };
    let started = Instant::now();
    // What's built, taken before the build: a dirty tree's changes are kept
    // beside it (flwrs.diff) and copied into every run's results.
    let (mut facts, diff) = git_facts(&flwrs, None, Some(&suite.dir));
    let plugin_list = plugins.join(" ");
    if *plat == host_platform() {
        let target = flwrs.join("target/suite");
        run(Command::new("sh")
            .arg(context.join("build.sh"))
            .arg(&flwrs)
            .arg(&out)
            .arg(&target)
            .env("BENCH_PLUGINS", &plugin_list)
            .env("BENCH_SERVER_FEATURES", &o.server_features))?;
    } else if plat == "linux-aarch64" && host_platform() == "macos-aarch64" {
        let engine = if Command::new("podman").arg("--version").output().is_ok() {
            "podman"
        } else {
            "docker"
        };
        let image = "flwrs-bench-build";
        run(Command::new(engine)
            .args(["build", "--platform", "linux/arm64", "-t", image])
            .arg(&context))?;
        // Exactly git's view of the source (tracked, and untracked but not
        // ignored): what flwrs.diff describes, without local data.
        let files = Command::new("git")
            .arg("-C")
            .arg(&flwrs)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .output()?
            .stdout;
        std::fs::write(out.join("sources.list"), files)?;
        let vol = &o.volume_prefix;
        let jobs = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        run(Command::new(engine)
            .args(["run", "--rm", "--platform", "linux/arm64"])
            .arg("-v")
            .arg(format!("{}:/flwrs:ro", flwrs.display()))
            .arg("-v")
            .arg(format!("{}:/out", out.display()))
            .arg("-v")
            .arg(format!("{}:/bench:ro", context.display()))
            .args(["-v", &format!("{vol}-target:/target")])
            .args(["-v", &format!("{vol}-cargo:/usr/local/cargo/registry")])
            .args(["-v", &format!("{vol}-cache:/root/.cache")])
            .args(["-e", &format!("CARGO_BUILD_JOBS={jobs}")])
            .args(["-e", &format!("BENCH_PLUGINS={plugin_list}")])
            .args([
                "-e",
                &format!("BENCH_SERVER_FEATURES={}", o.server_features),
            ])
            .args([image, "sh", "-c"])
            .arg(
                "rsync -a --delete --from0 --files-from=/out/sources.list /flwrs/ /src/ \
                 && sh /bench/build.sh /src /out /target",
            ))?;
    } else {
        bail!(
            "can't build for {plat} on {}: build on a {plat} machine, or put a kit \
             (bin/flwrs-app, packages/) in {}",
            host_platform(),
            out.display()
        );
    }
    // Every package there, whatever the exit status said (a full disk once
    // lost a failed container's status).
    let have: Vec<String> = std::fs::read_dir(out.join("packages"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<&String> = plugins
        .iter()
        .filter(|p| {
            !have
                .iter()
                .any(|h| h.starts_with(&format!("{}-0.", p.replace('_', "-"))))
        })
        .collect();
    if !missing.is_empty() || !out.join("bin/flwrs-app").exists() {
        bail!("the build is incomplete: missing {missing:?} or the server (see the build output)");
    }
    let _ = std::fs::remove_file(out.join("flwrs.diff"));
    if let Some(d) = diff {
        std::fs::write(out.join("flwrs.diff"), d)?;
    }
    let describe = facts["describe"].as_str().unwrap_or("").to_string();
    facts = json!({
        "platform": plat,
        "flwrs": facts,
        "built": jiff::Zoned::now().strftime("%Y-%m-%dT%H:%M:%S%z").to_string(),
        "seconds": started.elapsed().as_secs(),
        "server_features": o.server_features,
    });
    std::fs::write(
        out.join("build.json"),
        serde_json::to_string_pretty(&facts)? + "\n",
    )?;
    log(&format!(
        "built {plat} from flwrs {describe} in {} s → {}",
        started.elapsed().as_secs(),
        out.display()
    ));
    Ok(())
}
