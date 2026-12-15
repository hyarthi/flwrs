//! Where installed plugin packages live: in `[plugins] dir` on a single
//! server (and in a cluster with `[cluster.files] share_packages = false`),
//! or in the cluster's shared store (`cluster/packages.rs`), with
//! `<[plugins] dir>/.shared` as this instance's cache. A shared package's
//! row names it as `shared:<id>/<version>-<tag>` (`install_path`); its
//! folder here is [`local_dir`], filled by [`ensure`] before anything reads
//! or runs it. On a single server [`ensure`] does nothing.

use crate::modules::plugin::service::Plugin;
use flwrs_plugin::package::Manifest;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// How a row's `install_path` names a package in the shared store.
pub(crate) const PREFIX: &str = "shared:";

/// The cache folder, `<[plugins] dir>/.shared`.
static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// What a caller needs of a package: see `cluster::packages::Scope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Everything but the targets this machine doesn't run.
    Run,
    /// Only its probes.
    Probes,
}

/// Sets the cache folder from `[plugins] dir` (once, at start-up).
pub(crate) fn set_plugins_dir(dir: &Path) {
    let root = dir.join(".shared");
    let _ = ROOT.set(root.clone());
    #[cfg(feature = "cluster")]
    super::cluster::packages::set_root(root);
}

/// The package's key in the shared store, if it's kept there.
pub(crate) fn shared_key(install_path: &str) -> Option<&str> {
    install_path.strip_prefix(PREFIX)
}

/// The folder a package's files are read and run from here.
pub(crate) fn local_dir(install_path: &str) -> PathBuf {
    match shared_key(install_path) {
        Some(key) => key.split('/').fold(
            ROOT.get()
                .cloned()
                .unwrap_or_else(|| PathBuf::from(".shared")),
            |p, s| p.join(s),
        ),
        None => PathBuf::from(install_path),
    }
}

/// Whether installs go to the shared store (cluster mode with
/// `share_packages`).
pub(crate) fn sharing() -> bool {
    #[cfg(feature = "cluster")]
    {
        crate::modules::cluster::files().is_some_and(|f| f.share_packages())
    }
    #[cfg(not(feature = "cluster"))]
    false
}

/// Keeps a shared package's cached files while it lives (see `ensure`).
#[must_use]
pub(crate) struct Pin {
    #[cfg(feature = "cluster")]
    _inner: Option<super::cluster::packages::Pin>,
}

impl Pin {
    pub(crate) fn none() -> Self {
        Self {
            #[cfg(feature = "cluster")]
            _inner: None,
        }
    }
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pin")
    }
}

/// Makes the package's files that `scope` needs present in [`local_dir`];
/// the returned pin keeps them there while it lives.
pub(crate) async fn ensure(
    install_path: &str,
    plugin_id: &str,
    archive_sha256: &str,
    manifest: &Manifest,
    scope: Scope,
) -> Result<Pin, String> {
    let Some(key) = shared_key(install_path) else {
        return Ok(Pin::none());
    };
    #[cfg(feature = "cluster")]
    {
        use super::cluster::packages;
        let Some(shared) = crate::modules::cluster::files() else {
            return Err(format!(
                "plugin [{plugin_id}] is installed in a cluster's shared store, and this server isn't in cluster mode"
            ));
        };
        let scope = match scope {
            Scope::Run => packages::Scope::Run,
            Scope::Probes => packages::Scope::Probes,
        };
        let (pin, fetched) =
            packages::ensure(shared, key, plugin_id, archive_sha256, manifest, scope)
                .await
                .map_err(|e| format!("plugin [{plugin_id}]: {e}"))?;
        if fetched {
            tokio::spawn(sweep());
        }
        Ok(Pin { _inner: Some(pin) })
    }
    #[cfg(not(feature = "cluster"))]
    {
        let _ = (key, archive_sha256, manifest, scope);
        Err(format!(
            "plugin [{plugin_id}] is installed in a cluster's shared store, and this build has no cluster mode"
        ))
    }
}

/// [`ensure`] for a registered plugin.
pub(crate) async fn ensure_plugin(plugin: &Plugin, scope: Scope) -> Result<Pin, String> {
    if shared_key(&plugin.install_path).is_none() {
        return Ok(Pin::none());
    }
    let manifest = plugin
        .parsed_manifest()
        .ok_or_else(|| format!("plugin [{}]'s manifest doesn't parse", plugin.id))?;
    ensure(
        &plugin.install_path,
        &plugin.id,
        &plugin.archive_sha256,
        &manifest,
        scope,
    )
    .await
}

/// The packages of `snapshot`'s local nodes, here (before they're run).
pub(crate) async fn ensure_snapshot(
    snapshot: &crate::modules::scene::service::SceneSnapshot,
) -> Result<Vec<Pin>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut pins = vec![];
    for node in &snapshot.nodes {
        if node.config.launch != crate::modules::node_config::LaunchMode::Local
            || !seen.insert(node.plugin_id.as_str())
        {
            continue;
        }
        if let Some(plugin) = snapshot.plugins.get(&node.plugin_id) {
            pins.push(ensure_plugin(plugin, Scope::Run).await?);
        }
    }
    Ok(pins)
}

/// Writes the unpacked package at `staged` to the shared store; returns
/// its `install_path`. Before the row naming it is written.
#[cfg_attr(
    not(feature = "cluster"),
    allow(unused_variables, reason = "cluster mode's shared store")
)]
pub(crate) async fn publish(
    staged: &Path,
    id: &str,
    version: &str,
    archive_sha256: &str,
) -> Result<String, String> {
    #[cfg(feature = "cluster")]
    if let Some(shared) = crate::modules::cluster::files() {
        let key =
            super::cluster::packages::publish_dir(shared, staged, id, version, archive_sha256)
                .await?;
        return Ok(format!("{PREFIX}{key}"));
    }
    Err("there's no shared store".into())
}

/// The files of a shared package (path → SHA-256), its manifest left out:
/// what a target merge compares.
#[cfg_attr(
    not(feature = "cluster"),
    allow(unused_variables, reason = "cluster mode's shared store")
)]
pub(crate) async fn listing(
    install_path: &str,
) -> Result<flwrs_plugin::package::merge::Listing, String> {
    #[cfg(feature = "cluster")]
    if let (Some(shared), Some(key)) = (crate::modules::cluster::files(), shared_key(install_path))
    {
        let index = super::cluster::packages::index(shared, key).await?;
        return Ok(index
            .files
            .into_iter()
            .filter(|f| f.path != flwrs_plugin::package::MANIFEST_FILE)
            .map(|f| (f.path, f.sha256))
            .collect());
    }
    Err("there's no shared store".into())
}

/// Publishes a target merge into a shared package: its files, the
/// targets in `added_dirs` from the upload at `staged`, and `manifest`.
/// Returns the new `install_path`.
#[cfg_attr(
    not(feature = "cluster"),
    allow(unused_variables, reason = "cluster mode's shared store")
)]
pub(crate) async fn publish_merge(
    install_path: &str,
    staged: &Path,
    added_dirs: &[String],
    manifest: Vec<u8>,
) -> Result<String, String> {
    #[cfg(feature = "cluster")]
    if let (Some(shared), Some(key)) = (crate::modules::cluster::files(), shared_key(install_path))
    {
        let key =
            super::cluster::packages::publish_merge(shared, key, staged, added_dirs, manifest)
                .await?;
        return Ok(format!("{PREFIX}{key}"));
    }
    Err("there's no shared store".into())
}

/// The shared packages the registry names (their keys).
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode's shared store")
)]
pub(crate) fn live_keys(plugins: &[Plugin]) -> std::collections::HashSet<String> {
    plugins
        .iter()
        .filter_map(|p| shared_key(&p.install_path).map(str::to_string))
        .collect()
}

/// Trims the cache: what the registry no longer names, then the least
/// recently used beyond `max_package_cache_bytes`. Never what's in use.
#[cfg(feature = "cluster")]
pub(crate) async fn sweep() {
    let (Some(shared), Some(service)) = (
        crate::modules::cluster::files(),
        crate::modules::plugin::try_service(),
    ) else {
        return;
    };
    match service.list().await {
        Ok(plugins) => {
            super::cluster::packages::sweep(&live_keys(&plugins), shared.max_package_cache_bytes())
                .await;
        }
        Err(e) => {
            log::warn!("Shared packages: couldn't read the registry to trim the cache: {e}")
        }
    }
}
