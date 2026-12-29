//! `package`: builds a plugin and packages it as a ZIP the server accepts
//! (`POST /api/plugins`).
//!
//! - A Rust crate (a `Cargo.toml` in the folder, no `[build]` in
//!   `trellis.toml`): `cargo build` (release unless asked otherwise, for the
//!   host or `--target`); the crate's version must equal the manifest's, and
//!   the manifest's `platforms` becomes the build's platform.
//! - `[build]` in `trellis.toml`: its command, then its `executable`.
//! - Neither: the manifest's executable as it is in the folder (a script).
//! - A remote plugin definition (`"launch": "remote"`): nothing is built;
//!   the ZIP holds the manifest and its files, without an executable.
//!
//! The ZIP is reproducible (sorted entries, fixed timestamps, explicit
//! permissions) and checked with the server's own rules before it's kept.

use crate::config::{Config, Flavor, expand};
use flwrs_plugin::package::{self, Limits, MANIFEST_FILE, Manifest, current_platform};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::write::SimpleFileOptions;

/// What to package.
#[derive(Debug, Clone)]
pub struct PackageOptions {
    /// The plugin folder (with `manifest.json`).
    pub dir: PathBuf,
    /// A Rust target triple to cross-build for.
    pub target: Option<String>,
    /// Targets of `trellis.toml` `[[targets]]` to build into one manifest
    /// version 3 package (`targets/<key>/` each); empty: one build.
    pub targets: Vec<String>,
    /// A flavor from `trellis.toml`.
    pub flavor: Option<String>,
    /// Release build (Rust crates); a debug build otherwise.
    pub release: bool,
    /// Where the ZIP goes (default: `<cargo target dir>/plugins/` for a Rust
    /// crate, a remote plugin definition's included, `<dir>/dist/` otherwise).
    pub out: Option<PathBuf>,
    /// A `trellis.toml` other than `<dir>/trellis.toml`.
    pub config: Option<PathBuf>,
    /// The cargo target directory for a Rust crate's build (default: cargo's
    /// own). A build started from inside another cargo run (a test) should
    /// use its own: a single-package build unifies features differently, and
    /// would otherwise replace the outer run's artifacts while it uses them.
    pub target_dir: Option<PathBuf>,
}

impl PackageOptions {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            target: None,
            targets: vec![],
            flavor: None,
            release: true,
            out: None,
            config: None,
            target_dir: None,
        }
    }
}

/// A package that was written and passed the server's checks.
#[derive(Debug, Clone)]
pub struct Packaged {
    pub path: PathBuf,
    pub manifest: Manifest,
    /// The platform written into the manifest (native builds).
    pub platform: Option<String>,
    /// A multi-target package's targets.
    pub targets: Vec<String>,
    /// ZIP size in bytes.
    pub size: u64,
    /// Executable size in bytes.
    pub executable_size: u64,
}

/// A build's result.
struct Build {
    executable: PathBuf,
    /// The platform of a native (cargo) build.
    platform: Option<String>,
    /// Where the ZIP goes by default.
    default_out: PathBuf,
    /// A Rust crate's configurator binary.
    configurator: Option<PathBuf>,
    /// The flavor's other binaries (`binaries`), by name.
    extras: Vec<(String, PathBuf)>,
    /// Probes built from the crate: their index in the manifest's `probes`.
    probes: Vec<(usize, PathBuf)>,
}

/// Builds the plugin's executable: `[build]`, cargo, or the manifest's file.
fn build(
    opts: &PackageOptions,
    config: &Config,
    flavor: Option<&Flavor>,
    manifest: &Manifest,
    manifest_file: &str,
    key: Option<&str>,
) -> Result<Build, String> {
    let dir = &opts.dir;
    let profile = if opts.release { "release" } else { "debug" };
    // A Rust plugin's configurator is another binary of the crate, named as the file.
    let configurator_bin = manifest
        .configurator
        .as_ref()
        .filter(|c| !c.executable.is_empty())
        .map(|c| {
            Path::new(&c.executable)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let flavor_extras = flavor.map(|f| f.binaries.as_slice()).unwrap_or_default();
    // A Rust plugin's probe that isn't a file in its folder is a binary of
    // the crate, named as the file (a single build: a package's probes are
    // shared by its targets).
    let probe_bins: Vec<(usize, String)> =
        if config.build.is_none() && dir.join("Cargo.toml").is_file() {
            manifest
                .probes
                .iter()
                .enumerate()
                .filter(|(_, p)| !dir.join(&p.executable).is_file())
                .filter_map(|(i, p)| {
                    Path::new(&p.executable)
                        .file_stem()
                        .map(|s| (i, s.to_string_lossy().into_owned()))
                })
                .collect()
        } else {
            vec![]
        };
    if key.is_some()
        && let Some((i, _)) = probe_bins.first()
    {
        return Err(format!(
            "probes[{i}] {} isn't in the plugin folder: a package with targets shares its probes, so they're packed as files, not built per target",
            manifest.probes[*i].executable
        ));
    }
    let mut extras: Vec<String> = flavor_extras.to_vec();
    for (_, bin) in &probe_bins {
        if !extras.contains(bin) {
            extras.push(bin.clone());
        }
    }
    let extras = extras.as_slice();
    if !flavor_extras.is_empty() && (config.build.is_some() || !dir.join("Cargo.toml").is_file()) {
        return Err(
            "a flavor's binaries are binaries of a Rust crate: this plugin isn't one".into(),
        );
    }
    let built = if let Some(build) = &config.build {
        let (program, args) = build
            .command
            .split_first()
            .ok_or("[build] command is empty")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(dir)
            .env("TRELLIS_PROFILE", profile)
            .env("TRELLIS_FLAVOR", opts.flavor.as_deref().unwrap_or(""));
        if let Some(target) = &opts.target {
            command.env("TRELLIS_TARGET", target);
        }
        if let Some(key) = key {
            command.env("TRELLIS_TARGET_KEY", key);
        }
        let status = command
            .status()
            .map_err(|e| format!("couldn't run {program}: {e}"))?;
        if !status.success() {
            return Err(format!("the build command failed ({status})"));
        }
        Build {
            executable: dir.join(&build.executable),
            platform: None,
            default_out: dir.join("dist"),
            configurator: None,
            extras: vec![],
            probes: vec![],
        }
    } else if dir.join("Cargo.toml").is_file() {
        let built = cargo_build(dir, opts, flavor, configurator_bin.as_deref(), extras)?;
        if built.version != manifest.version {
            return Err(format!(
                "{manifest_file} version {} doesn't match Cargo.toml version {}",
                manifest.version, built.version
            ));
        }
        let probes = probe_bins
            .iter()
            .filter_map(|(i, bin)| {
                built
                    .extras
                    .iter()
                    .find(|(b, _)| b == bin)
                    .map(|(_, path)| (*i, path.clone()))
            })
            .collect();
        Build {
            executable: built.binary,
            platform: Some(platform_of(opts.target.as_deref())?),
            default_out: built.target_dir.join("plugins"),
            configurator: built.configurator,
            extras: built
                .extras
                .into_iter()
                .filter(|(b, _)| flavor_extras.contains(b))
                .collect(),
            probes,
        }
    } else if manifest.executable.is_empty() {
        return Err(format!(
            "{manifest_file} is a remote plugin definition: there's nothing to build without [build] in trellis.toml or a Cargo.toml (or give the remote plugin's executable)"
        ));
    } else {
        Build {
            executable: dir.join(&manifest.executable),
            platform: None,
            default_out: dir.join("dist"),
            configurator: None,
            extras: vec![],
            probes: vec![],
        }
    };
    if !built.executable.is_file() {
        return Err(format!(
            "the executable {} doesn't exist",
            built.executable.display()
        ));
    }
    Ok(built)
}

/// Builds the program of a remote plugin definition's folder for checks
/// (`[build]` in `trellis.toml`, or a Rust crate), without packaging it: the
/// definition's package has no executable, but `audit`, `test` and `bench`
/// run the plugin that will connect from elsewhere.
pub fn build_remote_executable(opts: &PackageOptions) -> Result<PathBuf, String> {
    let config = match &opts.config {
        Some(path) => Config::read(path)?,
        None => Config::load(&opts.dir)?,
    };
    let file = opts.dir.join(MANIFEST_FILE);
    let manifest: Manifest = serde_json::from_str(
        &std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?,
    )
    .map_err(|e| format!("{MANIFEST_FILE}: {e}"))?;
    Ok(build(opts, &config, None, &manifest, MANIFEST_FILE, None)?.executable)
}

/// Where a remote plugin definition's ZIP goes by default: where the
/// plugin's builds go (`<cargo target dir>/plugins/` for a Rust crate without
/// `[build]`), else `<dir>/dist/`. Nothing is built.
fn remote_default_out(
    dir: &Path,
    config: &Config,
    opts: &PackageOptions,
) -> Result<PathBuf, String> {
    if config.build.is_none() && dir.join("Cargo.toml").is_file() {
        let metadata = cargo_metadata(&dir.join("Cargo.toml"), opts)?;
        Ok(target_directory(&metadata).join("plugins"))
    } else {
        Ok(dir.join("dist"))
    }
}

/// The path a built executable is packed at: the manifest's, plus `.exe`
/// for a Windows build (Windows starts a program only by its extension) when
/// the manifest names none.
fn packed_name(built: &Path, path: &str) -> String {
    let is_exe = built
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if is_exe && Path::new(path).extension().is_none() {
        format!("{path}.exe")
    } else {
        path.to_string()
    }
}

/// The plugin's settings and manifest, as `package` reads them.
struct Source {
    config: Config,
    flavor: Option<Flavor>,
    manifest_file: String,
    manifest_value: Value,
    manifest: Manifest,
}

fn load(opts: &PackageOptions) -> Result<Source, String> {
    let dir = &opts.dir;
    let config = match &opts.config {
        Some(path) => Config::read(path)?,
        None => Config::load(dir)?,
    };
    let flavor = match &opts.flavor {
        None => None,
        Some(name) => Some(
            config
                .flavors
                .get(name)
                .cloned()
                .ok_or_else(|| format!("no flavor {name:?} in trellis.toml"))?,
        ),
    };
    let manifest_file = flavor
        .as_ref()
        .and_then(|f| f.manifest.clone())
        .unwrap_or_else(|| MANIFEST_FILE.to_string());
    let manifest_text = std::fs::read_to_string(dir.join(&manifest_file))
        .map_err(|e| format!("{}: {e}", dir.join(&manifest_file).display()))?;
    let manifest_value: Value =
        serde_json::from_str(&manifest_text).map_err(|e| format!("{manifest_file}: {e}"))?;
    let manifest: Manifest = serde_json::from_value(manifest_value.clone())
        .map_err(|e| format!("{manifest_file}: {e}"))?;
    Ok(Source {
        config,
        flavor,
        manifest_file,
        manifest_value,
        manifest,
    })
}

/// Files in the ZIP: path → (where it comes from, mode).
type Files = BTreeMap<String, (PathBuf, u32)>;

/// Builds and packages the plugin in `opts.dir`: one build, or with
/// `opts.targets` one build per target in one manifest version 3 package.
pub fn package(opts: &PackageOptions) -> Result<Packaged, String> {
    let source = load(opts)?;
    if !opts.targets.is_empty() {
        return package_targets(opts, source);
    }
    if source.manifest.targets.is_some() {
        return package_prebuilt(opts, source);
    }
    let dir = &opts.dir;
    let Source {
        config,
        flavor,
        manifest_file,
        mut manifest_value,
        manifest,
    } = source;
    let flavor = flavor.as_ref();
    let remote = manifest.is_remote_only();

    // Build (a remote plugin definition: nothing to build or pack).
    let (executable, platform, default_out, configurator_built, extras, probes) = if remote {
        (
            None,
            None,
            remote_default_out(dir, &config, opts)?,
            None,
            vec![],
            vec![],
        )
    } else {
        let built = build(opts, &config, flavor, &manifest, &manifest_file, None)?;
        (
            Some(built.executable),
            built.platform,
            built.default_out,
            built.configurator,
            built.extras,
            built.probes,
        )
    };
    if let Some(platform) = &platform {
        manifest_value["platforms"] = Value::Array(vec![Value::String(platform.clone())]);
    }

    let mut files = Files::new();
    if let Some(executable) = &executable {
        let name = packed_name(executable, &manifest.executable);
        manifest_value["executable"] = Value::String(name.clone());
        files.insert(name, (executable.clone(), 0o755));
    }
    if let Some(name) = pack_configurator(dir, &manifest, configurator_built, "", &mut files)? {
        manifest_value["configurator"]["executable"] = Value::String(name);
    }
    if let Some(executable) = &executable {
        pack_extras(
            &packed_name(executable, &manifest.executable),
            &extras,
            &mut files,
        )?;
    }
    for (i, path) in &probes {
        let name = packed_name(path, &manifest.probes[*i].executable);
        manifest_value["probes"][*i]["executable"] = Value::String(name.clone());
        files.insert(name, (path.clone(), 0o755));
    }
    let built_probes: Vec<usize> = probes.iter().map(|(i, _)| *i).collect();
    data_files(dir, &config, &manifest, &built_probes, &mut files)?;

    let mut name = base_name(opts, &manifest);
    if let Some(platform) = &platform {
        name.push_str(&format!("-{platform}"));
    }
    // The server's checks, for the platform the package is for.
    let check_platform = platform
        .clone()
        .or_else(|| manifest.platforms.as_ref().and_then(|p| p.first().cloned()))
        .unwrap_or_else(current_platform);
    let (os, arch) = check_platform
        .split_once('-')
        .ok_or_else(|| format!("platform {check_platform:?} isn't <os>-<arch>"))?;
    let host = package::Capabilities::of_platform(os, arch);
    let out_dir = opts.out.clone().unwrap_or(default_out);
    let (out, size, manifest) =
        write_checked(&out_dir, &name, &manifest_value, &files, Some(&host))?;
    let executable_size = executable
        .as_ref()
        .and_then(|e| std::fs::metadata(e).ok())
        .map_or(0, |m| m.len());
    Ok(Packaged {
        path: out,
        manifest,
        platform,
        targets: vec![],
        size,
        executable_size,
    })
}

/// A manifest that names its targets already (version 3, programs built
/// elsewhere, e.g. by `go build` per platform): every program packed from
/// the folder as it is.
fn package_prebuilt(opts: &PackageOptions, source: Source) -> Result<Packaged, String> {
    let dir = &opts.dir;
    let Source {
        config,
        manifest_value,
        manifest,
        ..
    } = source;
    if opts.target.is_some() || config.build.is_some() {
        return Err(
            "the manifest names its targets: their programs are packed as they are in the folder, so there's nothing to build (no --target, no [build]); or let trellis build them with [[targets]] in trellis.toml and a manifest without targets"
                .into(),
        );
    }
    let mut files = Files::new();
    data_files(dir, &config, &manifest, &[], &mut files)?;
    for (field, path) in manifest.file_references() {
        if crate::target::is_program(&field) {
            files.insert(path.clone(), (dir.join(&path), 0o755));
        }
    }
    let out_dir = opts.out.clone().unwrap_or_else(|| dir.join("dist"));
    let name = base_name(opts, &manifest);
    let (out, size, manifest) = write_checked(&out_dir, &name, &manifest_value, &files, None)?;
    Ok(Packaged {
        path: out,
        targets: manifest
            .targets
            .iter()
            .flatten()
            .map(|t| t.key.clone())
            .collect(),
        manifest,
        platform: None,
        size,
        executable_size: 0,
    })
}

/// Builds each target of `opts.targets` (`[[targets]]` in `trellis.toml`)
/// into `targets/<key>/` of one manifest version 3 package.
fn package_targets(opts: &PackageOptions, source: Source) -> Result<Packaged, String> {
    let dir = &opts.dir;
    let Source {
        config,
        flavor,
        manifest_file,
        mut manifest_value,
        manifest,
    } = source;
    if manifest.is_remote_only() {
        return Err("a remote plugin definition has no programs to build per target".into());
    }
    if manifest.targets.is_some() {
        return Err(format!(
            "{manifest_file} names its targets already: trellis writes them from [[targets]]"
        ));
    }
    if opts.target.is_some() {
        return Err(
            "--target and --targets don't go together: each target names its triple".into(),
        );
    }
    for key in &opts.targets {
        if !config.targets.iter().any(|t| &t.key == key) {
            return Err(format!("no target {key:?} in trellis.toml [[targets]]"));
        }
    }
    let mut files = Files::new();
    let mut targets = vec![];
    let mut default_out = None;
    let mut executable_size = 0;
    // In [[targets]] order: the order of preference.
    for t in config
        .targets
        .iter()
        .filter(|t| opts.targets.contains(&t.key))
    {
        let target_opts = PackageOptions {
            target: t.triple.clone(),
            targets: vec![],
            ..opts.clone()
        };
        let mut target_flavor = flavor.clone().unwrap_or_default();
        target_flavor.features.extend(t.features.iter().cloned());
        target_flavor.no_default_features |= t.no_default_features;
        let mut target_config = config.clone();
        let mut target_manifest = manifest.clone();
        if let Some(exe) = &t.executable {
            match target_config.build.as_mut() {
                Some(build) => build.executable = exe.clone(),
                None => target_manifest.executable = exe.clone(),
            }
        }
        let built = build(
            &target_opts,
            &target_config,
            Some(&target_flavor),
            &target_manifest,
            &manifest_file,
            Some(&t.key),
        )
        .map_err(|e| format!("target {}: {e}", t.key))?;
        default_out.get_or_insert(built.default_out.clone());
        executable_size += std::fs::metadata(&built.executable).map_or(0, |m| m.len());

        let folder = format!("targets/{}", t.key);
        let mut entry = serde_json::Map::new();
        entry.insert("key".into(), t.key.clone().into());
        entry.insert("dir".into(), folder.clone().into());
        let mut requires = t.requires.clone();
        let platform = match (&built.platform, &t.triple) {
            (Some(p), _) => Some(p.clone()),
            (None, Some(triple)) => Some(platform_of(Some(triple))?),
            (None, None) => None,
        };
        if let Some((os, arch)) = platform.as_deref().and_then(|p| p.split_once('-')) {
            requires.os.get_or_insert_with(|| os.to_string());
            requires.arch.get_or_insert_with(|| arch.to_string());
        }
        entry.insert(
            "requires".into(),
            serde_json::to_value(&requires).map_err(|e| e.to_string())?,
        );
        let executable = packed_name(&built.executable, &manifest.executable);
        if executable != manifest.executable {
            entry.insert("executable".into(), executable.clone().into());
        }
        files.insert(
            package::manifest::join(&folder, &executable),
            (built.executable.clone(), 0o755),
        );
        if let Some(c) = manifest
            .configurator
            .as_ref()
            .filter(|c| !c.executable.is_empty())
        {
            let name = pack_configurator(dir, &manifest, built.configurator, &folder, &mut files)?
                .unwrap_or_default();
            if name != c.executable {
                entry.insert("configurator".into(), name.into());
            }
        }
        let mut extras = Files::new();
        pack_extras(&executable, &built.extras, &mut extras)?;
        for (name, file) in extras {
            files.insert(package::manifest::join(&folder, &name), file);
        }
        targets.push(Value::Object(entry));
    }
    let map = manifest_value
        .as_object_mut()
        .ok_or("the manifest isn't a JSON object")?;
    map.insert("manifest_version".into(), package::MANIFEST_VERSION.into());
    map.remove("platforms");
    map.insert("targets".into(), Value::Array(targets));
    data_files(dir, &config, &manifest, &[], &mut files)?;

    let mut name = base_name(opts, &manifest);
    match opts.targets.as_slice() {
        [one] => name.push_str(&format!("-{one}")),
        _ => name.push_str("-multi"),
    }
    let out_dir = opts
        .out
        .clone()
        .or(default_out)
        .unwrap_or_else(|| dir.join("dist"));
    let (out, size, manifest) = write_checked(&out_dir, &name, &manifest_value, &files, None)?;
    Ok(Packaged {
        path: out,
        targets: manifest
            .targets
            .iter()
            .flatten()
            .map(|t| t.key.clone())
            .collect(),
        manifest,
        platform: None,
        size,
        executable_size,
    })
}

/// Packs the configurator (built, or from the folder) at its path inside
/// `folder`; its packed path relative to `folder`.
fn pack_configurator(
    dir: &Path,
    manifest: &Manifest,
    built: Option<PathBuf>,
    folder: &str,
    files: &mut Files,
) -> Result<Option<String>, String> {
    let Some(c) = manifest
        .configurator
        .as_ref()
        .filter(|c| !c.executable.is_empty())
    else {
        return Ok(None);
    };
    let source = built.unwrap_or_else(|| dir.join(&c.executable));
    if !source.is_file() {
        return Err(format!(
            "the configurator {} doesn't exist",
            source.display()
        ));
    }
    let name = packed_name(&source, &c.executable);
    files.insert(package::manifest::join(folder, &name), (source, 0o755));
    Ok(Some(name))
}

/// A flavor's other binaries, beside the executable (packed at `executable`).
fn pack_extras(
    executable: &str,
    extras: &[(String, PathBuf)],
    files: &mut Files,
) -> Result<(), String> {
    let beside = Path::new(executable)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    for (bin, path) in extras {
        let name = package::manifest::join(&beside, &packed_name(path, bin));
        if files.contains_key(&name) || name == executable {
            return Err(format!(
                "the binary {bin} would replace {name} in the package"
            ));
        }
        files.insert(name, (path.clone(), 0o755));
    }
    Ok(())
}

/// Every file but the programs: what the manifest and the launch-args
/// schema name (probes executable, but those `built_probes`), and
/// `[package] include`.
fn data_files(
    dir: &Path,
    config: &Config,
    manifest: &Manifest,
    built_probes: &[usize],
    files: &mut Files,
) -> Result<(), String> {
    for (field, path) in manifest.file_references() {
        let built = built_probes
            .iter()
            .any(|i| field == format!("probes[{i}].executable"));
        if !crate::target::is_program(&field) && !built {
            let mode = if field.starts_with("probes[") {
                0o755
            } else {
                0o644
            };
            files.insert(path.clone(), (dir.join(&path), mode));
        }
    }
    // Files the launch-args schema names (a code field's `definitions`).
    if let Some(schema_path) = &manifest.launch_args_schema {
        let text = std::fs::read_to_string(dir.join(schema_path))
            .map_err(|e| format!("{schema_path}: {e}"))?;
        let schema: Value =
            serde_json::from_str(&text).map_err(|e| format!("{schema_path}: {e}"))?;
        let (spec, _) = package::LaunchSpec::new(manifest, Some(&schema));
        for (_, path) in spec.file_references() {
            files.insert(path.to_string(), (dir.join(path), 0o644));
        }
    }
    let excluded: Vec<glob::Pattern> = config
        .package
        .exclude
        .iter()
        .map(|p| glob::Pattern::new(p).map_err(|e| format!("exclude {p:?}: {e}")))
        .collect::<Result<_, _>>()?;
    if !config.package.include.is_empty() {
        for path in expand(dir, &config.package.include, "")? {
            let relative = path
                .strip_prefix(dir)
                .map_err(|_| format!("{} is outside the plugin folder", path.display()))?;
            let name = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if name == MANIFEST_FILE || excluded.iter().any(|p| p.matches(&name)) {
                continue;
            }
            files.entry(name).or_insert((path, 0o644));
        }
    }
    Ok(())
}

/// `<id>-<version>`, and the flavor unless the id already names it
/// (`http-source-edge`).
fn base_name(opts: &PackageOptions, manifest: &Manifest) -> String {
    let mut name = format!("{}-{}", manifest.id, manifest.version);
    if let Some(flavor) = opts
        .flavor
        .as_ref()
        .filter(|f| !manifest.id.ends_with(&format!("-{f}")))
    {
        name.push_str(&format!("-{flavor}"));
    }
    name
}

/// Writes `<out_dir>/<name>.zip` and checks it with the server's rules (for
/// `host`: a package without targets): the path, size and manifest.
fn write_checked(
    out_dir: &Path,
    name: &str,
    manifest_value: &Value,
    files: &Files,
    host: Option<&package::Capabilities>,
) -> Result<(PathBuf, u64, Manifest), String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let out = out_dir.join(format!("{name}.zip"));
    let partial = out_dir.join(format!(".{name}.zip.partial"));
    let manifest_json = serde_json::to_string_pretty(manifest_value).map_err(|e| e.to_string())?;
    let entries: Vec<(String, Content, u32)> = files
        .iter()
        .map(|(name, (source, mode))| (name.clone(), Content::File(source.clone()), *mode))
        .collect();
    if let Err(e) = write_zip(&partial, &manifest_json, &entries) {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    let manifest: Manifest =
        serde_json::from_value(manifest_value.clone()).map_err(|e| e.to_string())?;
    // A version 3 package's targets name what they need themselves.
    let host = host.filter(|_| manifest.targets.is_none());
    if let Err(e) = package::validate(&partial, &Limits::default(), host, &|_| vec![]) {
        let _ = std::fs::remove_file(&partial);
        return Err(e.to_string());
    }
    std::fs::rename(&partial, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    Ok((out, size, manifest))
}

/// What a ZIP entry holds.
pub(crate) enum Content {
    File(PathBuf),
    Bytes(Vec<u8>),
}

/// A reproducible ZIP: the manifest first, then `entries` in their order.
pub(crate) fn write_zip(
    path: &Path,
    manifest_json: &str,
    entries: &[(String, Content, u32)],
) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut zip = zip::ZipWriter::new(file);
    // Fixed timestamps (the ZIP epoch) and explicit modes: the same input
    // gives the same bytes.
    let options = |mode: u32| {
        SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default())
            // On Windows too: a DOS entry would lose the mode, and with it
            // which files are programs.
            .system(zip::System::Unix)
            .unix_permissions(mode)
    };
    zip.start_file(MANIFEST_FILE, options(0o644))
        .map_err(|e| e.to_string())?;
    zip.write_all(manifest_json.as_bytes())
        .map_err(|e| e.to_string())?;
    for (name, content, mode) in entries {
        let data = match content {
            Content::File(source) => {
                std::fs::read(source).map_err(|e| format!("{}: {e}", source.display()))?
            }
            Content::Bytes(bytes) => bytes.clone(),
        };
        zip.start_file(name.as_str(), options(*mode))
            .map_err(|e| e.to_string())?;
        zip.write_all(&data).map_err(|e| e.to_string())?;
    }
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

struct Built {
    binary: PathBuf,
    /// The configurator's binary (a second binary of the crate).
    configurator: Option<PathBuf>,
    /// More binaries asked for, by name.
    extras: Vec<(String, PathBuf)>,
    version: String,
    target_dir: PathBuf,
}

fn cargo() -> Command {
    Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

/// `cargo metadata` (no dependencies) of the crate whose `Cargo.toml` is
/// `manifest_path`, with `opts.target_dir` as its target directory if given.
fn cargo_metadata(manifest_path: &Path, opts: &PackageOptions) -> Result<Value, String> {
    let mut command = cargo();
    if let Some(target_dir) = &opts.target_dir {
        command.env("CARGO_TARGET_DIR", target_dir);
    }
    let output = command
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(manifest_path)
        .output()
        .map_err(|e| format!("couldn't run cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("cargo metadata: {e}"))
}

fn target_directory(metadata: &Value) -> PathBuf {
    PathBuf::from(metadata["target_directory"].as_str().unwrap_or("target"))
}

/// `cargo build` of the crate in `dir`; returns its binary.
fn cargo_build(
    dir: &Path,
    opts: &PackageOptions,
    flavor: Option<&Flavor>,
    configurator_bin: Option<&str>,
    extras: &[String],
) -> Result<Built, String> {
    let manifest_path = dir.join("Cargo.toml");
    let cargo = || {
        let mut command = cargo();
        if let Some(target_dir) = &opts.target_dir {
            command.env("CARGO_TARGET_DIR", target_dir);
        }
        command
    };
    let metadata = cargo_metadata(&manifest_path, opts)?;
    let wanted = manifest_path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let package = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| {
            p["manifest_path"]
                .as_str()
                .and_then(|m| Path::new(m).canonicalize().ok())
                .is_some_and(|m| m == wanted)
        })
        .ok_or_else(|| format!("no package for {} in cargo metadata", wanted.display()))?;
    let name = package["name"].as_str().unwrap_or_default().to_string();
    let version = package["version"].as_str().unwrap_or_default().to_string();
    let bins: Vec<String> = package["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| {
            t["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|k| k == "bin"))
        })
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    if let Some(c) = configurator_bin
        && !bins.iter().any(|b| b == c)
    {
        return Err(format!(
            "the manifest's configurator is {c:?}, but the crate {name} has no binary of that name"
        ));
    }
    if let Some(missing) = extras.iter().find(|e| !bins.contains(e)) {
        return Err(format!("the crate {name} has no binary {missing:?}"));
    }
    let plugin_bins: Vec<String> = bins
        .iter()
        .filter(|b| Some(b.as_str()) != configurator_bin && !extras.contains(b))
        .cloned()
        .collect();
    let bin = match plugin_bins.as_slice() {
        [one] => one.clone(),
        [] => return Err(format!("the crate {name} has no binary")),
        _ if bins.contains(&name) => name.clone(),
        _ => {
            return Err(format!(
                "the crate {name} has several binaries ({}) and none is named after it",
                bins.join(", ")
            ));
        }
    };
    let target_dir = target_directory(&metadata);

    let mut build = cargo();
    build
        .args(["build", "--manifest-path"])
        .arg(&manifest_path)
        .args(["--package", &name, "--bin", &bin]);
    if let Some(c) = configurator_bin {
        build.args(["--bin", c]);
    }
    for extra in extras {
        build.args(["--bin", extra]);
    }
    if opts.release {
        build.arg("--release");
    }
    if let Some(target) = &opts.target {
        build.args(["--target", target]);
    }
    if let Some(flavor) = flavor {
        if flavor.no_default_features {
            build.arg("--no-default-features");
        }
        if !flavor.features.is_empty() {
            build.args(["--features", &flavor.features.join(",")]);
        }
    }
    let status = build
        .status()
        .map_err(|e| format!("couldn't run cargo build: {e}"))?;
    if !status.success() {
        return Err(format!("cargo build failed for {name}"));
    }
    let mut binary_dir = target_dir.clone();
    if let Some(target) = &opts.target {
        binary_dir.push(target);
    }
    binary_dir.push(if opts.release { "release" } else { "debug" });
    let windows = match &opts.target {
        Some(t) => t.contains("windows"),
        None => cfg!(windows),
    };
    let exe = |b: &str| binary_dir.join(format!("{b}{}", if windows { ".exe" } else { "" }));
    Ok(Built {
        configurator: configurator_bin.map(exe),
        extras: extras.iter().map(|e| (e.clone(), exe(e))).collect(),
        binary: exe(&bin),
        version,
        target_dir,
    })
}

/// The manifest platform (`<os>-<arch>`, as `std::env::consts` names them)
/// of a Rust target triple, or of the host.
pub fn platform_of(triple: Option<&str>) -> Result<String, String> {
    let Some(triple) = triple else {
        return Ok(current_platform());
    };
    let arch_part = triple.split('-').next().unwrap_or_default();
    let arch = match arch_part {
        "x86_64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        "i386" | "i586" | "i686" => "x86",
        a if a.starts_with("armv") || a.starts_with("thumbv") || a == "arm" => "arm",
        a if a.starts_with("riscv64") => "riscv64",
        a if a.starts_with("powerpc64") => "powerpc64",
        "s390x" => "s390x",
        "loongarch64" => "loongarch64",
        other => return Err(format!("unknown architecture {other:?} in {triple}")),
    };
    let os = if triple.contains("apple-darwin") {
        "macos"
    } else if triple.contains("apple-ios") {
        "ios"
    } else if triple.contains("android") {
        "android"
    } else if triple.contains("linux") {
        "linux"
    } else if triple.contains("windows") {
        "windows"
    } else if let Some(os) = [
        "freebsd",
        "netbsd",
        "openbsd",
        "dragonfly",
        "illumos",
        "solaris",
    ]
    .into_iter()
    .find(|os| triple.contains(os))
    {
        os
    } else {
        return Err(format!("unknown operating system in {triple}"));
    };
    Ok(format!("{os}-{arch}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_executables_are_packed_with_their_extension() {
        let exe = Path::new("target/release/plugin.exe");
        assert_eq!(packed_name(exe, "bin/plugin"), "bin/plugin.exe");
        assert_eq!(packed_name(exe, "bin/plugin.exe"), "bin/plugin.exe");
        assert_eq!(
            packed_name(Path::new("target/release/plugin"), "bin/plugin"),
            "bin/plugin"
        );
    }

    #[test]
    fn platforms_of_targets() {
        for (triple, platform) in [
            ("x86_64-unknown-linux-gnu", "linux-x86_64"),
            ("aarch64-unknown-linux-musl", "linux-aarch64"),
            ("armv7-unknown-linux-gnueabihf", "linux-arm"),
            ("aarch64-apple-darwin", "macos-aarch64"),
            ("x86_64-pc-windows-msvc", "windows-x86_64"),
            ("i686-pc-windows-gnu", "windows-x86"),
            ("x86_64-unknown-freebsd", "freebsd-x86_64"),
            ("x86_64-unknown-illumos", "illumos-x86_64"),
            ("riscv64gc-unknown-linux-gnu", "linux-riscv64"),
        ] {
            assert_eq!(platform_of(Some(triple)).unwrap(), platform, "{triple}");
        }
        assert!(platform_of(Some("wasm32-unknown-unknown")).is_err());
        assert_eq!(platform_of(None).unwrap(), current_platform());
    }

    #[cfg(unix)]
    #[test]
    fn script_plugins_are_packaged_reproducibly_and_pass_the_server_checks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("schema")).unwrap();
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::write(root.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(root.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::fs::write(
            root.join("schema/in.json"),
            r#"{"fields":[{"key":"t","type":"STRING"}]}"#,
        )
        .unwrap();
        std::fs::write(root.join("models/a.bin"), [1u8, 2, 3]).unwrap();
        std::fs::write(root.join("models/skip.tmp"), "x").unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{"manifest_version":1,"id":"demo","name":"Demo","version":"1.2.3","type":"SINK","executable":"run.sh","payload_schemas":{"in":"schema/in.json"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("trellis.toml"),
            "[package]\ninclude = [\"models/**\"]\nexclude = [\"**/*.tmp\"]\n",
        )
        .unwrap();
        let first = package(&PackageOptions::new(root)).unwrap();
        assert_eq!(first.path, root.join("dist/demo-1.2.3.zip"));
        assert_eq!(first.platform, None);
        let bytes = std::fs::read(&first.path).unwrap();
        let second = package(&PackageOptions::new(root)).unwrap();
        assert_eq!(std::fs::read(&second.path).unwrap(), bytes, "reproducible");

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&first.path).unwrap()).unwrap();
        let names: Vec<String> = archive
            .file_names()
            .map(|n| n.unwrap().to_string())
            .collect();
        assert!(names.contains(&"models/a.bin".to_string()), "{names:?}");
        assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
        assert_eq!(
            archive.by_name("run.sh").unwrap().unix_mode().unwrap() & 0o777,
            0o755
        );
    }

    /// A remote plugin definition builds nothing, but its ZIP goes where the
    /// folder's builds go: the crate's target folder, else `dist/`.
    #[test]
    fn remote_definitions_go_where_builds_go() {
        let manifest = r#"{"manifest_version":2,"id":"demo-remote","name":"Demo","version":"0.1.0","type":"SINK","launch":"remote","payload_schemas":{"in":"schema/in.json"}}"#;
        let write = |root: &Path| {
            std::fs::create_dir_all(root.join("schema")).unwrap();
            std::fs::write(
                root.join("schema/in.json"),
                r#"{"fields":[{"key":"t","type":"STRING"}]}"#,
            )
            .unwrap();
            std::fs::write(root.join("manifest.json"), manifest).unwrap();
        };

        let plain = tempfile::tempdir().unwrap();
        write(plain.path());
        let packaged = package(&PackageOptions::new(plain.path())).unwrap();
        assert_eq!(
            packaged.path,
            plain.path().join("dist/demo-remote-0.1.0.zip")
        );

        let krate = tempfile::tempdir().unwrap();
        let root = krate.path();
        write(root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .unwrap();
        let target_dir = root.join("elsewhere");
        let opts = PackageOptions {
            target_dir: Some(target_dir.clone()),
            ..PackageOptions::new(root)
        };
        let packaged = package(&opts).unwrap();
        assert_eq!(
            packaged.path.canonicalize().unwrap(),
            target_dir
                .join("plugins/demo-remote-0.1.0.zip")
                .canonicalize()
                .unwrap()
        );
        assert!(!root.join("dist").exists());
    }

    /// A Rust plugin's probe that isn't a file of its folder is built from
    /// the crate and packed, executable, at the manifest's path.
    #[test]
    fn a_crate_s_probe_is_built_and_packed() {
        let krate = tempfile::tempdir().unwrap();
        let root = krate.path();
        std::fs::create_dir_all(root.join("src/bin")).unwrap();
        std::fs::create_dir_all(root.join("schema")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            root.join("src/bin/demo-probe.rs"),
            "fn main() { println!(\"{{\\\"version\\\":1}}\"); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("schema/in.json"),
            r#"{"fields":[{"key":"t","type":"STRING"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{"manifest_version":3,"id":"demo","name":"Demo","version":"0.1.0","type":"SINK","executable":"bin/demo","payload_schemas":{"in":"schema/in.json"},"probes":[{"executable":"bin/demo-probe"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
        )
        .unwrap();
        let opts = PackageOptions {
            target_dir: Some(root.join("target")),
            ..PackageOptions::new(root)
        };
        let packaged = package(&opts).unwrap();
        let found = entries(&packaged.path);
        let exe = if cfg!(windows) { ".exe" } else { "" };
        assert_eq!(
            found.get(&format!("bin/demo-probe{exe}")),
            Some(&0o755),
            "{found:?}"
        );
        assert_eq!(
            found.get(&format!("bin/demo{exe}")),
            Some(&0o755),
            "{found:?}"
        );
    }

    /// A script plugin whose `[build]` makes one program per target.
    #[cfg(unix)]
    fn multi_target_plugin(root: &Path) {
        std::fs::create_dir_all(root.join("schema")).unwrap();
        std::fs::write(
            root.join("schema/in.json"),
            r#"{"fields":[{"key":"t","type":"STRING"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{"manifest_version":2,"id":"demo","name":"Demo","version":"1.2.3","type":"SINK","executable":"run","payload_schemas":{"in":"schema/in.json"}}"#,
        )
        .unwrap();
        // The Windows build's program is `run.exe`.
        std::fs::write(
            root.join("build.sh"),
            "#!/bin/sh\nset -e\nmkdir -p dist/$TRELLIS_TARGET_KEY\nname=run\n[ \"$TRELLIS_TARGET_KEY\" = win ] && name=run.exe\nprintf '#!/bin/sh\\necho %s\\n' \"$TRELLIS_TARGET_KEY\" > dist/$TRELLIS_TARGET_KEY/$name\nchmod +x dist/$TRELLIS_TARGET_KEY/$name\n",
        )
        .unwrap();
        std::fs::write(
            root.join("trellis.toml"),
            r#"[build]
command = ["sh", "build.sh"]
executable = "dist/none/run"

[[targets]]
key = "gnu"
executable = "dist/gnu/run"
requires = { os = "linux", arch = "x86_64", libc = { name = "glibc", min = "2.28" } }

[[targets]]
key = "musl"
triple = "x86_64-unknown-linux-musl"
executable = "dist/musl/run"

[[targets]]
key = "win"
triple = "x86_64-pc-windows-msvc"
executable = "dist/win/run.exe"
"#,
        )
        .unwrap();
    }

    fn entries(zip: &Path) -> BTreeMap<String, u32> {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(zip).unwrap()).unwrap();
        (0..archive.len())
            .map(|i| {
                let e = archive.by_index(i).unwrap();
                (
                    e.name().unwrap().to_string(),
                    e.unix_mode().unwrap() & 0o777,
                )
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn targets_are_built_into_one_package_and_merge_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        multi_target_plugin(root);
        let all = ["gnu", "musl", "win"].map(String::from).to_vec();
        let opts = |targets: &[String], out: &str| PackageOptions {
            targets: targets.to_vec(),
            out: Some(root.join(out)),
            ..PackageOptions::new(root)
        };
        let packaged = package(&opts(&all, "all")).unwrap();
        assert_eq!(packaged.path, root.join("all/demo-1.2.3-multi.zip"));
        assert_eq!(packaged.targets, all);
        let m = &packaged.manifest;
        assert_eq!(m.manifest_version, 3);
        assert!(m.platforms.is_none());
        let targets = m.targets.as_ref().unwrap();
        assert_eq!(targets[0].dir, "targets/gnu");
        assert_eq!(
            targets[0].requires.libc.as_ref().unwrap().min.as_deref(),
            Some("2.28")
        );
        assert_eq!(
            targets[1].requires.os.as_deref(),
            Some("linux"),
            "from the triple"
        );
        assert_eq!(targets[1].requires.arch.as_deref(), Some("x86_64"));
        assert_eq!(targets[2].executable.as_deref(), Some("run.exe"));
        assert_eq!(
            m.executable_path(&package::Fit::Target(2)),
            "targets/win/run.exe"
        );
        let names = entries(&packaged.path);
        assert_eq!(names["targets/gnu/run"], 0o755);
        assert_eq!(names["targets/win/run.exe"], 0o755);
        assert!(names.contains_key("schema/in.json"));
        assert!(
            !names.contains_key("run"),
            "no program at the root: {names:?}"
        );

        // One package per target (as separate machines would build them),
        // merged: the same package.
        let parts: Vec<PathBuf> = all
            .iter()
            .map(|k| package(&opts(std::slice::from_ref(k), k)).unwrap().path)
            .collect();
        assert_eq!(parts[0], root.join("gnu/demo-1.2.3-gnu.zip"));
        let merged = crate::merge::merge(&crate::merge::MergeOptions {
            packages: parts.clone(),
            order: vec![],
            out: Some(root.join("merged")),
        })
        .unwrap();
        assert_eq!(merged.targets, all);
        assert_eq!(
            std::fs::read(&merged.path).unwrap(),
            std::fs::read(&packaged.path).unwrap(),
            "merging gives the package one run would"
        );
        // Another order of preference.
        let reordered = crate::merge::merge(&crate::merge::MergeOptions {
            packages: parts.clone(),
            order: vec!["musl".into()],
            out: Some(root.join("reordered")),
        })
        .unwrap();
        assert_eq!(reordered.targets, ["musl", "gnu", "win"]);
    }

    #[cfg(unix)]
    #[test]
    fn packages_that_differ_beyond_targets_dont_merge() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        multi_target_plugin(root);
        let build = |key: &str, out: &str| {
            package(&PackageOptions {
                targets: vec![key.into()],
                out: Some(root.join(out)),
                ..PackageOptions::new(root)
            })
            .unwrap()
            .path
        };
        let gnu = build("gnu", "a");
        let gnu_again = build("gnu", "b");
        std::fs::write(
            root.join("schema/in.json"),
            r#"{"fields":[{"key":"u","type":"STRING"}]}"#,
        )
        .unwrap();
        let musl = build("musl", "c");
        let merge = |packages: Vec<PathBuf>| {
            crate::merge::merge(&crate::merge::MergeOptions {
                packages,
                order: vec![],
                out: Some(root.join("out")),
            })
        };
        let err = merge(vec![gnu.clone(), musl]).unwrap_err();
        assert!(
            err.contains("files outside the targets differ") && err.contains("schema/in.json"),
            "{err}"
        );
        // The same target twice, identical: fine.
        merge(vec![gnu.clone(), gnu_again]).unwrap();
        // A package without targets doesn't merge.
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("run.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            plain.path().join("manifest.json"),
            r#"{"manifest_version":1,"id":"demo","name":"Demo","version":"1.2.3","type":"SOURCE","executable":"run.sh","payload_schemas":{"out":"o.json"}}"#,
        )
        .unwrap();
        std::fs::write(plain.path().join("o.json"), r#"{"fields":[]}"#).unwrap();
        let plain = package(&PackageOptions::new(plain.path())).unwrap().path;
        assert!(
            merge(vec![gnu, plain])
                .unwrap_err()
                .contains("has no targets")
        );
    }

    /// A manifest naming its targets: their programs (built elsewhere) are
    /// packed as they are.
    #[cfg(unix)]
    #[test]
    fn prebuilt_targets_are_packed_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for t in ["amd64", "arm64"] {
            std::fs::create_dir_all(root.join(format!("bin/{t}"))).unwrap();
            std::fs::write(root.join(format!("bin/{t}/plugin")), "#!/bin/sh\n").unwrap();
        }
        std::fs::write(root.join("o.json"), r#"{"fields":[]}"#).unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{"manifest_version":3,"id":"go-demo","name":"Go","version":"0.1.0","type":"SOURCE","executable":"plugin","payload_schemas":{"out":"o.json"},
               "targets":[{"key":"amd64","dir":"bin/amd64","requires":{"arch":"x86_64"}},{"key":"arm64","dir":"bin/arm64","requires":{"arch":"aarch64"}}]}"#,
        )
        .unwrap();
        let packaged = package(&PackageOptions::new(root)).unwrap();
        assert_eq!(packaged.path, root.join("dist/go-demo-0.1.0.zip"));
        assert_eq!(packaged.targets, ["amd64", "arm64"]);
        let names = entries(&packaged.path);
        assert_eq!(names["bin/arm64/plugin"], 0o755);
        let err = package(&PackageOptions {
            target: Some("x86_64-unknown-linux-gnu".into()),
            ..PackageOptions::new(root)
        })
        .unwrap_err();
        assert!(err.contains("nothing to build"), "{err}");
    }

    /// Cargo builds each target for its triple (here the host's).
    #[test]
    fn rust_targets_are_built_by_cargo() {
        let host = {
            let out = Command::new("rustc").arg("-vV").output().unwrap();
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("host: ").map(str::to_string))
                .unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\nfast = []\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(root.join("o.json"), r#"{"fields":[]}"#).unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{"manifest_version":2,"id":"demo","name":"Demo","version":"0.1.0","type":"SOURCE","executable":"bin/demo","payload_schemas":{"out":"o.json"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("trellis.toml"),
            format!("[[targets]]\nkey = \"native\"\ntriple = \"{host}\"\nfeatures = [\"fast\"]\n"),
        )
        .unwrap();
        let packaged = package(&PackageOptions {
            targets: vec!["native".into()],
            release: false,
            out: Some(root.join("out")),
            target_dir: Some(root.join("target")),
            ..PackageOptions::new(root)
        })
        .unwrap();
        let t = &packaged.manifest.targets.as_ref().unwrap()[0];
        let platform = current_platform();
        let (os, arch) = platform.split_once('-').unwrap();
        assert_eq!(t.requires.os.as_deref(), Some(os));
        assert_eq!(t.requires.arch.as_deref(), Some(arch));
        let exe = packaged.manifest.executable_path(&package::Fit::Target(0));
        assert!(entries(&packaged.path).contains_key(&exe), "{exe}");
        // It runs here: the server would pick it.
        assert_eq!(
            packaged.manifest.fit(&package::detect()),
            Ok(package::Fit::Target(0))
        );
    }

    #[test]
    fn invalid_packages_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("run.sh"), "x").unwrap();
        std::fs::write(
            root.join("manifest.json"),
            r#"{"manifest_version":1,"id":"Bad Id","name":"x","version":"1.0.0","type":"SINK","executable":"run.sh","payload_schemas":{"in":"missing.json"}}"#,
        )
        .unwrap();
        let err = package(&PackageOptions::new(root)).unwrap_err();
        assert!(err.contains("missing.json"), "{err}");
        let partials: Vec<_> = std::fs::read_dir(root.join("dist")).unwrap().collect();
        assert!(partials.is_empty(), "nothing left behind");
    }
}
