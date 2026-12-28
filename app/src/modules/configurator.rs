//! Plugins' configurators (manifest `configurator`, see `docs/plugin-spec.md`
//! and `flwrs_plugin::package::configure`): programs in a package that set
//! some of a local node's launch args from its other settings. The scene
//! service runs them when a node's settings or a named upload change (and on
//! `POST …/configure`), the plugin registry on upgrade. Remote nodes never
//! run one: their configured fields are set by the user.

use crate::modules::plugin::service::Plugin;
use crate::modules::scene::placement::Selector;
use crate::modules::scene::service::{Store, stored_name};
use crate::storage::{Ops, StoreError};
use flwrs_plugin::package::configure::{
    self, Configured, Invocation, PreflightProblem, PreflightReport,
};
use flwrs_plugin::package::{Capabilities, LaunchSpec, Manifest};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) use configure::Limits;

/// Where uploads live, and the limits of a run.
#[derive(Clone, Debug)]
pub(crate) struct Env {
    /// `[director] files_dir`.
    pub files_dir: PathBuf,
    /// `[plugins] configure_timeout_ms` / `configure_max_response_bytes`;
    /// files at most `[scenes] max_upload_bytes`.
    pub limits: Limits,
}

/// A package's parts a configurator run needs.
#[derive(Clone, Debug)]
pub(crate) struct PackageRef {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub launch_args_schema: Option<String>,
    /// The registered plugin it comes from (`None`: an unpacked upload),
    /// whose package may need fetching first.
    pub registered: Option<Registered>,
}

/// What fetching a registered package takes.
#[derive(Clone, Debug)]
pub(crate) struct Registered {
    pub plugin_id: String,
    pub install_path: String,
    pub archive_sha256: String,
}

impl PackageRef {
    pub(crate) fn of(plugin: &Plugin) -> Option<Self> {
        Some(Self {
            dir: plugin.dir(),
            manifest: plugin.parsed_manifest()?,
            launch_args_schema: plugin.launch_args_schema.clone(),
            registered: Some(Registered {
                plugin_id: plugin.id.clone(),
                install_path: plugin.install_path.clone(),
                archive_sha256: plugin.archive_sha256.clone(),
            }),
        })
    }

    /// Its files here (fetched from a cluster's shared store if need be),
    /// kept while the pin lives.
    pub(crate) async fn ensure(&self) -> Result<crate::modules::shared_packages::Pin, String> {
        let Some(r) = &self.registered else {
            return Ok(crate::modules::shared_packages::Pin::none());
        };
        crate::modules::shared_packages::ensure(
            &r.install_path,
            &r.plugin_id,
            &r.archive_sha256,
            &self.manifest,
            crate::modules::shared_packages::Scope::Run,
        )
        .await
    }

    pub(crate) fn has_configurator(&self) -> bool {
        self.manifest.configurator.is_some()
    }
}

/// A node's uploads: name → stored file.
pub(crate) async fn uploads(
    conn: &mut (impl Ops + ?Sized),
    store: Store,
    files_dir: &Path,
    node_id: &str,
) -> Result<HashMap<String, PathBuf>, StoreError> {
    let rows = conn.upload_hashes(store, node_id).await?;
    local_files(files_dir, rows).await
}

/// Uploads (name, SHA-256) as files here, fetched where they're missing: name
/// → stored file.
pub(crate) async fn local_files(
    files_dir: &Path,
    rows: Vec<(String, String)>,
) -> Result<HashMap<String, PathBuf>, StoreError> {
    let mut out = HashMap::new();
    for (name, sha) in rows {
        let path = crate::modules::shared_files::ensure(files_dir, &name, &sha)
            .await
            .map_err(StoreError::Unavailable)?;
        out.insert(name, path);
    }
    Ok(out)
}

/// Which machines a configurator declaring `machines` is told of.
#[derive(Clone, Copy)]
enum Machines<'a> {
    /// This one (a pre-flight check's).
    Here,
    /// Where the node may run: this server; in cluster mode, the live
    /// instances its plugin can run on and its scene's required label
    /// selectors allow.
    Candidates(&'a [Selector]),
}

/// The machines `manifest`'s configurator is told of (none, and nothing
/// worked out, when it doesn't declare `machines`).
fn machines(manifest: &Manifest, which: Machines) -> Vec<configure::Machine> {
    if !manifest.configurator.as_ref().is_some_and(|c| c.machines) {
        return vec![];
    }
    let here = crate::modules::cluster::instance_id();
    if let Machines::Candidates(selectors) = which
        && let Some(placement) = crate::modules::cluster::placement()
        && !placement.members.is_empty()
    {
        return candidates(manifest, selectors, placement.members, here);
    }
    vec![configure::Machine::new(
        here.map(str::to_string),
        true,
        crate::modules::capabilities::host(),
    )]
}

/// The `members` a node of the plugin could run on, those alike told once.
fn candidates(
    manifest: &Manifest,
    selectors: &[Selector],
    members: Vec<(String, Capabilities)>,
    here: Option<&str>,
) -> Vec<configure::Machine> {
    configure::Machine::merged(
        members
            .into_iter()
            .filter(|(_, caps)| {
                crate::modules::capabilities::fit_on(manifest, caps).is_ok()
                    && selectors.iter().all(|s| !s.required || s.matches(caps))
            })
            .map(|(id, caps)| {
                let is_here = here == Some(id.as_str());
                configure::Machine::new(Some(id), is_here, caps)
            }),
    )
}

/// Builds the invocation (the plugin's rules) and calls `f` with it.
fn with_invocation<T>(
    machines: &[configure::Machine],
    package: &PackageRef,
    launch_args: &Value,
    node_id: &str,
    uploads: &HashMap<String, PathBuf>,
    limits: &Limits,
    f: impl FnOnce(&Invocation) -> Result<T, Vec<String>>,
) -> Result<T, Vec<String>> {
    let schema: Option<Value> = match &package.launch_args_schema {
        Some(text) => {
            Some(serde_json::from_str(text).map_err(|e| vec![format!("launch_args_schema: {e}")])?)
        }
        None => None,
    };
    let validator = match &schema {
        Some(s) => Some(
            jsonschema::validator_for(s).map_err(|e| vec![format!("launch_args_schema: {e}")])?,
        ),
        None => None,
    };
    let (spec, _) = LaunchSpec::new(&package.manifest, schema.as_ref());
    let lookup = |name: &str| uploads.get(name).cloned();
    let fit = crate::modules::capabilities::fit(&package.manifest)
        .map_err(|no| vec![format!("this server can't run the plugin: {no}")])?;
    f(&Invocation {
        package_dir: &package.dir,
        fit,
        executable: None,
        manifest: &package.manifest,
        spec: &spec,
        schema: validator.as_ref(),
        launch_args,
        uploads: &lookup,
        node_id,
        limits,
        machines,
    })
}

/// Runs the package's describe mode on a node's uploads (on a blocking
/// thread). `Ok(None)`: the plugin doesn't declare it.
pub(crate) async fn describe(
    package: &PackageRef,
    launch_args: &Value,
    node_id: &str,
    uploads: HashMap<String, PathBuf>,
    limits: &Limits,
    selectors: &[Selector],
) -> Result<Option<serde_json::Map<String, Value>>, Vec<String>> {
    let _pin = package.ensure().await.map_err(|e| vec![e])?;
    let machines = machines(&package.manifest, Machines::Candidates(selectors));
    let (package, launch_args, node_id, limits) = (
        package.clone(),
        launch_args.clone(),
        node_id.to_string(),
        limits.clone(),
    );
    tokio::task::spawn_blocking(move || {
        with_invocation(
            &machines,
            &package,
            &launch_args,
            &node_id,
            &uploads,
            &limits,
            configure::describe,
        )
    })
    .await
    .map_err(|e| vec![format!("the describe run's thread failed: {e}")])?
}

/// Runs the package's configurator for a node (on a blocking thread).
/// `selectors`: its scene's (`placement::selectors`), for the machines a
/// configurator asking for them is told of.
pub(crate) async fn run(
    package: &PackageRef,
    launch_args: &Value,
    node_id: &str,
    uploads: HashMap<String, PathBuf>,
    limits: &Limits,
    selectors: &[Selector],
) -> Result<Configured, Vec<String>> {
    let _pin = package.ensure().await.map_err(|e| vec![e])?;
    let machines = machines(&package.manifest, Machines::Candidates(selectors));
    let (package, launch_args, node_id, limits) = (
        package.clone(),
        launch_args.clone(),
        node_id.to_string(),
        limits.clone(),
    );
    tokio::task::spawn_blocking(move || {
        with_invocation(
            &machines,
            &package,
            &launch_args,
            &node_id,
            &uploads,
            &limits,
            configure::configure,
        )
    })
    .await
    .map_err(|e| vec![format!("the configurator's thread failed: {e}")])?
}

/// How many pre-flight programs one call runs at a time.
const MAX_PREFLIGHT_PARALLEL: usize = 32;

/// One local node's pre-flight check, ready to run.
#[derive(Clone, Debug)]
pub(crate) struct PreflightTarget {
    pub node_id: String,
    pub package: PackageRef,
    pub launch_args: Value,
    pub uploads: HashMap<String, PathBuf>,
    pub plugin_id: String,
    /// Running nodes of the same plugin and scene that this change stops.
    pub releasing: Vec<configure::ReleasingNode>,
}

/// The nodes of `snapshot` that get a pre-flight check: local ones whose
/// plugin declares it, all or only those in `only`.
pub(crate) fn preflight_targets(
    snapshot: &crate::modules::scene::service::SceneSnapshot,
    files_dir: &Path,
    only: Option<&std::collections::HashSet<String>>,
) -> Vec<PreflightTarget> {
    snapshot
        .nodes
        .iter()
        .filter(|n| n.config.launch == crate::modules::node_config::LaunchMode::Local)
        .filter(|n| only.is_none_or(|ids| ids.contains(&n.id)))
        .filter_map(|n| {
            let package = PackageRef::of(snapshot.plugins.get(&n.plugin_id)?)?;
            configure::has_preflight(&package.manifest).then(|| PreflightTarget {
                node_id: n.id.clone(),
                plugin_id: n.plugin_id.clone(),
                releasing: vec![],
                package,
                launch_args: n.config.launch_args.clone(),
                uploads: n
                    .uploads
                    .iter()
                    .map(|u| {
                        (
                            u.name.clone(),
                            files_dir.join(stored_name(&u.name, &u.sha256)),
                        )
                    })
                    .collect(),
            })
        })
        .collect()
}

/// Runs the targets' checks in parallel, each on a blocking thread and under
/// `limits`. Returns `(node id, report)` in the targets' order. `cancel` kills
/// the running programs; what's cut short then reports a retryable problem.
pub(crate) async fn run_preflight(
    targets: &[PreflightTarget],
    limits: &Limits,
    cancel: &tokio_util::sync::CancellationToken,
) -> Vec<(String, PreflightReport)> {
    let flag = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (flag, cancel) = (flag.clone(), cancel.clone());
        tokio::spawn(async move {
            cancel.cancelled().await;
            flag.store(true, Ordering::Relaxed);
        })
    };
    let permits = Arc::new(tokio::sync::Semaphore::new(MAX_PREFLIGHT_PARALLEL));
    let mut tasks = tokio::task::JoinSet::new();
    for (index, target) in targets.iter().cloned().enumerate() {
        let (flag, limits, permits) = (flag.clone(), limits.clone(), permits.clone());
        tasks.spawn(async move {
            let node_id = target.node_id.clone();
            let _permit = permits.acquire_owned().await;
            // Fetching may fail for a while (the store unreachable).
            let _pin = match target.package.ensure().await {
                Ok(pin) => pin,
                Err(message) => {
                    let report = PreflightReport {
                        problems: vec![PreflightProblem {
                            message,
                            retryable: true,
                        }],
                        warnings: vec![],
                    };
                    return (index, node_id, report);
                }
            };
            let ran = tokio::task::spawn_blocking(move || {
                with_invocation(
                    &machines(&target.package.manifest, Machines::Here),
                    &target.package,
                    &target.launch_args,
                    &target.node_id,
                    &target.uploads,
                    &limits,
                    |inv| Ok(configure::preflight_with(inv, &target.releasing, &flag)),
                )
            })
            .await;
            let report = match ran {
                Ok(Ok(report)) => report,
                Ok(Err(errors)) => PreflightReport {
                    problems: errors
                        .into_iter()
                        .map(|message| PreflightProblem {
                            message,
                            retryable: false,
                        })
                        .collect(),
                    warnings: vec![],
                },
                Err(e) => PreflightReport {
                    problems: vec![PreflightProblem {
                        message: format!("the pre-flight check's thread failed: {e}"),
                        retryable: false,
                    }],
                    warnings: vec![],
                },
            };
            (index, node_id, report)
        });
    }
    let mut done = tasks.join_all().await;
    watcher.abort();
    done.sort_by_key(|(index, ..)| *index);
    done.into_iter()
        .map(|(_, id, report)| (id, report))
        .collect()
}

/// Whether `url` is within one of the `allowed` prefixes: the same, or
/// below it at a `/` or `?` boundary (so `https://a.com` doesn't allow
/// `https://a.com.evil.net`).
pub(crate) fn url_allowed(allowed: &[String], url: &str) -> bool {
    allowed
        .iter()
        .any(|prefix| match url.strip_prefix(prefix.as_str()) {
            Some("") => true,
            Some(rest) => prefix.ends_with('/') || rest.starts_with(['/', '?']),
            None => false,
        })
}

/// A remote node's configurator endpoint (`docs/plugin-spec.md` §4.1): the
/// request POSTed as JSON, the answer checked like a local one's; returned
/// files downloaded with the same client. Every URL must be within
/// `allowed` (`[plugins] remote_configurator_urls`).
#[cfg(feature = "remote")]
pub(crate) async fn run_remote(
    package: &PackageRef,
    remote: &crate::modules::node_config::RemoteConfigurator,
    launch_args: &Value,
    node_id: &str,
    uploads: HashMap<String, PathBuf>,
    limits: &Limits,
    allowed: &[String],
) -> Result<Configured, Vec<String>> {
    use crate::modules::node_config::ConfiguratorAuth;
    if !url_allowed(allowed, &remote.url) {
        return Err(vec![format!(
            "{} isn't within [plugins] remote_configurator_urls (empty: remote configurators are off)",
            remote.url
        )]);
    }
    let client = remote_client(remote, &uploads, limits).map_err(|e| vec![e])?;
    let authorize = {
        let auth = remote.auth.clone();
        move |request: reqwest::RequestBuilder| match &auth {
            Some(ConfiguratorAuth::Basic { username, password }) => {
                request.basic_auth(username, password.as_deref())
            }
            Some(ConfiguratorAuth::Bearer { token }) => {
                request.bearer_auth(token.as_deref().unwrap_or_default())
            }
            _ => request,
        }
    };
    let (pkg, args, id, lim, ups, send) = (
        package.clone(),
        launch_args.clone(),
        node_id.to_string(),
        limits.clone(),
        uploads.clone(),
        remote.send_secrets,
    );
    let request = tokio::task::spawn_blocking(move || {
        with_invocation(&[], &pkg, &args, &id, &ups, &lim, |inv| {
            configure::remote_request(inv, send)
        })
    })
    .await
    .map_err(|e| vec![e.to_string()])??;
    let body = serde_json::to_vec(&request).expect("a request serializes");
    let answer = authorize(
        client
            .post(&remote.url)
            .header("content-type", "application/json")
            .body(body),
    )
    .send()
    .await
    .map_err(|e| vec![format!("{}: {e}", remote.url)])?;
    let status = answer.status();
    let body = read_limited(answer, limits.max_response_bytes)
        .await
        .map_err(|e| vec![format!("{}: {e}", remote.url)])?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&body);
        return Err(vec![format!(
            "{} answered {status}: {}",
            remote.url,
            text.chars().take(500).collect::<String>()
        )]);
    }
    let response: configure::RemoteResponse = serde_json::from_slice(&body).map_err(|e| {
        vec![format!(
            "{}: the answer isn't a configurator response: {e}",
            remote.url
        )]
    })?;
    let (pkg, args, id, lim) = (
        package.clone(),
        launch_args.clone(),
        node_id.to_string(),
        limits.clone(),
    );
    let allowed = allowed.to_vec();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let download = |url: &str, dest: &Path, max: u64| -> Result<(), String> {
            if !url_allowed(&allowed, url) {
                return Err("not within [plugins] remote_configurator_urls".into());
            }
            runtime.block_on(async {
                let answer = authorize(client.get(url))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                if !answer.status().is_success() {
                    return Err(format!("answered {}", answer.status()));
                }
                let bytes = read_limited(answer, max).await?;
                std::fs::write(dest, bytes).map_err(|e| e.to_string())
            })
        };
        with_invocation(&[], &pkg, &args, &id, &uploads, &lim, |inv| {
            configure::remote_result(inv, response, &download)
        })
    })
    .await
    .map_err(|e| vec![e.to_string()])?
}

/// A response's body, refused beyond `max` bytes.
#[cfg(feature = "remote")]
async fn read_limited(mut answer: reqwest::Response, max: u64) -> Result<Vec<u8>, String> {
    let mut body = vec![];
    while let Some(chunk) = answer.chunk().await.map_err(|e| e.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() as u64 > max {
            return Err(format!("more than {max} bytes"));
        }
    }
    Ok(body)
}

/// The HTTP client for a remote configurator: rustls (aws-lc-rs), the node's CA
/// upload or the bundled Mozilla roots, its client certificate for mTLS; no
/// redirects (a redirect could leave the allowed URLs).
#[cfg(feature = "remote")]
fn remote_client(
    remote: &crate::modules::node_config::RemoteConfigurator,
    uploads: &HashMap<String, PathBuf>,
    limits: &Limits,
) -> Result<reqwest::Client, String> {
    use crate::modules::node_config::ConfiguratorAuth;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let upload = |name: &str| {
        uploads
            .get(name)
            .cloned()
            .ok_or_else(|| format!("the node's upload {name:?} is missing"))
    };
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    match &remote.ca {
        Some(name) => {
            for cert in
                CertificateDer::pem_file_iter(upload(name)?).map_err(|e| format!("{name}: {e}"))?
            {
                roots
                    .add(cert.map_err(|e| format!("{name}: {e}"))?)
                    .map_err(|e| format!("{name}: {e}"))?;
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots);
    let config = match &remote.auth {
        Some(ConfiguratorAuth::Mtls { cert, key }) => {
            let chain = CertificateDer::pem_file_iter(upload(cert)?)
                .and_then(|c| c.collect::<Result<Vec<_>, _>>())
                .map_err(|e| format!("{cert}: {e}"))?;
            let key_der =
                PrivateKeyDer::from_pem_file(upload(key)?).map_err(|e| format!("{key}: {e}"))?;
            builder
                .with_client_auth_cert(chain, key_der)
                .map_err(|e| format!("client certificate: {e}"))?
        }
        _ => builder.with_no_client_auth(),
    };
    reqwest::Client::builder()
        .tls_backend_preconfigured(config)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(limits.timeout)
        .build()
        .map_err(|e| e.to_string())
}

/// Stores the files a configurator returned as the node's uploads (the
/// caller's transaction; the stored files themselves are written first and
/// are collected as garbage if the transaction doesn't commit).
///
/// Cluster mode: the files are in the shared store already
/// ([`publish_files`], before the transaction).
pub(crate) async fn store_files(
    conn: &mut (impl Ops + ?Sized),
    store: Store,
    files_dir: &Path,
    node_id: &str,
    configured: &Configured,
) -> Result<(), String> {
    for file in &configured.files {
        let (sha, size) = store_local(files_dir, &file.name, &file.path).await?;
        conn.put_upload(
            store,
            node_id,
            &file.name,
            &sha,
            i64::try_from(size).unwrap_or(i64::MAX),
        )
        .await
        .map_err(|e| e.to_string())?;
    }
    store_warnings(conn, node_id, configured)
        .await
        .map_err(|e| e.to_string())
}

/// Before the transaction [`store_files`] runs in: the files a configurator
/// returned, in the cluster's shared store (a single server: nothing to do).
/// A transaction must not wait for an upload: it holds the database's write
/// lock, and one that sits idle is ended
/// (`flwrs_core::store::limit_idle_transactions`).
pub(crate) async fn publish_files(files_dir: &Path, configured: &Configured) -> Result<(), String> {
    if !crate::modules::shared_files::shared() {
        return Ok(());
    }
    for file in &configured.files {
        let (sha, _) = store_local(files_dir, &file.name, &file.path).await?;
        let stored = stored_name(&file.name, &sha);
        crate::modules::shared_files::publish(&files_dir.join(&stored), &stored).await?;
    }
    Ok(())
}

/// `source` as the stored file of upload `name` in `files_dir`, copied
/// there unless it's there already: its SHA-256 and size.
async fn store_local(files_dir: &Path, name: &str, source: &Path) -> Result<(String, u64), String> {
    let (source, dir) = (source.to_path_buf(), files_dir.to_path_buf());
    let file = name.to_string();
    tokio::task::spawn_blocking(move || -> std::io::Result<(String, u64)> {
        let size = std::fs::metadata(&source)?.len();
        let sha = sha256::try_digest(source.as_path())?;
        let stored = dir.join(stored_name(&file, &sha));
        if !stored.exists() {
            std::fs::create_dir_all(&dir)?;
            let partial = dir.join(format!(".configured-{}", ulid::Ulid::generate()));
            std::fs::copy(&source, &partial)?;
            std::fs::rename(&partial, &stored)?;
            let mut perms = std::fs::metadata(&stored)?.permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&stored, perms)?;
        }
        Ok((sha, size))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("storing {name}: {e}"))
}

/// How many runs' warnings are kept per node (live, the draft, and a few
/// states its undo history may return to).
const WARNING_RUNS_KEPT: i64 = 8;

/// The key a run's warnings are stored under: the node's launch args after
/// the run (as the node stores them), canonical JSON hashed.
pub(crate) fn warnings_key(launch_args: &Value) -> String {
    sha256::digest(crate::modules::scene::service::draft::canonical(launch_args).to_string())
}

/// Records a run's warnings (none: nothing kept for these settings), for
/// `check`. Live and the draft share the rows: each finds its settings' run.
async fn store_warnings(
    conn: &mut (impl Ops + ?Sized),
    node_id: &str,
    configured: &Configured,
) -> Result<(), StoreError> {
    let key = warnings_key(&configured.launch_args);
    if configured.warnings.is_empty() {
        return conn.clear_run_notes(node_id, &key).await;
    }
    conn.put_run_warnings(node_id, &key, &configured.warnings)
        .await?;
    conn.keep_recent_runs(node_id, WARNING_RUNS_KEPT).await
}

/// Records what a configurator refused about settings a draft keeps anyway
/// (`launch_args`: those settings, without configured fields).
pub(crate) async fn store_refusal(
    conn: &mut (impl Ops + ?Sized),
    node_id: &str,
    launch_args: &Value,
    errors: &[String],
) -> Result<(), StoreError> {
    conn.put_run_refusal(node_id, &warnings_key(launch_args), errors)
        .await?;
    conn.keep_recent_runs(node_id, WARNING_RUNS_KEPT).await
}

pub(crate) use crate::storage::RunNotes;

/// The warnings of the run that produced these launch args, with its time.
pub(crate) async fn warnings(
    conn: &mut (impl Ops + ?Sized),
    node_id: &str,
    launch_args: &Value,
) -> Result<Option<RunNotes>, StoreError> {
    conn.run_notes(node_id, &warnings_key(launch_args)).await
}

/// Drops the warnings of nodes that are in neither the live graph nor a draft.
pub(crate) async fn forget_warnings(conn: &mut (impl Ops + ?Sized)) -> Result<(), StoreError> {
    conn.forget_run_notes().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    /// Only the instances the node could run on (its plugin's targets, the
    /// scene's required labels), those alike told once.
    #[test]
    fn candidates_are_where_the_node_could_run() {
        let manifest: Manifest = serde_json::from_value(json!({
            "manifest_version": 3, "id": "p", "name": "P", "version": "1.0.0", "type": "SOURCE",
            "executable": "run", "payload_schemas": {"out": "o.json"},
            "targets": [{"key": "x86", "dir": "t", "requires": {"arch": "x86_64"}}]
        }))
        .unwrap();
        let member = |id: &str, arch: &str, zone: &str| {
            let mut caps = Capabilities::of_platform("linux", arch);
            caps.labels = BTreeMap::from([
                ("zone".to_string(), zone.to_string()),
                ("pod".to_string(), id.to_string()),
            ]);
            (id.to_string(), caps)
        };
        let members = vec![
            member("a", "x86_64", "1"),
            member("b", "aarch64", "1"),
            member("c", "x86_64", "2"),
            member("d", "x86_64", "1"),
        ];
        let zone_1 = |required| Selector {
            group: "g".into(),
            labels: BTreeMap::from([("zone".into(), "1".into())]),
            required,
            weight: 1,
        };
        let told = |selectors: &[Selector]| {
            candidates(&manifest, selectors, members.clone(), Some("d"))
                .into_iter()
                .map(|m| (m.instance, m.count, m.instances, m.here))
                .collect::<Vec<_>>()
        };
        let ids = |ids: &[&str]| ids.iter().map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(
            told(&[zone_1(true)]),
            [(Some("d".into()), 2, ids(&["a", "d"]), true)]
        );
        // A preference leaves nobody out.
        assert_eq!(
            told(&[zone_1(false)]),
            [(Some("d".into()), 3, ids(&["a", "c", "d"]), true)]
        );
        // Nowhere to run: none.
        let nowhere = Selector {
            labels: BTreeMap::from([("zone".into(), "9".into())]),
            ..zone_1(true)
        };
        assert!(told(&[nowhere]).is_empty());
    }
}
