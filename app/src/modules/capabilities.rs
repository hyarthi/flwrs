//! This server's capabilities: what its machine offers, as manifest version 3
//! targets' requirements name it. They come from, in order (what's known
//! first wins, a different value later is a clash):
//!
//! 1. the machine itself (`detect`: OS, architecture, libc, CPU features,
//!    cores);
//! 2. the config (`[capabilities]` labels, libraries, accelerators, devices;
//!    in cluster mode `[cluster] labels`);
//! 3. probes: the operator's (`[capabilities] probes_dir`), installed
//!    plugins' own (manifest `probes`), and probes uploaded through the API
//!    (`[capabilities] allow_probe_upload`; kept in the main database).
//!
//! Probes run at start, when plugins or uploaded probes change, every
//! `probe_every` (or a plugin probe's own interval), and on request. A
//! package's programs are the first target the result meets.

pub(crate) mod api;
pub(crate) mod config;

use crate::modules::rate_limit::RateLimit;
use chrono::Local;
use config::{CapabilitiesConfig, Settings};
use flwrs_plugin::package::{Capabilities, Fit, Manifest, NoFit, ProbeReport, Probed};
use parking_lot::Mutex as SyncMutex;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, watch};
use tokio_util::sync::CancellationToken;

/// What this server knows about its machine, and where each part came from.
#[derive(Serialize, Clone, Debug, utoipa::ToSchema)]
pub(crate) struct Report {
    /// The capabilities targets are matched against.
    #[schema(value_type = Object)]
    pub capabilities: Capabilities,
    /// Where each key beyond the machine's own came from
    /// (`libraries.gstreamer-1.0` → `probe plugin flwrs-cv-source: probes/gst.sh`).
    pub sources: BTreeMap<String, String>,
    /// Every probe's last run.
    pub probes: Vec<ProbeRun>,
    /// When the probes last ran (Unix milliseconds).
    pub probe_time: Option<i64>,
}

/// A probe's last run.
#[derive(Serialize, Clone, Debug, PartialEq, utoipa::ToSchema)]
pub(crate) struct ProbeRun {
    /// `config`, `plugin <id>` or `upload`.
    pub source: String,
    /// Its file (config), path in the package (plugin) or name (upload).
    pub name: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Keys it added.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    /// Keys it reported with another value than already known (ignored).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub clashes: Vec<String>,
    /// Sections this server doesn't know, kept as reported.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[schema(value_type = Object)]
    pub other: BTreeMap<String, serde_json::Value>,
    /// When it ran (Unix milliseconds).
    pub run_time: i64,
    pub duration_ms: u64,
}

static STATE: LazyLock<watch::Sender<Arc<Report>>> = LazyLock::new(|| {
    watch::Sender::new(Arc::new(Report {
        capabilities: flwrs_plugin::package::detect(),
        sources: BTreeMap::new(),
        probes: vec![],
        probe_time: None,
    }))
});

static PROBER: OnceLock<Prober> = OnceLock::new();

/// This machine's capabilities (before [`init`]: what it detects itself).
pub(crate) fn host() -> Capabilities {
    STATE.borrow().capabilities.clone()
}

/// The whole report.
pub(crate) fn report() -> Arc<Report> {
    STATE.borrow().clone()
}

/// Sees every change of the capabilities.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode pushes them to the cluster DB")
)]
pub(crate) fn subscribe() -> watch::Receiver<Arc<Report>> {
    STATE.subscribe()
}

/// Which of a package's programs this machine runs: its target's, or the
/// root's. Packages without targets were checked against `platforms` when
/// they were installed.
pub(crate) fn fit(manifest: &Manifest) -> Result<Fit, NoFit> {
    fit_on(manifest, &host())
}

/// Installed plugins whose programs this machine can't run (packages with
/// targets, none of which it meets): `<id> <version>: <why>`.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode's issue")
)]
pub(crate) async fn unrunnable_plugins() -> Vec<String> {
    let Ok(plugins) = crate::modules::plugin::service().list().await else {
        return vec![];
    };
    let caps = host();
    plugins
        .iter()
        .filter_map(|p| {
            let manifest = p.parsed_manifest()?;
            if manifest.is_remote_only() {
                return None;
            }
            fit_on(&manifest, &caps)
                .err()
                .map(|no| format!("{} {}: {no}", p.id, p.version))
        })
        .collect()
}

pub(crate) fn fit_on(manifest: &Manifest, caps: &Capabilities) -> Result<Fit, NoFit> {
    if manifest.targets.is_none() {
        return Ok(Fit::Anywhere);
    }
    manifest.fit(caps)
}

/// The settings, checked: a problem stops the start.
pub(crate) fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(|| match CapabilitiesConfig::read().resolve() {
        Ok(s) => s,
        Err(errors) => {
            for e in &errors {
                log::error!("{e}");
            }
            std::process::exit(1);
        }
    })
}

/// Reads `[capabilities]` and runs the probes once. Called at start-up after
/// the plugin registry (its plugins' probes run too), before scenes start.
pub(crate) async fn init(plugins_dir: &Path) {
    let prober = PROBER.get_or_init(|| Prober::new(settings().clone(), plugins_dir));
    prober.refresh(false).await;
    let report = report();
    let failed = report.probes.iter().filter(|p| !p.ok).count();
    let libc = report
        .capabilities
        .libc
        .as_ref()
        .map(|l| format!(" ({} {})", l.name, l.version.as_deref().unwrap_or("?")))
        .unwrap_or_default();
    let failed = match failed {
        0 => String::new(),
        n => format!(", {n} failed"),
    };
    log::info!(
        "Capabilities: {}{libc}, {} probe(s){failed}",
        report.capabilities.platform(),
        report.probes.len(),
    );
}

/// Runs the probes again now (all of them), and answers the new report.
pub(crate) async fn probe_now() -> Arc<Report> {
    if let Some(p) = PROBER.get() {
        p.refresh(true).await;
    }
    report()
}

/// Uploaded probes changed: run what's new.
pub(crate) fn uploads_changed() {
    if let Some(p) = PROBER.get() {
        p.wake.notify_one();
    }
}

/// What the config declares changed (cluster mode's labels): the report is
/// made again.
#[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "cluster labels"))]
pub(crate) fn declarations_changed() {
    uploads_changed();
}

/// Runs a package's own probes (from where it's unpacked) on top of this
/// machine's capabilities: what an install checks the package's targets
/// against. Problems are warnings: a probe that fails adds nothing.
pub(crate) async fn with_package_probes(
    manifest: &Manifest,
    package_dir: &Path,
) -> (Capabilities, Vec<String>) {
    let mut caps = host();
    let mut warnings = vec![];
    let (timeout, work) = match PROBER.get() {
        Some(p) => (p.settings.probe_timeout, p.work_dir()),
        None => (
            flwrs_plugin::package::capabilities::DEFAULT_PROBE_TIMEOUT,
            std::env::temp_dir().join("flwrs-probes"),
        ),
    };
    let applicable: Vec<_> = manifest
        .probes
        .iter()
        .filter(|d| d.applies_to(&caps))
        .collect();
    for decl in applicable {
        let path = package_dir.join(&decl.executable);
        match run_blocking(path, work.clone(), timeout).await {
            Ok(report) => {
                let applied = caps.apply(&report.capabilities);
                warnings.extend(
                    applied
                        .clashes
                        .into_iter()
                        .map(|c| format!("probe {}: {c}", decl.executable)),
                );
            }
            Err(e) => warnings.push(format!("probe {}: {e}", decl.executable)),
        }
    }
    (caps, warnings)
}

/// The registry service that re-runs probes when they're due or plugins
/// change.
pub(crate) fn service() -> &'static dyn flwrs_core::registry::Service {
    static SERVICE: Service = Service;
    &SERVICE
}

struct Service;

#[async_trait::async_trait]
impl flwrs_core::registry::Service for Service {
    fn id(&self) -> String {
        "capabilities".into()
    }

    async fn start(
        &self,
        shutdown: CancellationToken,
    ) -> Result<(), flwrs_core::registry::RegistryError> {
        let Some(prober) = PROBER.get() else {
            return Ok(());
        };
        let mut plugins = crate::modules::plugin::service().changes();
        loop {
            let due = prober.next_due();
            tokio::select! {
                _ = shutdown.cancelled() => break,
                changed = plugins.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    prober.refresh(false).await;
                }
                _ = prober.wake.notified() => prober.refresh(false).await,
                _ = sleep_until(due) => prober.refresh(false).await,
            }
        }
        Ok(())
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// A probe to run.
#[derive(Clone, Debug)]
struct Planned {
    /// Unique: `config:<file>`, `plugin:<id>:<path>`, `upload:<name>`.
    key: String,
    source: String,
    name: String,
    path: PathBuf,
    /// Its own interval (a plugin's), else `probe_every`.
    every: Option<Duration>,
    /// What it is now: a change runs it again (file size and time, the
    /// plugin's folder, the upload's hash).
    version: String,
}

/// A probe's last outcome.
struct Cached {
    version: String,
    ran: Instant,
    run: ProbeRun,
    probed: Option<Probed>,
}

struct Prober {
    settings: Settings,
    /// Uploaded probes' database (None: the main one).
    db: Option<&'static dyn crate::storage::MainStore>,
    /// Whether installed plugins' probes run (off in tests).
    plugins: bool,
    /// Where uploaded probes are written to run, and probes' working folders.
    dir: PathBuf,
    cache: Mutex<HashMap<String, Cached>>,
    /// When each probe is due next (for the service's sleep).
    due: SyncMutex<Option<Instant>>,
    wake: Notify,
    warn: SyncMutex<RateLimit>,
}

impl Prober {
    fn new(settings: Settings, plugins_dir: &Path) -> Self {
        Self {
            settings,
            db: None,
            plugins: true,
            dir: plugins_dir.join(".probes"),
            cache: Mutex::new(HashMap::new()),
            due: SyncMutex::new(None),
            wake: Notify::new(),
            warn: SyncMutex::new(RateLimit::new(Duration::from_secs(3600))),
        }
    }

    fn next_due(&self) -> Option<Instant> {
        *self.due.lock()
    }

    /// Runs the probes that are new, changed or due (`all`: every one), then
    /// rebuilds the capabilities and publishes them.
    async fn refresh(&self, all: bool) {
        let report = self.probe(all).await;
        STATE.send_if_modified(|old| {
            let changed = old.capabilities != report.capabilities
                || old
                    .probes
                    .iter()
                    .map(|r| (&r.name, r.ok, &r.error))
                    .ne(report.probes.iter().map(|r| (&r.name, r.ok, &r.error)));
            *old = Arc::new(report);
            changed
        });
    }

    async fn probe(&self, all: bool) -> Report {
        let mut cache = self.cache.lock().await;
        let planned = self.plan().await;
        let now = Instant::now();
        let base = detect_and_declare(&self.settings);
        let mut machine = base.0.clone();
        for p in &planned {
            let stale = cache.get(&p.key).is_none_or(|c| {
                all || c.version != p.version || p.every.is_some_and(|every| now >= c.ran + every)
            });
            if !stale {
                continue;
            }
            let started = Instant::now();
            let result =
                run_blocking(p.path.clone(), self.work_dir(), self.settings.probe_timeout).await;
            let mut run = ProbeRun {
                source: p.source.clone(),
                name: p.name.clone(),
                ok: result.is_ok(),
                error: None,
                warnings: vec![],
                added: vec![],
                clashes: vec![],
                other: BTreeMap::new(),
                run_time: Local::now().timestamp_millis(),
                duration_ms: started.elapsed().as_millis() as u64,
            };
            let probed = match result {
                Ok(report) => {
                    run.warnings = report.warnings;
                    run.other = report.capabilities.other.clone();
                    Some(report.capabilities)
                }
                Err(e) => {
                    if self.warn.lock().allow() {
                        log::warn!("Capabilities: probe {} ({}): {e}", p.name, p.source);
                    }
                    run.error = Some(e);
                    None
                }
            };
            cache.insert(
                p.key.clone(),
                Cached {
                    version: p.version.clone(),
                    ran: Instant::now(),
                    run,
                    probed,
                },
            );
        }
        cache.retain(|key, _| planned.iter().any(|p| p.key == *key));
        // Rebuilt from the machine and config each time: what a probe no
        // longer reports (an unplugged camera) goes.
        let mut sources = base.1;
        let mut runs = vec![];
        for p in &planned {
            let Some(c) = cache.get_mut(&p.key) else {
                continue;
            };
            if let Some(probed) = &c.probed {
                let applied = machine.apply(probed);
                for key in &applied.added {
                    sources.insert(key.clone(), format!("probe {}: {}", p.source, p.name));
                }
                c.run.added = applied.added;
                c.run.clashes = applied.clashes;
            }
            runs.push(c.run.clone());
        }
        *self.due.lock() = planned
            .iter()
            .filter_map(|p| {
                let every = p.every.or(self.settings.probe_every)?;
                cache.get(&p.key).map(|c| c.ran + every)
            })
            .min();
        Report {
            capabilities: machine,
            sources,
            probes: runs,
            probe_time: Some(Local::now().timestamp_millis()),
        }
    }

    fn work_dir(&self) -> PathBuf {
        self.dir.join("work")
    }

    /// Every probe there is now, in the order they apply.
    async fn plan(&self) -> Vec<Planned> {
        let os = std::env::consts::OS;
        let mut planned = vec![];
        // 1. The operator's.
        if let Some(dir) = &self.settings.probes_dir {
            match std::fs::read_dir(dir) {
                Ok(entries) => {
                    let mut files: Vec<_> = entries
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                        .map(|e| e.path())
                        .collect();
                    files.sort();
                    for path in files {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if name.starts_with('.') || !for_this_os(&name, os) {
                            continue;
                        }
                        let version = std::fs::metadata(&path)
                            .map(|m| format!("{}:{:?}", m.len(), m.modified().ok()))
                            .unwrap_or_default();
                        planned.push(Planned {
                            key: format!("config:{name}"),
                            source: "config".into(),
                            name,
                            path,
                            every: None,
                            version,
                        });
                    }
                }
                Err(e) => {
                    if self.warn.lock().allow() {
                        log::warn!(
                            "Capabilities: [capabilities] probes_dir {}: {e}",
                            dir.display()
                        );
                    }
                }
            }
        }
        // 2. Installed plugins' own.
        let machine = flwrs_plugin::package::detect();
        let plugins = match self.plugins {
            true => crate::modules::plugin::service().list().await.ok(),
            false => None,
        };
        if let Some(plugins) = plugins {
            for plugin in plugins {
                let Some(manifest) = plugin.parsed_manifest() else {
                    continue;
                };
                if manifest.probes.iter().any(|d| d.applies_to(&machine))
                    && let Err(e) = crate::modules::shared_packages::ensure_plugin(
                        &plugin,
                        crate::modules::shared_packages::Scope::Probes,
                    )
                    .await
                {
                    // Not pinned: probes are small, and fetched again if
                    // the cache drops them.
                    if self.warn.lock().allow() {
                        log::warn!("Capabilities: couldn't fetch the probes of {e}");
                    }
                    continue;
                }
                for decl in manifest.probes.iter().filter(|d| d.applies_to(&machine)) {
                    planned.push(Planned {
                        key: format!("plugin:{}:{}", plugin.id, decl.executable),
                        source: format!("plugin {}", plugin.id),
                        name: decl.executable.clone(),
                        path: plugin.dir().join(&decl.executable),
                        every: decl.interval_s.map(Duration::from_secs),
                        version: plugin.install_path.clone(),
                    });
                }
            }
        }
        // 3. Uploaded.
        match self.uploads(&machine).await {
            Ok(uploads) => planned.extend(uploads),
            Err(e) => {
                if self.warn.lock().allow() {
                    log::warn!("Capabilities: uploaded probes: {e}");
                }
            }
        }
        planned
    }

    /// Uploaded probes for this machine, written out to run.
    async fn uploads(&self, machine: &Capabilities) -> Result<Vec<Planned>, String> {
        let db = match self.db {
            Some(db) => db,
            None => crate::db::main_db().await,
        };
        let mut conn = db.conn().await.map_err(|e| e.to_string())?;
        let rows = conn.list_probes().await.map_err(|e| e.to_string())?;
        let dir = self.dir.join("uploads");
        let mut planned = vec![];
        for row in rows {
            if row.os.as_ref().is_some_and(|os| *os != machine.os)
                || row.arch.as_ref().is_some_and(|a| *a != machine.arch)
            {
                continue;
            }
            let path = dir.join(format!(
                "{}_{}{}",
                stem(&row.name),
                row.sha256,
                ext(&row.name)
            ));
            if !path.is_file() {
                let (_, content) = conn.get_probe(&row.name).await.map_err(|e| e.to_string())?;
                write_program(&path, &content).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            planned.push(Planned {
                key: format!("upload:{}", row.name),
                source: "upload".into(),
                name: row.name,
                path,
                every: None,
                version: row.sha256,
            });
        }
        // Files of probes that are gone or replaced.
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if !planned.iter().any(|p| p.path == entry.path()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(planned)
    }
}

/// The machine's own findings and the config's declarations, with the
/// declared keys' sources.
fn detect_and_declare(settings: &Settings) -> (Capabilities, BTreeMap<String, String>) {
    let mut caps = flwrs_plugin::package::detect();
    let mut sources = BTreeMap::new();
    #[cfg_attr(not(feature = "cluster"), allow(unused_mut, reason = "cluster labels"))]
    let mut declared = settings.declared.clone();
    #[cfg(feature = "cluster")]
    if let Some(rt) = crate::modules::cluster::runtime() {
        let labels = rt
            .settings()
            .merged_labels(&crate::modules::cluster::file_labels());
        for (k, v) in &labels {
            declared
                .labels
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }
    for key in caps.apply(&declared).added {
        sources.insert(key, "config".into());
    }
    (caps, sources)
}

/// Whether a probe file is for this OS, by its extension.
fn for_this_os(name: &str, os: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".ps1") {
        os == "windows"
    } else if lower.ends_with(".sh") {
        os != "windows"
    } else {
        true
    }
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

fn ext(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| format!(".{e}"))
        .unwrap_or_default()
}

/// Writes an uploaded probe where it can run (executable on Unixes).
fn write_program(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let partial = path.with_extension("partial");
    std::fs::write(&partial, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&partial, path)
}

/// Runs a probe on a blocking thread, in a fresh folder under `work`.
async fn run_blocking(
    path: PathBuf,
    work: PathBuf,
    timeout: Duration,
) -> Result<ProbeReport, String> {
    tokio::task::spawn_blocking(move || {
        let dir = work.join(ulid::Ulid::generate().to_string());
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let result = flwrs_plugin::package::run_probe(&path, &dir, timeout);
        let _ = std::fs::remove_dir_all(&dir);
        result
    })
    .await
    .map_err(|e| format!("probe task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_files_by_os() {
        assert!(for_this_os("gst.sh", "linux"));
        assert!(!for_this_os("gst.sh", "windows"));
        assert!(for_this_os("gpu.ps1", "windows"));
        assert!(!for_this_os("gpu.ps1", "macos"));
        assert!(for_this_os("probe", "macos"));
        assert_eq!(stem("a.b.sh"), "a.b");
        assert_eq!(ext("a.b.sh"), ".sh");
        assert_eq!(ext("probe"), "");
    }

    /// A probe script printing `json`.
    #[cfg(unix)]
    fn script(json: &str) -> String {
        format!("#!/bin/sh\ncat <<'EOF'\n{json}\nEOF\n")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probes_from_the_folder_and_uploads_add_up() {
        use crate::storage::NewProbe;
        let dir = tempfile::tempdir().unwrap();
        let probes = dir.path().join("probes");
        std::fs::create_dir(&probes).unwrap();
        std::fs::write(
            probes.join("gst.sh"),
            script(r#"{"version": 1, "capabilities": {"libraries": {"gstreamer-1.0": "1.22.0"}}}"#),
        )
        .unwrap();
        std::fs::write(probes.join("broken.sh"), "#!/bin/sh\necho nope\n").unwrap();
        std::fs::write(probes.join("win.ps1"), "Write-Output '{}'").unwrap();
        let (db, _db) = crate::db::test_db(&dir.path().join("main.db")).await;
        let mut config = CapabilitiesConfig {
            probes_dir: Some(probes.clone()),
            ..CapabilitiesConfig::default()
        };
        config.labels.insert("rack".into(), "r1".into());
        let mut prober = Prober::new(config.resolve().unwrap(), dir.path());
        prober.db = Some(db);
        prober.plugins = false;

        let report = prober.probe(false).await;
        let caps = &report.capabilities;
        assert_eq!(caps.libraries["gstreamer-1.0"], "1.22.0");
        assert_eq!(
            report.sources["libraries.gstreamer-1.0"],
            "probe config: gst.sh"
        );
        assert_eq!(report.sources["labels.rack"], "config");
        let names: Vec<_> = report
            .probes
            .iter()
            .map(|p| (p.name.as_str(), p.ok))
            .collect();
        assert_eq!(
            names,
            [("broken.sh", false), ("gst.sh", true)],
            "the .ps1 is Windows'"
        );

        // An upload for this machine, one for another, and a label that
        // clashes with the config's.
        let up = script(
            r#"{"version": 1, "capabilities": {"devices": [{"class": "camera", "name": "/dev/video0"}], "labels": {"rack": "r2"}}}"#,
        );
        let mut conn = db.conn().await.unwrap();
        for (name, os) in [("cam.sh", None), ("other.sh", Some("plan9"))] {
            conn.put_probe(&NewProbe {
                name,
                os,
                arch: None,
                content: up.as_bytes(),
                sha256: &sha256::digest(up.as_bytes()),
            })
            .await
            .unwrap();
        }
        drop(conn);
        let report = prober.probe(false).await;
        assert_eq!(report.capabilities.devices.len(), 1);
        assert_eq!(report.capabilities.labels["rack"], "r1", "known values win");
        let cam = report.probes.iter().find(|p| p.name == "cam.sh").unwrap();
        assert_eq!(cam.source, "upload");
        assert_eq!(cam.clashes.len(), 1, "{cam:?}");
        assert!(!report.probes.iter().any(|p| p.name == "other.sh"));

        // Deleted: its device goes, and so does its file.
        let mut conn = db.conn().await.unwrap();
        conn.delete_probe("cam.sh").await.unwrap();
        drop(conn);
        let report = prober.probe(false).await;
        assert!(report.capabilities.devices.is_empty());
        let left = std::fs::read_dir(dir.path().join(".probes/uploads"))
            .unwrap()
            .count();
        assert_eq!(left, 0);
    }

    /// A package's own probe decides its target at install.
    #[cfg(unix)]
    #[tokio::test]
    async fn package_probes_pick_the_target() {
        let manifest: Manifest = serde_json::from_value(serde_json::json!({
            "manifest_version": 3,
            "id": "p",
            "name": "p",
            "version": "1.0.0",
            "type": "SINK",
            "executable": "bin/p",
            "targets": [
                {"key": "cuda", "dir": "targets/cuda", "requires": {"accelerators": {"cuda": "12"}}},
                {"key": "cpu", "dir": "targets/cpu", "requires": {}}
            ],
            "probes": [{"executable": "probes/cuda.sh"}]
        }))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("probes")).unwrap();
        let probe = dir.path().join("probes/cuda.sh");
        std::fs::write(
            &probe,
            script(r#"{"version": 1, "capabilities": {"accelerators": {"cuda": "12.4"}}}"#),
        )
        .unwrap();
        let (caps, warnings) = with_package_probes(&manifest, dir.path()).await;
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            manifest.executable_path(&fit_on(&manifest, &caps).unwrap()),
            "targets/cuda/bin/p"
        );

        std::fs::write(&probe, "#!/bin/sh\nexit 3\n").unwrap();
        let (caps, warnings) = with_package_probes(&manifest, dir.path()).await;
        assert_eq!(warnings.len(), 1, "a failed probe is a warning");
        assert_eq!(
            manifest.executable_path(&fit_on(&manifest, &caps).unwrap()),
            "targets/cpu/bin/p"
        );
    }

    #[test]
    fn declared_capabilities_are_sourced() {
        let mut config = CapabilitiesConfig::default();
        config.labels.insert("rack".into(), "r1".into());
        config
            .libraries
            .insert("gstreamer-1.0".into(), "1.22".into());
        let (caps, sources) = detect_and_declare(&config.resolve().unwrap());
        assert_eq!(caps.labels["rack"], "r1");
        assert_eq!(sources["libraries.gstreamer-1.0"], "config");
    }
}
