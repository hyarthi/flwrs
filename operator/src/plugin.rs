//! Keeps a `Plugin` installed on its cluster: the package is read from its
//! bucket, uploaded as anybody would, and looked at again now and then. A
//! changed package is installed anew; so is what somebody changed by hand.

use crate::cluster::{namespaced, ready, watched};
use crate::crd::{
    FileSource, FlwrsCluster, GROUP, Plugin, PluginDeletionPolicy, PluginSource, PluginStatus,
    S3Provider,
};
use crate::server::{Failure, Server, Servers};
use flwrs_plugin_kit::storage::{
    ErrorKind, Location, LocationConfig, Secrets, StorageError, check_key, transfer,
};
use futures_util::StreamExt;
use k8s_openapi::api::core::v1::{ConfigMap, Secret, SecretKeySelector};
use k8s_openapi::jiff::SignedDuration;
use kube::api::{Patch, PatchParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::finalizer::{Event, finalizer};
use kube::runtime::reflector::{self, ObjectRef, Store};
use kube::runtime::{WatchStreamExt, watcher};
use kube::{Api, Client, ResourceExt};
use parking_lot::Mutex;
use reqwest::Method;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

/// How soon a plugin that can't be installed yet is looked at again.
const RETRY: Duration = Duration::from_secs(15);
const MIN_CHECK_EVERY: Duration = Duration::from_secs(10);
/// An upload: the server checks, unpacks and shares the package, and may
/// configure every node that uses it anew.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Packages on their way at once: each takes room on the disk.
const AT_ONCE: usize = 2;
const ADMIN_TOKEN_HEADER: &str = "X-Flwrs-Admin-Token";

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("{0}")]
    Kube(#[from] kube::Error),
    #[error("{0}")]
    Finalizer(#[from] Box<kube::runtime::finalizer::Error<Error>>),
    #[error("{0}")]
    Server(#[from] Failure),
}

struct Context {
    client: Client,
    servers: Servers,
    plugins: Store<Plugin>,
    /// Where the operator's own cloud identity may read.
    own_sources: Vec<String>,
    installer: Installer,
}

/// Checks the locations the operator's own identity is for: buckets (with a
/// prefix), without a slash at the end.
pub fn own_sources(given: &[String]) -> Result<Vec<String>, String> {
    let sources = given.iter().map(|s| s.trim()).filter(|s| !s.is_empty());
    sources
        .map(|source| {
            let trimmed = source.trim_end_matches('/');
            let place = ["s3://", "gcs://", "azure://"]
                .iter()
                .find_map(|scheme| trimmed.strip_prefix(scheme));
            match place {
                Some(p) if !p.is_empty() && check_key(p).is_ok() => Ok(trimmed.to_string()),
                _ => Err(format!(
                    "plugin source {source:?}: s3://bucket/prefix, gcs://bucket/prefix or azure://account/container/prefix"
                )),
            }
        })
        .collect()
}

/// Whether `url` is one of these locations or below one.
fn is_within(url: &str, sources: &[String]) -> bool {
    sources.iter().any(|source| {
        url.strip_prefix(source.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Runs until the process is told to stop. `namespace`: only there.
pub async fn run(
    client: Client,
    namespace: Option<&str>,
    server_url: String,
    own_sources: Vec<String>,
) {
    let (plugins, writer) = reflector::store();
    let all = watched::<Plugin>(&client, namespace);
    let changes = watcher(all, watcher::Config::default())
        .default_backoff()
        .reflect(writer)
        .applied_objects()
        .predicate_filter(wanted_change, Default::default());
    let context = Context {
        client: client.clone(),
        servers: Servers::new(client.clone(), server_url),
        plugins: plugins.clone(),
        own_sources,
        installer: Installer::new(std::env::temp_dir().join("flwrs-operator-plugins")),
    };
    Controller::for_stream(changes, plugins.clone())
        .watches(
            watched::<FlwrsCluster>(&client, namespace),
            watcher::Config::default(),
            move |cluster| {
                let on_it = |p: &Arc<Plugin>| {
                    p.spec.cluster_name == cluster.name_any()
                        && p.namespace() == cluster.namespace()
                };
                let plugins = plugins.state().into_iter().filter(on_it);
                plugins
                    .map(|p| ObjectRef::from_obj(&*p))
                    .collect::<Vec<_>>()
            },
        )
        .shutdown_on_signal()
        .run(reconcile, on_error, Arc::new(context))
        .for_each(|result| async move {
            match result {
                Ok((plugin, _)) => log::debug!("reconciled {plugin}"),
                Err(e) => log::debug!("reconcile: {e}"),
            }
        })
        .await;
}

/// What of a resource calls for a look at it: not its status. That one has the
/// store's words in it, new ones each time (a request's id): each look would
/// cause the next.
fn wanted_change(plugin: &Plugin) -> Option<u64> {
    let meta = &plugin.metadata;
    let mut hasher = DefaultHasher::new();
    (meta.generation, &meta.finalizers).hash(&mut hasher);
    meta.deletion_timestamp.is_some().hash(&mut hasher);
    Some(hasher.finish())
}

fn on_error(plugin: Arc<Plugin>, error: &Error, _: Arc<Context>) -> Action {
    log::warn!("Plugin {}: {error}", path(&plugin));
    Action::requeue(RETRY)
}

fn path(plugin: &Plugin) -> String {
    format!(
        "{}/{}",
        plugin.namespace().unwrap_or_default(),
        plugin.name_any()
    )
}

/// The plugin's id on the server.
fn id_of(plugin: &Plugin) -> String {
    plugin.spec.id.clone().unwrap_or_else(|| plugin.name_any())
}

async fn reconcile(plugin: Arc<Plugin>, context: Arc<Context>) -> Result<Action, Error> {
    let plugins: Api<Plugin> = namespaced(&*plugin, &context.client);
    let name = format!("{GROUP}/plugin");
    finalizer(&plugins, &name, plugin, |event| async {
        match event {
            Event::Apply(plugin) => keep(&plugin, &context).await,
            Event::Cleanup(plugin) => clean_up(&plugin, &context).await,
        }
    })
    .await
    .map_err(|e| Error::Finalizer(Box::new(e)))
}

/// Why a plugin isn't installed as its resource says: a condition's reason
/// and message.
#[derive(Debug, Clone, PartialEq)]
struct Problem {
    reason: &'static str,
    message: String,
}

impl Problem {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

impl From<StorageError> for Problem {
    fn from(e: StorageError) -> Self {
        let reason = match e.kind {
            ErrorKind::NotFound => "SourceMissing",
            ErrorKind::Refused => "SourceRefused",
            _ => "SourceUnavailable",
        };
        Self::new(reason, e.message)
    }
}

impl From<Failure> for Problem {
    fn from(e: Failure) -> Self {
        let reason = match e {
            Failure::Unreachable(_) => "ClusterUnavailable",
            Failure::Refused { .. } => "Refused",
        };
        Self::new(reason, e.to_string())
    }
}

async fn keep(plugin: &Plugin, context: &Context) -> Result<Action, Error> {
    let every = check_every(&plugin.spec.check_every).unwrap_or(RETRY);
    let old = plugin.status.clone().unwrap_or_default();
    let (mut status, condition, again) = match apply(plugin, &old, context).await? {
        Ok(installed) => {
            let version = installed.version.clone().unwrap_or_default();
            let condition = ("True", "Installed", format!("version {version}"));
            (installed, condition, every)
        }
        Err(problem) => {
            let condition = ("False", problem.reason, problem.message);
            (old.clone(), condition, every.min(RETRY))
        }
    };
    status.observed_generation = plugin.metadata.generation;
    status.conditions = vec![ready(
        &old.conditions,
        plugin.metadata.generation,
        condition,
    )];
    report(plugin, &status, context).await?;
    Ok(Action::requeue(again))
}

/// Writes the status, if it's another one.
async fn report(plugin: &Plugin, status: &PluginStatus, context: &Context) -> Result<(), Error> {
    if plugin.status.as_ref() == Some(status) {
        return Ok(());
    }
    let c = &status.conditions[0];
    log::info!(
        "Plugin {}: Ready={} ({}): {}",
        path(plugin),
        c.status,
        c.reason,
        c.message
    );
    let plugins: Api<Plugin> = namespaced(plugin, &context.client);
    let patch = Patch::Merge(json!({ "status": status }));
    plugins
        .patch_status(&plugin.name_any(), &PatchParams::default(), &patch)
        .await?;
    Ok(())
}

fn check_every(text: &str) -> Result<Duration, String> {
    text.parse::<SignedDuration>()
        .ok()
        .and_then(|d| Duration::try_from(d).ok())
        .filter(|d| *d >= MIN_CHECK_EVERY)
        .ok_or_else(|| format!("checkEvery {text:?}: a duration of 10s or more, as 5m or 1h30m"))
}

/// The status of a plugin that is installed as wanted, or why it isn't.
async fn apply(
    plugin: &Plugin,
    before: &PluginStatus,
    context: &Context,
) -> Result<Result<PluginStatus, Problem>, Error> {
    let id = id_of(plugin);
    let source = Source::of(&plugin.spec.source);
    let mut problems = source.as_ref().err().cloned().unwrap_or_default();
    problems.extend(check_every(&plugin.spec.check_every).err());
    if let Some(was) = before.plugin_id.as_ref().filter(|was| **was != id) {
        problems.push(format!("a plugin can't change its id (it was {was})"));
    }
    let source = match source {
        Ok(source) if problems.is_empty() => source,
        _ => return Ok(Err(Problem::new("InvalidSpec", problems.join("; ")))),
    };
    if let Some(other) = first_with_its_id(plugin, &context.plugins.state()) {
        let message = format!("the Plugin {other} is there for {id} already");
        return Ok(Err(Problem::new("Conflict", message)));
    }
    if source.secret.is_none() && !is_within(&source.url, &context.own_sources) {
        let message = format!(
            "{}: no Secret is named, and the operator's own cloud identity isn't for this location (its setting pluginSources)",
            source.url
        );
        return Ok(Err(Problem::new("SourceNotAllowed", message)));
    }
    let server = match context
        .servers
        .of(plugin, &plugin.spec.cluster_name)
        .await?
    {
        Ok(server) => server,
        Err((reason, message)) => return Ok(Err(Problem::new(reason, message))),
    };
    let secrets = match source.secrets(plugin, &context.client).await? {
        Ok(secrets) => secrets,
        Err(problems) => return Ok(Err(Problem::new("InvalidSpec", problems.join("; ")))),
    };
    let location = match source.location.open_with(Path::new("."), &secrets) {
        Ok(location) => location,
        Err(e) => return Ok(Err(Problem::new("InvalidSpec", e.message))),
    };
    let wanted = Wanted {
        id,
        uid: plugin.uid().unwrap_or_default(),
        generation: plugin.metadata.generation,
        url: source.url,
        path: source.path,
        location,
        sha256: plugin.spec.sha256.clone(),
    };
    Ok(context.installer.keep(&wanted, &server, before).await)
}

/// An older resource for the same plugin on the same cluster: two would take
/// turns installing theirs.
fn first_with_its_id(plugin: &Plugin, all: &[Arc<Plugin>]) -> Option<String> {
    let age = |p: &Plugin| (p.metadata.creation_timestamp.clone(), p.name_any());
    all.iter()
        .filter(|p| {
            p.namespace() == plugin.namespace()
                && p.spec.cluster_name == plugin.spec.cluster_name
                && p.name_any() != plugin.name_any()
                && id_of(p) == id_of(plugin)
                && age(p) < age(plugin)
        })
        .map(|p| p.name_any())
        .next()
}

/// The plugin goes before its resource does, once nothing uses it.
async fn clean_up(plugin: &Plugin, context: &Context) -> Result<Action, Error> {
    context.installer.forget(&plugin.uid().unwrap_or_default());
    let old = plugin.status.clone().unwrap_or_default();
    let Some(id) = &old.plugin_id else {
        return Ok(Action::await_change()); // never installed by it
    };
    if plugin.spec.deletion_policy == PluginDeletionPolicy::Delete {
        // No server: its cluster is gone, or never ran.
        if let Ok(server) = context
            .servers
            .of(plugin, &plugin.spec.cluster_name)
            .await?
        {
            let gone = server
                .call(Method::DELETE, &["plugins", "by-id", id], |r| {
                    r.header(ADMIN_TOKEN_HEADER, &server.admin_token)
                })
                .await;
            match gone {
                Ok(_) | Err(Failure::Refused { status: 404, .. }) => {}
                Err(e) => {
                    // The finalizer stays, and it's tried again.
                    let reason = match e {
                        Failure::Refused { status: 409, .. } => "InUse",
                        _ => "NotRemoved",
                    };
                    let mut status = old.clone();
                    let condition = ("False", reason, e.to_string());
                    let generation = plugin.metadata.generation;
                    status.conditions = vec![ready(&old.conditions, generation, condition)];
                    report(plugin, &status, context).await?;
                    return Err(e.into());
                }
            }
        }
    }
    log::info!(
        "Plugin {}: {}",
        path(plugin),
        match plugin.spec.deletion_policy {
            PluginDeletionPolicy::Delete => "removed",
            PluginDeletionPolicy::Keep => "left installed",
        }
    );
    Ok(Action::await_change())
}

/// Which of a location's secrets a Secret's value is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SecretIs {
    Secret,
    Credentials,
}

/// Where a package is, from its resource.
#[derive(Debug)]
struct Source {
    /// As the operator's settings name locations: s3://bucket/path.
    url: String,
    path: String,
    location: LocationConfig,
    /// None: the operator's own identity.
    secret: Option<(SecretKeySelector, SecretIs)>,
    ca: Option<FileSource>,
}

impl Source {
    fn of(source: &PluginSource) -> Result<Self, Vec<String>> {
        let mut problems = vec![];
        let PluginSource { s3, gcs, azure, ca } = source;
        // The operator's identity goes to the cloud's own service alone: any
        // other address could keep the token it's shown.
        let elsewhere;
        let (url, path, location, secret) = match (s3, gcs, azure) {
            (Some(s), None, None) => {
                elsewhere = s.endpoint.is_some() || s.provider != S3Provider::Aws;
                if s.access_key_id.is_some() != s.secret_access_key_ref.is_some() {
                    problems.push("s3: accessKeyId and secretAccessKeyRef go together".into());
                }
                // It becomes a part of the service's name.
                let plain = |r: &String| r.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
                if !s.region.as_ref().is_none_or(plain) {
                    problems.push("s3: region: letters, digits and dashes".into());
                }
                let auth = match s.secret_access_key_ref {
                    Some(_) => "key",
                    None => "identity",
                };
                let location = json!({
                    "type": "s3", "bucket": s.bucket, "provider": s.provider, "region": s.region,
                    "endpoint": s.endpoint, "account_id": s.account_id, "path_style": s.path_style,
                    "access_key_id": s.access_key_id, "auth": auth,
                });
                let secret = s.secret_access_key_ref.clone();
                (
                    format!("s3://{}/{}", s.bucket, s.path),
                    &s.path,
                    location,
                    secret.map(|s| (s, SecretIs::Secret)),
                )
            }
            (None, Some(g), None) => {
                elsewhere = g.endpoint.is_some();
                let secret = g.credentials_ref.clone();
                (
                    format!("gcs://{}/{}", g.bucket, g.path),
                    &g.path,
                    json!({ "type": "gcs", "bucket": g.bucket, "endpoint": g.endpoint }),
                    secret.map(|s| (s, SecretIs::Credentials)),
                )
            }
            (None, None, Some(a)) => {
                elsewhere = a.endpoint.is_some();
                let secrets = [
                    ("key", &a.key_ref),
                    ("sas", &a.sas_token_ref),
                    ("client_secret", &a.client_secret_ref),
                ];
                let given: Vec<_> = secrets
                    .into_iter()
                    .filter_map(|(auth, secret)| Some((auth, secret.clone()?)))
                    .collect();
                if given.len() > 1 {
                    problems.push("azure: one of keyRef, sasTokenRef and clientSecretRef".into());
                }
                if given.is_empty() && (a.client_id.is_some() || a.tenant_id.is_some()) {
                    problems.push("azure: clientId and tenantId go with clientSecretRef".into());
                }
                let auth = given.first().map_or("identity", |(auth, _)| auth);
                let location = json!({
                    "type": "azure", "account": a.account, "container": a.container,
                    "endpoint": a.endpoint, "auth": auth,
                    "client_id": a.client_id, "tenant_id": a.tenant_id,
                });
                (
                    format!("azure://{}/{}/{}", a.account, a.container, a.path),
                    &a.path,
                    location,
                    given.into_iter().next().map(|(_, s)| (s, SecretIs::Secret)),
                )
            }
            _ => return Err(vec!["source: one of s3, gcs and azure".into()]),
        };
        if secret.is_none() && elsewhere {
            problems.push(
                "source: a Secret is needed with an endpoint or another provider than aws (the operator's own identity is for the cloud's own service)".into(),
            );
        }
        match check_key(path) {
            Ok(()) if !path.is_empty() => {}
            Ok(()) => problems.push("source: the package's path is missing".into()),
            Err(e) => problems.push(format!("source: {}", e.message)),
        }
        match serde_json::from_value::<LocationConfig>(location) {
            Ok(location) => {
                problems.extend(location.check());
                if problems.is_empty() {
                    return Ok(Self {
                        url,
                        path: path.clone(),
                        location,
                        secret,
                        ca: ca.clone(),
                    });
                }
            }
            Err(e) => problems.push(format!("source: {e}")),
        }
        Err(problems)
    }

    /// What the Secrets and ConfigMaps named hold, or what's missing.
    async fn secrets(
        &self,
        plugin: &Plugin,
        client: &Client,
    ) -> Result<Result<Secrets, Vec<String>>, kube::Error> {
        let mut found = Secrets::default();
        let mut problems = vec![];
        if let Some((selector, is)) = &self.secret {
            match secret(plugin, client, &selector.name, &selector.key).await? {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) if *is == SecretIs::Credentials => found.credentials = Some(text),
                    Ok(text) => found.secret = Some(text.trim().to_string()),
                    Err(_) => problems.push(format!(
                        "the Secret {}'s {} isn't text",
                        selector.name, selector.key
                    )),
                },
                Err(missing) => problems.push(missing),
            }
        }
        if let Some(ca) = &self.ca {
            let read = match (&ca.config_map_key_ref, &ca.secret_key_ref) {
                (None, Some(s)) => secret(plugin, client, &s.name, &s.key).await?,
                (Some(c), None) => {
                    let maps: Api<ConfigMap> = namespaced(plugin, client);
                    let map = maps.get_opt(&c.name).await?;
                    let text = map.and_then(|m| m.data?.remove(&c.key));
                    text.map(String::into_bytes).ok_or_else(|| {
                        format!("there's no ConfigMap {} with a key {}", c.name, c.key)
                    })
                }
                _ => Err("ca: it needs one of configMapKeyRef and secretKeyRef".into()),
            };
            match read {
                Ok(bytes) => found.ca = Some(bytes),
                Err(missing) => problems.push(missing),
            }
        }
        Ok(match problems.is_empty() {
            true => Ok(found),
            false => Err(problems),
        })
    }
}

async fn secret(
    plugin: &Plugin,
    client: &Client,
    name: &str,
    key: &str,
) -> Result<Result<Vec<u8>, String>, kube::Error> {
    let secrets: Api<Secret> = namespaced(plugin, client);
    let secret = secrets.get_opt(name).await?;
    let value = secret.and_then(|s| s.data?.remove(key));
    Ok(value
        .map(|v| v.0)
        .ok_or_else(|| format!("there's no Secret {name} with a key {key}")))
}

/// What's to be installed, and from where.
struct Wanted {
    id: String,
    /// The resource's.
    uid: String,
    generation: Option<i64>,
    url: String,
    path: String,
    location: Arc<dyn Location>,
    sha256: Option<String>,
}

/// A package that didn't go in: not read again while nothing changed.
struct Refusal {
    of: (Option<i64>, Option<String>, Option<String>),
    problem: Problem,
    until: Instant,
}

/// How long a refused package isn't tried again: what the server refused it
/// for (a scene's settings) may change without a word.
const REFUSED_FOR: Duration = Duration::from_secs(5 * 60);

struct Installer {
    /// Packages on their way.
    folder: PathBuf,
    turns: Semaphore,
    refused: Mutex<HashMap<String, Refusal>>,
}

impl Installer {
    fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            turns: Semaphore::new(AT_ONCE),
            refused: Mutex::default(),
        }
    }

    fn file(&self, uid: &str) -> PathBuf {
        self.folder.join(format!("{uid}.zip"))
    }

    /// Lets go of what's kept for a resource.
    fn forget(&self, uid: &str) {
        self.refused.lock().remove(uid);
        transfer::discard(&self.file(uid));
    }

    /// Installs the package unless it's there as `before` says.
    async fn keep(
        &self,
        wanted: &Wanted,
        server: &Server,
        before: &PluginStatus,
    ) -> Result<PluginStatus, Problem> {
        let by_id = ["plugins", "by-id", &wanted.id];
        let installed = match server.call(Method::GET, &by_id, |r| r).await {
            Ok(info) => Some(info),
            Err(Failure::Refused { status: 404, .. }) => None,
            Err(e) => return Err(e.into()),
        };
        let there = installed.as_ref().map(|i| text(i, "archive_sha256"));
        let entry = wanted.location.stat(&wanted.path).await?.ok_or_else(|| {
            let message = format!("there's no {}", wanted.url);
            Problem::new("SourceMissing", message)
        })?;
        // Without an ETag, its time tells.
        let etag = entry
            .etag
            .clone()
            .or_else(|| entry.modify_time.map(|t| format!("{t}-{}", entry.size)));
        let same_source = etag.is_some()
            && before.source_etag == etag
            && before.source.as_ref() == Some(&wanted.url)
            && (wanted.sha256.is_none() || wanted.sha256 == before.source_sha256);
        // The server's word for what it has is what it said after the
        // installation: a package that only added targets keeps the first
        // one's hash.
        if same_source && there.is_some() && there == before.installed_sha256 {
            return Ok(before.clone());
        }
        let of = (wanted.generation, etag.clone(), there.clone());
        if let Some(r) = self.refused.lock().get(&wanted.uid)
            && r.of == of
            && Instant::now() < r.until
        {
            return Err(r.problem.clone());
        }
        let result = {
            let _turn = self.turns.acquire().await.expect("never closed");
            self.install(wanted, server, entry.size, there).await
        };
        match result {
            Ok((info, sha256)) => {
                self.forget(&wanted.uid);
                Ok(PluginStatus {
                    plugin_id: Some(wanted.id.clone()),
                    version: Some(text(&info, "version")),
                    source: Some(wanted.url.clone()),
                    source_etag: etag,
                    source_sha256: Some(sha256),
                    installed_sha256: Some(text(&info, "archive_sha256")),
                    ..Default::default()
                })
            }
            // What was read stays for the next try.
            Err(p) if matches!(p.reason, "SourceUnavailable" | "ClusterUnavailable") => Err(p),
            Err(problem) => {
                self.forget(&wanted.uid);
                let refusal = Refusal {
                    of,
                    problem: problem.clone(),
                    until: Instant::now() + REFUSED_FOR,
                };
                self.refused.lock().insert(wanted.uid.clone(), refusal);
                Err(problem)
            }
        }
    }

    /// Reads the package and gives it to the server; what the server says of
    /// the plugin then, and the package's hash.
    async fn install(
        &self,
        wanted: &Wanted,
        server: &Server,
        size: u64,
        there: Option<String>,
    ) -> Result<(Value, String), Problem> {
        let settings = server
            .call(Method::GET, &["plugins", "settings"], |r| r)
            .await?;
        let largest = settings["max_upload_bytes"].as_u64().unwrap_or(u64::MAX);
        if size > largest {
            let message = format!(
                "{} has {size} bytes, and the cluster takes {largest} ([plugins] max_upload_bytes)",
                wanted.url
            );
            return Err(Problem::new("Refused", message));
        }
        let file = self.file(&wanted.uid);
        let on_disk = |e: std::io::Error| {
            Problem::new("SourceUnavailable", format!("{}: {e}", file.display()))
        };
        std::fs::create_dir_all(&self.folder).map_err(on_disk)?;
        transfer::download(&*wanted.location, &wanted.path, &file).await?;
        let (sha256, id) = {
            let file = file.clone();
            let read = tokio::task::spawn_blocking(move || {
                Ok::<_, std::io::Error>((hash(&file)?, id_in(&file)))
            });
            read.await.expect("doesn't panic").map_err(on_disk)?
        };
        if let Some(only) = wanted.sha256.as_ref().filter(|only| **only != sha256) {
            let message = format!("{} has the SHA-256 {sha256}, not {only}", wanted.url);
            return Err(Problem::new("ChecksumMismatch", message));
        }
        let id = id.map_err(|e| {
            let message = format!("{} is no plugin package: {e}", wanted.url);
            Problem::new("InvalidPackage", message)
        })?;
        if id != wanted.id {
            let message = format!(
                "{} is a package of {id:?}, not of {:?}",
                wanted.url, wanted.id
            );
            return Err(Problem::new("WrongPlugin", message));
        }
        if there.as_ref() == Some(&sha256) {
            // Installed already: by hand, or an answer that got lost.
            let info = server
                .call(Method::GET, &["plugins", "by-id", &wanted.id], |r| r)
                .await?;
            return Ok((info, sha256));
        }
        let reader = tokio::fs::File::open(&file).await.map_err(on_disk)?;
        let length = reader.metadata().await.map_err(on_disk)?.len();
        let part = Part::stream_with_length(reader, length).file_name("package.zip");
        let (method, at) = match there {
            Some(_) => (Method::PUT, vec!["plugins", "by-id", &wanted.id]),
            None => (Method::POST, vec!["plugins"]),
        };
        let info = server
            .call(method, &at, |r| {
                r.header(ADMIN_TOKEN_HEADER, &server.admin_token)
                    .timeout(UPLOAD_TIMEOUT)
                    .multipart(Form::new().part("file", part))
            })
            .await?;
        Ok((info, sha256))
    }
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_string()
}

/// The plugin's id in a package's manifest. The rest is the server's to
/// check: it may be newer than this operator.
fn id_in(package: &Path) -> Result<String, String> {
    const LARGEST: u64 = 4 << 20;
    let file = std::fs::File::open(package).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let manifest = zip
        .by_name("manifest.json")
        .map_err(|e| format!("manifest.json: {e}"))?;
    let mut text = String::new();
    let read = manifest.take(LARGEST).read_to_string(&mut text);
    read.map_err(|e| format!("manifest.json: {e}"))?;
    let manifest: Value = serde_json::from_str(&text).map_err(|e| format!("manifest.json: {e}"))?;
    match manifest["id"].as_str() {
        Some(id) => Ok(id.to_string()),
        None => Err("manifest.json has no id".into()),
    }
}

fn hash(file: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(file)?;
    let mut context = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    let mut buffer = vec![0; 1 << 16];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hex::encode(context.finish())),
            n => context.update(&buffer[..n]),
        }
    }
}

#[cfg(test)]
#[path = "plugin_tests.rs"]
mod tests;
