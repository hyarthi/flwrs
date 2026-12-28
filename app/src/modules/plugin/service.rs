use super::config::PluginsConfig;
use super::manifest::Manifest;
use super::node_rules::NodeRules;
use super::package::{self, Limits, Package, PackageError};
use crate::modules::changes::ChangeLock;
use crate::modules::director::DirectorHandle;
use crate::modules::scene::placement::{self, Selector};
use crate::modules::scene::service::Store;
use crate::modules::shared_packages::Scope;
use crate::storage::{MainStore, Ops, StoreError, Topic};
use chrono::Local;
use flwrs_plugin::package::merge;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use thiserror::Error;
use ulid::Ulid;

/// A registered plugin (a row of `plugins`).
#[derive(Debug, Clone)]
pub(crate) struct Plugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub plugin_type: String,
    pub description: Option<String>,
    pub manifest: String,
    pub launch_args_schema: Option<String>,
    pub in_schema: Option<String>,
    pub out_schema: Option<String>,
    pub install_path: String,
    pub archive_sha256: String,
    pub create_time: chrono::DateTime<Local>,
    pub update_time: chrono::DateTime<Local>,
}

impl Plugin {
    pub(crate) fn parsed_manifest(&self) -> Option<Manifest> {
        serde_json::from_str(&self.manifest).ok()
    }

    /// The folder its files are read and run from here (a shared package's
    /// cache folder: `shared_packages::ensure_plugin` fills it first).
    pub(crate) fn dir(&self) -> PathBuf {
        crate::modules::shared_packages::local_dir(&self.install_path)
    }

    /// Whether the package is kept in a cluster's shared store.
    pub(crate) fn is_shared(&self) -> bool {
        crate::modules::shared_packages::shared_key(&self.install_path).is_some()
    }
}

#[derive(Clone)]
pub(crate) struct NewPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub plugin_type: &'static str,
    pub description: Option<String>,
    pub manifest: String,
    pub launch_args_schema: Option<String>,
    pub in_schema: Option<String>,
    pub out_schema: Option<String>,
    pub install_path: String,
    pub archive_sha256: String,
}

impl NewPlugin {
    fn from_package(p: Package, install_path: String, archive_sha256: String) -> Self {
        Self {
            id: p.manifest.id.clone(),
            name: p.manifest.name.clone(),
            version: p.manifest.version.clone(),
            plugin_type: p.manifest.plugin_type.as_str(),
            description: p.manifest.description.clone(),
            manifest: p.manifest_json,
            launch_args_schema: p.launch_args_schema,
            in_schema: p.in_schema,
            out_schema: p.out_schema,
            install_path,
            archive_sha256,
        }
    }
}

#[derive(Error, Debug)]
pub(crate) enum ServiceError {
    #[error("plugin not found")]
    NotFound,
    #[error("plugin {0:?} is already registered")]
    AlreadyExists(String),
    #[error("invalid plugin package")]
    InvalidPackage(Vec<String>),
    #[error("plugin is used by scene nodes")]
    InUse(Vec<String>),
    #[error("the new package would make existing scene nodes invalid")]
    IncompatibleNodes(Vec<String>),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Store(StoreError),
    #[error("internal error: {0}")]
    Internal(String),
    #[error("plugin {0:?} is built into the server")]
    BuiltIn(String),
    /// What the change was checked against changed meanwhile (in a cluster:
    /// on another instance): try again.
    #[error("{0}")]
    Changed(String),
}

/// An upgrade refused because the nodes it was checked against changed.
const NODES_CHANGED: &str = "the plugin's nodes changed while the upgrade was being checked (another request, or another instance of the cluster): try again";

impl From<StoreError> for ServiceError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => ServiceError::NotFound,
            StoreError::Unique(_) => ServiceError::AlreadyExists(String::new()),
            StoreError::ForeignKey(_) => ServiceError::InUse(vec![]),
            other => ServiceError::Store(other),
        }
    }
}

/// The shared store didn't take or give a package.
fn shared_store(error: String) -> ServiceError {
    ServiceError::Store(StoreError::Unavailable(error))
}

impl From<PackageError> for ServiceError {
    fn from(e: PackageError) -> Self {
        match e {
            PackageError::Invalid(errors) => ServiceError::InvalidPackage(errors),
            PackageError::Io(e) => ServiceError::Io(e),
        }
    }
}

/// Plugin registry: installs, upgrades and removes plugin packages under
/// `config.dir`, and keeps the `plugins` table in sync with the folders.
pub(crate) struct Service {
    db: &'static dyn MainStore,
    config: PluginsConfig,
    /// Another machine than this one (tests): a package must have programs
    /// it runs. None = this machine's capabilities as they are now.
    host: Option<flwrs_plugin::package::Capabilities>,
    /// Told to reload enabled scenes after a plugin upgrade.
    director: DirectorHandle,
    /// Serializes registry changes, so folder swaps and DB writes never interleave.
    lock: ChangeLock,
    /// Where uploads are and a configurator's limits (set by the scene
    /// service at start-up): an upgrade runs the new package's configurator.
    configure_env: std::sync::OnceLock<crate::modules::configurator::Env>,
    /// `[director] spill_default` and `plugin_threads` (set at start-up), for
    /// the node defaults the API shows; unset (tests): off and none.
    node_server_defaults: std::sync::OnceLock<(
        bool,
        Option<u32>,
        crate::modules::director::queue::picks::StorePicks,
    )>,
    /// The registry as last read, by the change counter it was read at:
    /// read again only once the counter moved (a change here, or one
    /// elsewhere in a cluster).
    listed: parking_lot::Mutex<Option<(u64, std::sync::Arc<Vec<Plugin>>)>>,
}

/// A node an upgrade re-configured: its new config, and the run (its files
/// become the node's uploads).
struct Reconfigured {
    node_id: String,
    config: String,
    configured: flwrs_plugin::package::configure::Configured,
}

/// Removes a file or folder when dropped (unless disarmed).
struct Cleanup(Option<PathBuf>);

impl Cleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
        }
    }
}

impl Service {
    pub(crate) fn new(
        db: &'static dyn MainStore,
        config: PluginsConfig,
        director: DirectorHandle,
    ) -> Self {
        let mut service = Self::with_host(db, config, Default::default(), director);
        service.host = None;
        service
    }

    pub(crate) fn with_host(
        db: &'static dyn MainStore,
        config: PluginsConfig,
        host: flwrs_plugin::package::Capabilities,
        director: DirectorHandle,
    ) -> Self {
        Self {
            db,
            config,
            host: Some(host),
            director,
            lock: ChangeLock::new(),
            configure_env: std::sync::OnceLock::new(),
            node_server_defaults: std::sync::OnceLock::new(),
            listed: parking_lot::Mutex::new(None),
        }
    }

    /// Where uploads are and a configurator's limits; set once at start-up.
    /// What this machine offers: the live capabilities (tests fix them).
    pub(crate) fn host_capabilities(&self) -> flwrs_plugin::package::Capabilities {
        self.host
            .clone()
            .unwrap_or_else(crate::modules::capabilities::host)
    }

    pub(crate) fn set_configure_env(&self, env: crate::modules::configurator::Env) {
        let _ = self.configure_env.set(env);
    }

    /// The server's part of a node's run-time defaults: `[director]
    /// spill_default`, `plugin_threads` and the queue stores.
    pub(crate) fn set_node_server_defaults(
        &self,
        spill_default: bool,
        plugin_threads: Option<u32>,
        queue_stores: crate::modules::director::queue::picks::StorePicks,
    ) {
        let _ = self
            .node_server_defaults
            .set((spill_default, plugin_threads, queue_stores));
    }

    /// `[director] spill_default` (false until set at start-up).
    pub(crate) fn server_spill_default(&self) -> bool {
        self.node_server_defaults.get().is_some_and(|d| d.0)
    }

    /// `[director] plugin_threads`.
    pub(crate) fn server_plugin_threads(&self) -> Option<u32> {
        self.node_server_defaults.get().and_then(|d| d.1)
    }

    /// What a node of this plugin gets for each run-time setting it leaves
    /// out (`supervisor::spec::node_defaults`).
    pub(crate) fn node_defaults(&self, manifest: Option<&Manifest>) -> serde_json::Value {
        let (spill, threads, store) =
            self.node_server_defaults
                .get()
                .cloned()
                .unwrap_or((false, None, Default::default()));
        let defaults = manifest
            .and_then(|m| crate::modules::supervisor::runtime_defaults(m).ok())
            .unwrap_or_default();
        crate::modules::supervisor::node_defaults(
            &defaults,
            spill,
            threads,
            &store,
            crate::modules::hub::flow_defaults(),
        )
    }

    #[cfg(test)]
    pub(crate) fn db(&self) -> &'static dyn MainStore {
        self.db
    }

    pub(crate) fn config(&self) -> &PluginsConfig {
        &self.config
    }

    fn staging_dir(&self) -> PathBuf {
        self.config.dir.join(".staging")
    }

    fn trash_dir(&self) -> PathBuf {
        self.config.dir.join(".trash")
    }

    /// `<dir>/<id>`: every installed version of a plugin.
    fn plugin_dir(&self, id: &str) -> PathBuf {
        self.config.dir.join(id)
    }

    /// `<dir>/<id>/<version>`: one version's files. Versioned, so node
    /// folders linking into it never see a newer version's files while their
    /// plugin still runs.
    fn install_dir(&self, id: &str, version: &str) -> PathBuf {
        self.plugin_dir(id).join(version)
    }

    fn limits(&self) -> Limits {
        Limits {
            max_unpacked_bytes: self.config.max_unpacked_bytes,
            max_entries: self.config.max_entries,
            max_compression_ratio: self.config.max_compression_ratio,
        }
    }

    /// Creates the plugin folders and removes leftovers of interrupted uploads.
    pub(crate) async fn prepare_dirs(&self) -> Result<(), ServiceError> {
        for dir in [self.staging_dir(), self.trash_dir()] {
            if dir.exists() {
                tokio::fs::remove_dir_all(&dir).await?;
            }
            tokio::fs::create_dir_all(&dir).await?;
        }
        Ok(())
    }

    /// A fresh path for an incoming upload, inside the staging folder (same
    /// filesystem as the install folders, so moves are atomic renames).
    pub(crate) fn new_upload_path(&self) -> PathBuf {
        self.staging_dir().join(format!("{}.zip", Ulid::generate()))
    }

    /// Bumped after every install, upgrade or delete (for the live views:
    /// scenes' checks depend on the plugins).
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.lock.subscribe()
    }

    /// Another instance changed the registry (cluster mode's change feed).
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's change feed")
    )]
    pub(crate) fn changed_elsewhere(&self) {
        self.lock.bump();
    }

    pub(crate) async fn get(&self, id: &str) -> Result<Plugin, ServiceError> {
        if let Some(builtin) = crate::modules::builtin::builtin(id) {
            return Ok(builtin);
        }
        // Saves and checks look plugins up while they hold a connection.
        let mut conn = self.db.lookup().await?;
        Ok(conn.get_plugin(id).await?)
    }

    /// Every plugin (the built-in node types last), read from the database
    /// only when the registry changed since the last read.
    pub(crate) async fn list(&self) -> Result<Vec<Plugin>, ServiceError> {
        // The counter before the read: a change committed meanwhile bumps
        // it after, so it's never taken as seen.
        let version = *self.lock.subscribe().borrow();
        if let Some((seen, plugins)) = &*self.listed.lock()
            && *seen == version
        {
            return Ok(plugins.as_ref().clone());
        }
        let mut conn = self.conn().await?;
        let mut plugins = conn.list_plugins().await?;
        plugins.extend(crate::modules::builtin::builtins());
        *self.listed.lock() = Some((version, std::sync::Arc::new(plugins.clone())));
        Ok(plugins)
    }

    /// One page of the plugins (by id; the built-in node types first),
    /// matching `query`'s words (each in the id, the name or the type), and
    /// how many match in all.
    pub(crate) async fn page(
        &self,
        query: &crate::storage::PageQuery,
    ) -> Result<(Vec<Plugin>, u64), ServiceError> {
        let words = &query.search;
        let builtins: Vec<Plugin> = crate::modules::builtin::builtins()
            .into_iter()
            .filter(|p| {
                let fields = [
                    p.id.to_lowercase(),
                    p.name.to_lowercase(),
                    p.plugin_type.to_lowercase(),
                ];
                words
                    .iter()
                    .all(|w| fields.iter().any(|f| f.contains(w.as_str())))
            })
            .collect();
        let first = builtins.len() as i64;
        let mut conn = self.conn().await?;
        let stored = conn.count_plugins(query).await?;
        // The built-ins come first: the page takes what's left of them, then
        // the stored plugins from where they start.
        let mut page: Vec<Plugin> = builtins
            .into_iter()
            .skip(usize::try_from(query.offset).unwrap_or(0))
            .take(usize::try_from(query.limit).unwrap_or(0))
            .collect();
        let room = query.limit - page.len() as i64;
        if room > 0 {
            let from_stored = crate::storage::PageQuery {
                offset: (query.offset - first).max(0),
                limit: room,
                ..query.clone()
            };
            page.extend(conn.plugin_page(&from_stored).await?);
        }
        Ok((page, u64::try_from(first + stored).unwrap_or_default()))
    }

    /// Whether the plugin's folder and executable (a remote plugin
    /// definition: its manifest) are present on disk.
    pub(crate) fn is_installed(&self, plugin: &Plugin) -> bool {
        if crate::modules::builtin::is_builtin(&plugin.id) {
            return true;
        }
        // Fetched from the shared store when something needs it.
        if plugin.is_shared() {
            return true;
        }
        plugin.parsed_manifest().is_some_and(|m| {
            let file = if m.is_remote_only() {
                flwrs_plugin::package::MANIFEST_FILE.to_string()
            } else {
                m.executable
            };
            Path::new(&plugin.install_path).join(file).is_file()
        })
    }

    /// Registers a remote plugin definition given as JSON (packed into a
    /// package, then installed like an upload).
    pub(crate) async fn register_definition(
        &self,
        definition: &super::definition::Definition,
    ) -> Result<Plugin, ServiceError> {
        let path = self.pack(definition).await?;
        self.install(&path).await
    }

    /// Replaces remote plugin definition `id` (a new version, or the same
    /// one again). A package that runs here is upgraded with a package.
    pub(crate) async fn replace_definition(
        &self,
        id: &str,
        definition: &super::definition::Definition,
    ) -> Result<Plugin, ServiceError> {
        let existing = self.get(id).await?;
        if !existing
            .parsed_manifest()
            .is_some_and(|m| m.is_remote_only())
        {
            return Err(ServiceError::InvalidPackage(vec![format!(
                "plugin {id:?} is a package that runs on this server: upgrade it with a package"
            )]));
        }
        let path = self.pack(definition).await?;
        self.upgrade(id, &path).await
    }

    /// A remote plugin definition's manifest and files, as registered.
    pub(crate) async fn definition(
        &self,
        id: &str,
    ) -> Result<super::definition::Definition, ServiceError> {
        let plugin = self.get(id).await?;
        if !plugin.parsed_manifest().is_some_and(|m| m.is_remote_only()) {
            return Err(ServiceError::NotFound);
        }
        let _pin = crate::modules::shared_packages::ensure_plugin(&plugin, Scope::Run)
            .await
            .map_err(shared_store)?;
        let dir = plugin.dir();
        tokio::task::spawn_blocking(move || super::definition::Definition::read(&dir))
            .await
            .map_err(|e| ServiceError::Internal(e.to_string()))?
            .map_err(ServiceError::Io)
    }

    /// A remote plugin definition as a package ZIP, to pass along: any
    /// server takes it as an upload. Returns its file name and bytes.
    pub(crate) async fn export_definition(
        &self,
        id: &str,
    ) -> Result<(String, Vec<u8>), ServiceError> {
        let plugin = self.get(id).await?;
        let definition = self.definition(id).await?;
        let path = self.new_upload_path();
        let _cleanup = Cleanup(Some(path.clone()));
        let out = path.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            definition
                .write_package(&out)
                .map_err(|e| ServiceError::Internal(e.join("; ")))?;
            Ok::<_, ServiceError>(std::fs::read(&out)?)
        })
        .await
        .map_err(|e| ServiceError::Internal(e.to_string()))??;
        // Ids and versions are file-name safe (checked at registration).
        Ok((format!("{}-{}.zip", plugin.id, plugin.version), bytes))
    }

    /// Writes a definition as a package into the staging folder.
    async fn pack(
        &self,
        definition: &super::definition::Definition,
    ) -> Result<PathBuf, ServiceError> {
        let path = self.new_upload_path();
        let (def, out) = (definition.clone(), path.clone());
        tokio::task::spawn_blocking(move || def.write_package(&out))
            .await
            .map_err(|e| ServiceError::Internal(e.to_string()))?
            .map_err(|errors| {
                let _ = std::fs::remove_file(&path);
                ServiceError::InvalidPackage(errors)
            })?;
        Ok(path)
    }

    /// Start-up check: logs registered plugins whose files are missing, and
    /// folders that don't belong to any registered plugin, and removes the
    /// folders of versions replaced by an upgrade (nothing runs them before
    /// the director starts). Returns the ids of broken plugins.
    pub(crate) async fn check_installations(&self) -> Result<Vec<String>, ServiceError> {
        let plugins = self.list().await?;
        let mut broken = vec![];
        for plugin in &plugins {
            if plugin.is_shared() {
                continue; // fetched when needed; the cache trims itself
            }
            self.remove_old_versions(plugin).await;
            if !self.is_installed(plugin) {
                log::error!(
                    "Plugin registry: plugin [{}] is registered but its files are missing at [{}]; nodes using it can't start",
                    plugin.id,
                    plugin.install_path
                );
                broken.push(plugin.id.clone());
            }
        }
        if let Ok(mut entries) = tokio::fs::read_dir(&self.config.dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') && !plugins.iter().any(|p| p.id == name) {
                    log::warn!(
                        "Plugin registry: folder [{}] doesn't belong to a registered plugin; ignoring it",
                        entry.path().display()
                    );
                }
            }
        }
        log::info!(
            "Plugin registry: {} plugin(s) registered, {} unavailable",
            plugins.len(),
            broken.len()
        );
        Ok(broken)
    }

    /// Validates the uploaded ZIP at `upload` and registers it. The upload file
    /// is removed afterwards in every case.
    pub(crate) async fn install(&self, upload: &Path) -> Result<Plugin, ServiceError> {
        let _upload_cleanup = Cleanup(Some(upload.to_path_buf()));
        let _guard = self.lock.lock().await;
        let (mut package, staged, sha) = self.unpack(upload).await?;
        let mut staged_cleanup = Cleanup(Some(staged.clone()));

        let id = package.manifest.id.clone();
        match self.get(&id).await {
            // The same version with other targets: they're added.
            Ok(existing) if self.merges(&existing, &package) => {
                return self.merge_targets(existing, package, &staged).await;
            }
            Ok(_) => return Err(ServiceError::AlreadyExists(id)),
            Err(ServiceError::NotFound) => {}
            Err(e) => return Err(e),
        }
        self.check_fit(&mut package, &staged).await?;
        if crate::modules::shared_packages::sharing() {
            // Into the shared store; every instance fetches it from there.
            let install_path = crate::modules::shared_packages::publish(
                &staged,
                &id,
                &package.manifest.version,
                &sha,
            )
            .await
            .map_err(shared_store)?;
            let new = NewPlugin::from_package(package, install_path, sha);
            let plugin = match self.conn().await?.insert_plugin(&new).await {
                Ok(p) => p,
                Err(e) => {
                    return Err(match ServiceError::from(e) {
                        ServiceError::AlreadyExists(_) => ServiceError::AlreadyExists(id),
                        other => other,
                    });
                }
            };
            log::info!(
                "Plugin registry: installed [{}] {} ({}) in the shared store",
                plugin.id,
                plugin.version,
                plugin.plugin_type
            );
            return Ok(plugin);
        }
        let folder = self.plugin_dir(&id);
        if folder.exists() {
            let parked = self.trash_dir().join(format!("{id}-{}", Ulid::generate()));
            log::warn!(
                "Plugin registry: folder [{}] exists but isn't registered; moving it aside",
                folder.display()
            );
            tokio::fs::rename(&folder, &parked).await?;
            let _ = tokio::fs::remove_dir_all(&parked).await;
        }
        tokio::fs::create_dir_all(&folder).await?;
        let mut installed_cleanup = Cleanup(Some(folder));
        let target = self.install_dir(&id, &package.manifest.version);
        tokio::fs::rename(&staged, &target).await?;
        staged_cleanup.disarm();

        let new = NewPlugin::from_package(package, target.to_string_lossy().into_owned(), sha);
        let mut conn = self.conn().await?;
        let mut tx = conn.begin().await?;
        let plugin = match tx.insert_plugin(&new).await {
            Ok(p) => p,
            Err(e) => {
                return Err(match ServiceError::from(e) {
                    ServiceError::AlreadyExists(_) => ServiceError::AlreadyExists(id),
                    other => other,
                });
            }
        };
        tx.commit().await?;
        installed_cleanup.disarm();
        log::info!(
            "Plugin registry: installed [{}] {} ({})",
            plugin.id,
            plugin.version,
            plugin.plugin_type
        );
        Ok(plugin)
    }

    /// Replaces the package of plugin `id` with the uploaded ZIP. The id and
    /// type must stay the same, and every node using the plugin must still have
    /// valid `launch_args` under the new manifest.
    pub(crate) async fn upgrade(&self, id: &str, upload: &Path) -> Result<Plugin, ServiceError> {
        let _upload_cleanup = Cleanup(Some(upload.to_path_buf()));
        let _guard = self.lock.lock().await;
        if crate::modules::builtin::is_builtin(id) {
            return Err(ServiceError::BuiltIn(id.into()));
        }
        let existing = self.get(id).await?;
        let (mut package, staged, sha) = self.unpack(upload).await?;
        let _staged_cleanup = Cleanup(Some(staged.clone()));
        if self.merges(&existing, &package) {
            return self.merge_targets(existing, package, &staged).await;
        }
        self.check_fit(&mut package, &staged).await?;

        let mut errors = vec![];
        if package.manifest.id != id {
            errors.push(format!(
                "manifest id {:?} doesn't match plugin {id:?}",
                package.manifest.id
            ));
        }
        if package.manifest.plugin_type.as_str() != existing.plugin_type {
            errors.push(format!(
                "type can't change on upgrade ({} → {})",
                existing.plugin_type,
                package.manifest.plugin_type.as_str()
            ));
        }
        if !errors.is_empty() {
            return Err(ServiceError::InvalidPackage(errors));
        }
        let (reconfigured, checked) = self.check_nodes_against(&package, &staged).await?;

        // Their configurators' files: before the transaction below, which
        // mustn't wait for an upload.
        if let Some(env) = self.configure_env.get() {
            for node in &reconfigured {
                crate::modules::configurator::publish_files(&env.files_dir, &node.configured)
                    .await
                    .map_err(ServiceError::Internal)?;
            }
        }

        // Shared: a new version (or the same one again) is a new entry in
        // the shared store, written before the row; nothing local changes.
        let shared = match crate::modules::shared_packages::sharing() {
            true => Some(
                crate::modules::shared_packages::publish(
                    &staged,
                    id,
                    &package.manifest.version,
                    &sha,
                )
                .await
                .map_err(shared_store)?,
            ),
            false => None,
        };
        // Local: a new version goes into its own folder; the old one stays
        // until the next start (running nodes may still use it). The same
        // version again swaps folders: current → trash, staged → current.
        // Undo on failure.
        let target = self.install_dir(id, &package.manifest.version);
        let parked = self.trash_dir().join(format!("{id}-{}", Ulid::generate()));
        let mut had_folder = false;
        if shared.is_none() {
            let same_folder = Path::new(&existing.install_path) == target;
            if !same_folder && target.exists() {
                tokio::fs::remove_dir_all(&target).await?; // a leftover
            }
            tokio::fs::create_dir_all(self.plugin_dir(id)).await?;
            had_folder = same_folder && target.exists();
            if had_folder {
                tokio::fs::rename(&target, &parked).await?;
            }
            if let Err(e) = tokio::fs::rename(&staged, &target).await {
                if had_folder {
                    let _ = tokio::fs::rename(&parked, &target).await;
                }
                return Err(e.into());
            }
        }
        let install_path = shared
            .clone()
            .unwrap_or_else(|| target.to_string_lossy().into_owned());
        let new = NewPlugin::from_package(package, install_path, sha);
        let mut conn = self.conn().await?;
        // The package and the nodes following it, in one transaction.
        let mut tx = conn.begin().await?;
        let updated = async {
            // The nodes checked above, before the transaction: refused when
            // one changed meanwhile (in a cluster: on another instance).
            let mut now = tx.nodes_using(&new.id).await?;
            now.sort();
            if now != checked {
                return Err(ServiceError::Changed(NODES_CHANGED.into()));
            }
            Ok(tx.update_plugin_package(&new).await?)
        }
        .await;
        let plugin = match updated {
            Ok(p) => p,
            Err(e) => {
                if shared.is_none() {
                    let _ = tokio::fs::remove_dir_all(&target).await;
                }
                if had_folder {
                    let _ = tokio::fs::rename(&parked, &target).await;
                }
                return Err(e);
            }
        };
        // The nodes now follow the new version (and its configurator's results).
        tx.set_nodes_plugin_version(&plugin.id, &plugin.version)
            .await?;
        if let Some(env) = self.configure_env.get() {
            for node in &reconfigured {
                tx.set_node_config(&node.node_id, &node.config).await?;
                crate::modules::configurator::store_files(
                    &mut *tx,
                    Store::Live,
                    &env.files_dir,
                    &node.node_id,
                    &node.configured,
                )
                .await
                .map_err(ServiceError::Internal)?;
            }
        }
        tx.commit().await?;
        if had_folder && let Err(e) = tokio::fs::remove_dir_all(&parked).await {
            log::warn!(
                "Plugin registry: couldn't remove old package [{}]: {e}",
                parked.display()
            );
        }
        let scenes = conn.enabled_scenes_using(id).await?;
        for scene_id in &scenes {
            self.director.request_reload(scene_id);
        }
        log::info!(
            "Plugin registry: upgraded [{}] {} → {}; reloading {} enabled scene(s) that use it",
            plugin.id,
            existing.version,
            plugin.version,
            scenes.len()
        );
        Ok(plugin)
    }

    /// Deregisters plugin `id` and removes its files. Fails while any scene
    /// node uses it.
    pub(crate) async fn delete(&self, id: &str) -> Result<(), ServiceError> {
        let _guard = self.lock.lock().await;
        if crate::modules::builtin::is_builtin(id) {
            return Err(ServiceError::BuiltIn(id.into()));
        }
        self.get(id).await?; // NotFound for an unknown id
        let mut conn = self.conn().await?;
        // Nodes don't reference plugins with a foreign key (imported scenes
        // may name plugins this server lacks), so the check and the delete
        // share one write transaction: no node can be added in between.
        let mut tx = conn.begin().await?;
        let nodes = tx.nodes_using(id).await?;
        if !nodes.is_empty() {
            return Err(ServiceError::InUse(
                nodes.into_iter().map(|(node, _)| node).collect(),
            ));
        }
        if tx.delete_plugin(id).await? == 0 {
            return Err(ServiceError::NotFound);
        }
        tx.commit().await?;
        let folder = self.plugin_dir(id);
        if folder.exists() {
            let parked = self.trash_dir().join(format!("{id}-{}", Ulid::generate()));
            let removed = match tokio::fs::rename(&folder, &parked).await {
                Ok(()) => tokio::fs::remove_dir_all(&parked).await,
                Err(e) => Err(e),
            };
            if let Err(e) = removed {
                log::warn!(
                    "Plugin registry: deregistered [{id}] but couldn't remove [{}]: {e}",
                    folder.display()
                );
            }
        }
        log::info!("Plugin registry: removed [{id}]");
        Ok(())
    }

    /// Removes `<dir>/<id>/<version>` folders other than the registered one.
    async fn remove_old_versions(&self, plugin: &Plugin) {
        let folder = self.plugin_dir(&plugin.id);
        let current = Path::new(&plugin.install_path);
        // Installs from before versioned folders keep their layout.
        if current.parent() != Some(folder.as_path()) {
            return;
        }
        let Ok(mut entries) = tokio::fs::read_dir(&folder).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path != current && path.is_dir() {
                match tokio::fs::remove_dir_all(&path).await {
                    Ok(()) => log::info!(
                        "Plugin registry: removed [{}]'s replaced version folder [{}]",
                        plugin.id,
                        path.display()
                    ),
                    Err(e) => {
                        log::warn!("Plugin registry: couldn't remove [{}]: {e}", path.display())
                    }
                }
            }
        }
    }

    /// Whether an upload is added to the installed package rather than
    /// replacing it: the same id and version, both with targets.
    fn merges(&self, existing: &Plugin, package: &Package) -> bool {
        existing
            .parsed_manifest()
            .is_some_and(|m| merge::mergeable(&m, &package.manifest))
    }

    /// Adds the targets of an upload (unpacked at `staged`) that the
    /// installed package of the same version lacks. Everything else must be
    /// the same (`flwrs_plugin::package::merge`), and a target both have must
    /// be identical, so nothing a node runs changes: the new targets' folders
    /// are moved into the installed folder and the manifest is rewritten, in
    /// place. The archive hash stays, so running nodes keep running; enabled
    /// scenes using the plugin are reloaded, for nodes that had no target here.
    async fn merge_targets(
        &self,
        existing: Plugin,
        mut package: Package,
        staged: &Path,
    ) -> Result<Plugin, ServiceError> {
        let installed = PathBuf::from(&existing.install_path);
        let installed_manifest: serde_json::Value = serde_json::from_str(&existing.manifest)
            .map_err(|e| ServiceError::Internal(format!("the installed manifest: {e}")))?;
        let upload_manifest: serde_json::Value = serde_json::from_str(&package.manifest_json)
            .map_err(|e| ServiceError::Internal(format!("the uploaded manifest: {e}")))?;
        let (a, b) = (installed.clone(), staged.to_path_buf());
        let shared = existing.is_shared();
        let (local_files, upload_files) = tokio::task::spawn_blocking(move || {
            let local = if shared { None } else { Some(listing(&a)?) };
            Ok::<_, std::io::Error>((local, listing(&b)?))
        })
        .await
        .map_err(|e| ServiceError::Internal(format!("listing task failed: {e}")))??;
        let installed_files = match local_files {
            Some(files) => files,
            // The shared store's index has every file's hash.
            None => crate::modules::shared_packages::listing(&existing.install_path)
                .await
                .map_err(shared_store)?,
        };
        let plan = merge::plan(
            &[
                merge::Input {
                    name: format!("the installed package ({})", existing.version),
                    manifest: installed_manifest,
                    files: installed_files,
                },
                merge::Input {
                    name: "the upload".into(),
                    manifest: upload_manifest,
                    files: upload_files,
                },
            ],
            &[],
        )
        .map_err(ServiceError::InvalidPackage)?;
        let added: Vec<merge::Planned> = plan.from_input(1).cloned().collect();
        if added.is_empty() {
            log::info!(
                "Plugin registry: [{}] {} already has every target of the upload",
                existing.id,
                existing.version
            );
            return Ok(existing);
        }
        package.manifest = serde_json::from_value(plan.manifest.clone())
            .map_err(|e| ServiceError::Internal(format!("the merged manifest: {e}")))?;
        package.manifest_json = plan.manifest.to_string();
        // Its probes are shared files: they run from the upload's folder.
        self.check_fit(&mut package, staged).await?;
        for warning in &package.warnings {
            log::warn!("Plugin registry: [{}]: {warning}", existing.id);
        }

        if shared {
            // A new entry in the shared store: the installed files, the
            // added targets' and the merged manifest.
            let pretty = serde_json::to_vec_pretty(&plan.manifest)
                .map_err(|e| ServiceError::Internal(e.to_string()))?;
            let dirs: Vec<String> = added.iter().map(|t| t.dir.clone()).collect();
            let install_path = crate::modules::shared_packages::publish_merge(
                &existing.install_path,
                staged,
                &dirs,
                pretty,
            )
            .await
            .map_err(shared_store)?;
            let new =
                NewPlugin::from_package(package, install_path, existing.archive_sha256.clone());
            // Merged into what was read above: refused if another merge or
            // upgrade (in a cluster: on another instance) got there first.
            let mut conn = self.conn().await?;
            let mut tx = conn.begin().await?;
            let now = tx.get_plugin(&existing.id).await?;
            if now.install_path != existing.install_path || now.version != existing.version {
                return Err(ServiceError::Changed(format!(
                    "plugin {} changed while the upload was being merged into it (another request, or another instance of the cluster): try again",
                    existing.id
                )));
            }
            let plugin = tx.update_plugin_package(&new).await?;
            tx.commit().await?;
            return self.merged(plugin, &added).await;
        }
        // Into place: the new targets' folders, then the manifest. Undone
        // if anything fails.
        let manifest_file = installed.join(flwrs_plugin::package::MANIFEST_FILE);
        let old_manifest = tokio::fs::read(&manifest_file).await?;
        let mut moved: Vec<PathBuf> = vec![];
        let result: Result<Plugin, ServiceError> = async {
            for t in &added {
                let (from, to) = (staged.join(&t.dir), installed.join(&t.dir));
                if to.exists() {
                    tokio::fs::remove_dir_all(&to).await?; // a leftover
                }
                if let Some(parent) = to.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::rename(&from, &to).await?;
                moved.push(to);
            }
            let pretty = serde_json::to_vec_pretty(&plan.manifest)
                .map_err(|e| ServiceError::Internal(e.to_string()))?;
            let new_file = installed.join(format!("{}.new", flwrs_plugin::package::MANIFEST_FILE));
            tokio::fs::write(&new_file, pretty).await?;
            tokio::fs::rename(&new_file, &manifest_file).await?;
            let new = NewPlugin::from_package(
                package,
                existing.install_path.clone(),
                existing.archive_sha256.clone(),
            );
            Ok(self.conn().await?.update_plugin_package(&new).await?)
        }
        .await;
        let plugin = match result {
            Ok(plugin) => plugin,
            Err(e) => {
                let _ = tokio::fs::write(&manifest_file, &old_manifest).await;
                for dir in &moved {
                    let _ = tokio::fs::remove_dir_all(dir).await;
                }
                return Err(e);
            }
        };
        self.merged(plugin, &added).await
    }

    /// After a target merge: enabled scenes using the plugin are reloaded
    /// (for nodes that had no target here).
    async fn merged(
        &self,
        plugin: Plugin,
        added: &[merge::Planned],
    ) -> Result<Plugin, ServiceError> {
        let scenes = self.conn().await?.enabled_scenes_using(&plugin.id).await?;
        for scene_id in &scenes {
            self.director.request_reload(scene_id);
        }
        log::info!(
            "Plugin registry: added target(s) {} to [{}] {}",
            added
                .iter()
                .map(|t| t.key.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            plugin.id,
            plugin.version
        );
        Ok(plugin)
    }

    /// Hashes and unpacks the upload into a fresh staging folder. Runs on a
    /// blocking thread (ZIP handling and hashing are synchronous). Whether
    /// this machine runs it is the caller's check (`check_fit`).
    async fn unpack(&self, upload: &Path) -> Result<(Package, PathBuf, String), ServiceError> {
        let staged = self.staging_dir().join(Ulid::generate().to_string());
        let (upload_path, dest, limits) = (upload.to_path_buf(), staged.clone(), self.limits());
        let result = async {
            let (package, sha) =
                tokio::task::spawn_blocking(move || -> Result<(Package, String), ServiceError> {
                    let sha = sha256::try_digest(upload_path.as_path())?;
                    let package =
                        package::extract_and_validate(&upload_path, &dest, &limits, None)?;
                    Ok((package, sha))
                })
                .await
                .map_err(|e| ServiceError::Internal(format!("unpack task failed: {e}")))??;
            Ok((package, sha))
        }
        .await;
        match result {
            Ok((package, sha)) => Ok((package, staged, sha)),
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&staged).await;
                Err(e)
            }
        }
    }

    /// Whether this machine runs the package: its capabilities, with the
    /// package's own probes run on top (from where it's staged). In a cluster
    /// another instance may be the one that runs it, so a misfit is a
    /// warning there.
    async fn check_fit(&self, package: &mut Package, staged: &Path) -> Result<(), ServiceError> {
        let manifest = &package.manifest;
        let caps = match &self.host {
            Some(host) => host.clone(),
            None if manifest.probes.is_empty() => crate::modules::capabilities::host(),
            None => {
                let (caps, warnings) =
                    crate::modules::capabilities::with_package_probes(manifest, staged).await;
                package.warnings.extend(warnings);
                caps
            }
        };
        let Err(no) = package.manifest.fit(&caps) else {
            return Ok(());
        };
        let message = match &package.manifest.targets {
            Some(_) => format!("no target of the package runs on this machine: {no}"),
            None => no.to_string(),
        };
        if crate::modules::cluster::enabled() {
            package
                .warnings
                .push(format!("this instance can't run the plugin: {message}"));
            Ok(())
        } else {
            Err(ServiceError::InvalidPackage(vec![message]))
        }
    }

    /// Re-validates every node using the plugin against the new package:
    /// local nodes' `launch_args` (schema, delivery, code), and every node's
    /// payload schemas when the package takes them from the node. With a
    /// configurator, it runs (from `staged`) for every local node first;
    /// their new configs are returned, to be stored with the upgrade. Nodes
    /// whose configurator already refused their settings are skipped
    /// (`already_refused`): they keep their settings and take the new version.
    async fn check_nodes_against(
        &self,
        package: &Package,
        staged: &Path,
    ) -> Result<(Vec<Reconfigured>, Vec<(String, String)>), ServiceError> {
        let mut conn = self.conn().await?;
        let mut nodes = conn.nodes_using(&package.manifest.id).await?;
        nodes.sort();
        if nodes.is_empty() {
            return Ok((vec![], nodes));
        }
        let configurator = package.manifest.configurator.is_some().then(|| {
            crate::modules::configurator::PackageRef {
                dir: staged.to_path_buf(),
                manifest: package.manifest.clone(),
                launch_args_schema: package.launch_args_schema.clone(),
                registered: None,
            }
        });
        // Where each node may run, for a configurator asking for machines.
        let mut selectors = HashMap::new();
        if package
            .manifest
            .configurator
            .as_ref()
            .is_some_and(|c| c.machines)
            && crate::modules::cluster::enabled()
        {
            let mut scenes: HashMap<String, Vec<Selector>> = HashMap::new();
            for used in conn
                .plugin_usage(std::slice::from_ref(&package.manifest.id))
                .await?
            {
                if used.draft_only {
                    continue;
                }
                if !scenes.contains_key(&used.scene_id) {
                    let scene = conn.get_scene(&used.scene_id).await?;
                    scenes.insert(used.scene_id.clone(), placement::selectors(&scene.groups));
                }
                selectors.insert(used.node_id, scenes[&used.scene_id].clone());
            }
        }
        let mut reconfigured = vec![];
        let rules = NodeRules::from_parts(
            package.manifest.clone(),
            &package.launch_args_schema,
            &package.in_schema,
            &package.out_schema,
        )
        .map_err(ServiceError::Internal)?;
        let mut problems = vec![];
        for (node_id, config) in nodes.clone() {
            let mut config: serde_json::Value = serde_json::from_str(&config).unwrap_or_default();
            let mut args = config
                .get("launch_args")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let remote = config.get("launch").and_then(|l| l.as_str()) == Some("remote");
            if !remote && package.manifest.is_remote_only() {
                problems.push(format!(
                    "node {node_id}: it's local, and a remote plugin definition has nothing to run here (make it remote first)"
                ));
                continue;
            }
            let mut errors = vec![];
            // A remote node runs it at its endpoint, if it has one.
            let endpoint: Option<crate::modules::node_config::RemoteConfigurator> = config
                .get("configurator")
                .and_then(|c| serde_json::from_value(c.clone()).ok());
            // Skipped: a node whose configurator already refused its settings
            // (unfinished work a disabled scene took from a draft). None of
            // its configured fields are set and the refusal is on record for
            // exactly these settings. It isn't run or checked again: it moves
            // to the new version as it is, and `check` keeps reporting it.
            if configurator.is_some()
                && (!remote || endpoint.is_some())
                && self
                    .already_refused(&mut *conn, &node_id, &args, &package.manifest)
                    .await?
            {
                log::info!(
                    "Plugin registry: upgrade of {}: node [{node_id}] skipped, its configurator already refused its settings",
                    package.manifest.id
                );
                continue;
            }
            if let Some(package_ref) = &configurator
                && (!remote || endpoint.is_some())
            {
                let Some(env) = self.configure_env.get() else {
                    return Err(ServiceError::Internal(
                        "configurators can't run: no uploads folder set".into(),
                    ));
                };
                let uploads = crate::modules::configurator::uploads(
                    &mut *conn,
                    Store::Live,
                    &env.files_dir,
                    &node_id,
                )
                .await?;
                let ran = match &endpoint {
                    None => {
                        crate::modules::configurator::run(
                            package_ref,
                            &args,
                            &node_id,
                            uploads,
                            &env.limits,
                            selectors.get(&node_id).map_or(&[], Vec::as_slice),
                        )
                        .await
                    }
                    #[cfg(feature = "remote")]
                    Some(endpoint) => {
                        crate::modules::configurator::run_remote(
                            package_ref,
                            endpoint,
                            &args,
                            &node_id,
                            uploads,
                            &env.limits,
                            &self.config.remote_configurator_urls,
                        )
                        .await
                    }
                    #[cfg(not(feature = "remote"))]
                    Some(_) => Err(vec!["remote nodes aren't supported by this build".into()]),
                };
                match ran {
                    Ok(configured) => {
                        args = configured.launch_args.clone();
                        config["launch_args"] = args.clone();
                        reconfigured.push(Reconfigured {
                            node_id: node_id.clone(),
                            config: config.to_string(),
                            configured,
                        });
                    }
                    Err(e) => {
                        problems.extend(
                            e.into_iter()
                                .map(|e| format!("node {node_id}: configurator: {e}")),
                        );
                        continue;
                    }
                }
            }
            if !remote {
                errors.extend(rules.validate_launch_args(&args));
                errors.extend(rules.code_problems(&args).unwrap_or_default());
            }
            if rules.has_node_schemas() {
                errors.extend(rules.node_schema_problems(&args));
            }
            problems.extend(errors.into_iter().map(|e| format!("node {node_id}: {e}")));
        }
        if problems.is_empty() {
            Ok((reconfigured, nodes))
        } else {
            Err(ServiceError::IncompatibleNodes(problems))
        }
    }

    /// Whether a node's configurator already refused its current settings:
    /// a refusal is recorded for them and none of the configured fields
    /// (the new manifest's) is set.
    async fn already_refused(
        &self,
        conn: &mut (impl Ops + ?Sized),
        node_id: &str,
        args: &serde_json::Value,
        manifest: &flwrs_plugin::package::Manifest,
    ) -> Result<bool, ServiceError> {
        let fields = manifest
            .configurator
            .as_ref()
            .map(|c| c.fields.as_slice())
            .unwrap_or_default();
        if fields.iter().any(|f| args.get(f.as_str()).is_some()) {
            return Ok(false);
        }
        Ok(crate::modules::configurator::warnings(conn, node_id, args)
            .await?
            .is_some_and(|notes| !notes.errors.is_empty()))
    }

    async fn conn(&self) -> Result<Box<dyn Ops>, ServiceError> {
        Ok(self.db.conn_on(Topic::Plugins).await?)
    }
}

/// A package folder's files (path → SHA-256), the manifest left out.
fn listing(root: &Path) -> std::io::Result<merge::Listing> {
    let mut files = merge::Listing::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(std::io::Error::other)?
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                if rel != flwrs_plugin::package::MANIFEST_FILE {
                    files.insert(rel, sha256::try_digest(path.as_path())?);
                }
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::modules::plugin::package::tests::valid_package;

    pub(crate) struct Fixture {
        pub dir: tempfile::TempDir,
        pub service: &'static Service,
        /// Drops a database server's test schema when the test ends.
        pub _db: flwrs_core::testing::Cleanup,
        pub director: tokio::sync::Mutex<
            tokio::sync::mpsc::Receiver<crate::modules::director::handle::DirectorCommand>,
        >,
    }

    pub(crate) async fn fixture(config: impl FnOnce(&mut PluginsConfig)) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let (db, cleanup) = crate::db::test_db(&dir.path().join("main.db")).await;
        let mut cfg = PluginsConfig {
            dir: dir.path().join("plugins"),
            ..PluginsConfig::default()
        };
        config(&mut cfg);
        let (director, rx) = DirectorHandle::channel();
        let service: &'static Service = Box::leak(Box::new(Service::with_host(
            db,
            cfg,
            crate::modules::plugin::package::tests::host(),
            director,
        )));
        service.prepare_dirs().await.unwrap();
        Fixture {
            dir,
            service,
            _db: cleanup,
            director: tokio::sync::Mutex::new(rx),
        }
    }

    impl Fixture {
        pub(crate) fn upload(&self, id: &str, version: &str) -> PathBuf {
            let path = self.service.new_upload_path();
            valid_package(&path, id, version);
            path
        }

        async fn add_node(&self, node_id: &str, plugin_id: &str, config: &str) {
            let db = self.service.db.raw();
            // Written for every backend: no upsert syntax they all share.
            let scenes = db
                .query_i64(
                    "SELECT COUNT(*) FROM scenes WHERE id = 's1'",
                    flwrs_core::sqlite::args![],
                )
                .await
                .unwrap();
            if scenes == 0 {
                db.execute(
                    "INSERT INTO scenes (id, name) VALUES ('s1', 'scene')",
                    flwrs_core::sqlite::args![],
                )
                .await
                .unwrap();
            }
            db.execute(
                "INSERT INTO scene_nodes (id, scene_id, type, plugin_id, config) VALUES (?1, 's1', 'SINK', ?2, ?3)",
                flwrs_core::sqlite::args![node_id, plugin_id, config],
            )
            .await
            .unwrap();
        }
    }

    /// A version 3 package of plugin `v3` 1.0.0 with these targets
    /// (key, os, its program's contents) and a readme.
    pub(crate) fn targets_package(path: &Path, targets: &[(&str, &str, &str)], readme: &str) {
        use crate::modules::plugin::package::tests::{IN_SCHEMA, Item, build_zip};
        let entries: Vec<String> = targets
            .iter()
            .map(|(key, os, _)| {
                format!(
                    r#"{{"key": "{key}", "dir": "targets/{key}", "requires": {{"os": "{os}", "arch": "testarch"}}}}"#
                )
            })
            .collect();
        let manifest = format!(
            r#"{{"manifest_version": 3, "id": "v3", "name": "Targets", "version": "1.0.0", "type": "SINK",
                "executable": "bin/run", "payload_schemas": {{"in": "schema/in.json"}},
                "targets": [{}]}}"#,
            entries.join(", ")
        );
        let programs: Vec<(String, &str)> = targets
            .iter()
            .map(|(key, _, program)| (format!("targets/{key}/bin/run"), *program))
            .collect();
        let mut items = vec![
            Item::File("manifest.json", manifest.as_bytes()),
            Item::File("schema/in.json", IN_SCHEMA.as_bytes()),
            Item::File("README.md", readme.as_bytes()),
        ];
        for (name, program) in &programs {
            items.push(Item::File(name, program.as_bytes()));
        }
        build_zip(path, &items);
    }

    #[tokio::test]
    async fn same_version_uploads_add_their_targets() {
        let f = fixture(|_| {}).await;
        let upload = |targets: &[(&str, &str, &str)], readme: &str| {
            let path = f.service.new_upload_path();
            targets_package(&path, targets, readme);
            path
        };
        let here = ("here", "testos", "#!/bin/sh\necho here\n");
        let away = ("away", "otheros", "#!/bin/sh\necho away\n");
        let first = f.service.install(&upload(&[here], "docs")).await.unwrap();

        // Another target of the same version: added, by install or upgrade.
        let merged = f.service.install(&upload(&[away], "docs")).await.unwrap();
        let manifest = merged.parsed_manifest().unwrap();
        let keys: Vec<_> = manifest
            .targets
            .iter()
            .flatten()
            .map(|t| t.key.as_str())
            .collect();
        assert_eq!(keys, ["here", "away"], "the installed ones first");
        assert_eq!(merged.install_path, first.install_path, "in place");
        assert_eq!(
            merged.archive_sha256, first.archive_sha256,
            "nodes keep running"
        );
        let installed = Path::new(&merged.install_path);
        assert!(installed.join("targets/away/bin/run").is_file());
        let on_disk: Manifest =
            serde_json::from_slice(&std::fs::read(installed.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk.targets, manifest.targets);
        // Both again: nothing new.
        let again = f
            .service
            .upgrade("v3", &upload(&[here, away], "docs"))
            .await
            .unwrap();
        assert_eq!(again.manifest, merged.manifest);

        // A target that differs, or shared files that do: refused, nothing changed.
        let changed = ("away", "otheros", "#!/bin/sh\necho rebuilt\n");
        let err = f.service.upgrade("v3", &upload(&[changed], "docs")).await;
        let Err(ServiceError::InvalidPackage(problems)) = err else {
            panic!("{err:?}")
        };
        assert!(
            problems.join(" ").contains("target \"away\" differs"),
            "{problems:?}"
        );
        let third = ("third", "thirdos", "#!/bin/sh\n");
        let err = f.service.install(&upload(&[third], "other docs")).await;
        let Err(ServiceError::InvalidPackage(problems)) = err else {
            panic!("{err:?}")
        };
        assert!(problems.join(" ").contains("README.md"), "{problems:?}");
        assert!(!installed.join("targets/third").exists());
        assert_eq!(f.service.get("v3").await.unwrap().manifest, merged.manifest);
        // No leftovers in staging.
        assert_eq!(
            std::fs::read_dir(f.service.staging_dir()).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn install_get_list_and_files() {
        let f = fixture(|_| {}).await;
        let upload = f.upload("test-sink", "1.0.0");
        let plugin = f.service.install(&upload).await.unwrap();
        assert_eq!(
            (
                plugin.id.as_str(),
                plugin.plugin_type.as_str(),
                plugin.version.as_str()
            ),
            ("test-sink", "SINK", "1.0.0")
        );
        assert!(f.service.is_installed(&plugin));
        assert!(
            f.dir
                .path()
                .join("plugins/test-sink/1.0.0/bin/run")
                .is_file()
        );
        assert!(!upload.exists(), "upload file removed");
        // The upload, and the node types built into the server.
        assert_eq!(
            f.service.list().await.unwrap().len(),
            1 + crate::modules::builtin::builtins().len()
        );
        assert!(f.service.check_installations().await.unwrap().is_empty());
        // staging is left clean
        assert_eq!(
            std::fs::read_dir(f.dir.path().join("plugins/.staging"))
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn duplicate_install_is_rejected_and_leaves_no_files() {
        let f = fixture(|_| {}).await;
        f.service
            .install(&f.upload("test-sink", "1.0.0"))
            .await
            .unwrap();
        let err = f
            .service
            .install(&f.upload("test-sink", "1.0.1"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::AlreadyExists(id) if id == "test-sink"));
        assert_eq!(f.service.get("test-sink").await.unwrap().version, "1.0.0");
        assert_eq!(
            std::fs::read_dir(f.dir.path().join("plugins/.staging"))
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn invalid_upload_is_rejected() {
        let f = fixture(|_| {}).await;
        let path = f.service.new_upload_path();
        std::fs::write(&path, b"not a zip").unwrap();
        let err = f.service.install(&path).await.unwrap_err();
        assert!(matches!(err, ServiceError::InvalidPackage(e) if e[0].contains("not a valid ZIP")));
        assert!(
            f.service
                .list()
                .await
                .unwrap()
                .iter()
                .all(|p| crate::modules::builtin::is_builtin(&p.id)),
            "nothing installed"
        );
    }

    #[tokio::test]
    async fn upgrade_replaces_the_package() {
        let f = fixture(|_| {}).await;
        let first = f
            .service
            .install(&f.upload("test-sink", "1.0.0"))
            .await
            .unwrap();
        f.add_node("n1", "test-sink", r#"{"launch_args": {"timeout": 5}}"#)
            .await;
        let upgraded = f
            .service
            .upgrade("test-sink", &f.upload("test-sink", "1.1.0"))
            .await
            .unwrap();
        assert_eq!(upgraded.version, "1.1.0");
        assert_eq!(upgraded.create_time, first.create_time);
        assert!(f.service.is_installed(&upgraded));
        assert_eq!(
            std::fs::read_dir(f.dir.path().join("plugins/.trash"))
                .unwrap()
                .count(),
            0
        );
        // each version has its own folder; the replaced one stays until the
        // next start, which removes it
        let plugins = f.dir.path().join("plugins/test-sink");
        assert!(plugins.join("1.1.0/bin/run").is_file());
        assert!(plugins.join("1.0.0/bin/run").is_file());
        assert!(f.service.check_installations().await.unwrap().is_empty());
        assert!(!plugins.join("1.0.0").exists());
        // the same version again replaces its folder in place
        let again = f
            .service
            .upgrade("test-sink", &f.upload("test-sink", "1.1.0"))
            .await
            .unwrap();
        assert_eq!(again.install_path, upgraded.install_path);
        assert!(f.service.is_installed(&again));
        // delete removes every version
        f.service.delete("test-sink").await.unwrap_err(); // n1 uses it
    }

    #[tokio::test]
    async fn upgrade_reloads_enabled_scenes_using_the_plugin() {
        use crate::modules::director::handle::DirectorCommand;
        let f = fixture(|_| {}).await;
        f.service
            .install(&f.upload("test-sink", "1.0.0"))
            .await
            .unwrap();
        f.add_node("n1", "test-sink", "{}").await; // scene s1, disabled
        f.service
            .upgrade("test-sink", &f.upload("test-sink", "1.0.1"))
            .await
            .unwrap();
        assert!(
            f.director.lock().await.try_recv().is_err(),
            "disabled scene isn't reloaded"
        );

        let db = f.service.db.raw();
        db.execute(
            "UPDATE scenes SET enabled = TRUE",
            flwrs_core::sqlite::args![],
        )
        .await
        .unwrap();
        f.service
            .upgrade("test-sink", &f.upload("test-sink", "1.0.2"))
            .await
            .unwrap();
        match f.director.lock().await.try_recv() {
            Ok(DirectorCommand::Reload { scene_id, .. }) => assert_eq!(scene_id, "s1"),
            other => panic!("expected a reload, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn upgrade_blocked_by_invalid_node_or_id_change() {
        let f = fixture(|_| {}).await;
        f.service
            .install(&f.upload("test-sink", "1.0.0"))
            .await
            .unwrap();
        // valid under no schema, but the package's schema rejects unknown keys
        f.add_node("n1", "test-sink", r#"{"launch_args": {"unknown": 1}}"#)
            .await;
        let err = f
            .service
            .upgrade("test-sink", &f.upload("test-sink", "2.0.0"))
            .await
            .unwrap_err();
        match err {
            ServiceError::IncompatibleNodes(problems) => {
                assert!(
                    problems.iter().all(|p| p.starts_with("node n1:")),
                    "{problems:?}"
                )
            }
            other => panic!("expected IncompatibleNodes, got {other:?}"),
        }
        assert_eq!(f.service.get("test-sink").await.unwrap().version, "1.0.0");

        let err = f
            .service
            .upgrade("test-sink", &f.upload("other-id", "2.0.0"))
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::InvalidPackage(e) if e[0].contains("doesn't match")));
        assert!(matches!(
            f.service
                .upgrade("missing", &f.upload("missing", "1.0.0"))
                .await
                .unwrap_err(),
            ServiceError::NotFound
        ));
    }

    #[tokio::test]
    async fn delete_blocked_while_used_then_allowed() {
        let f = fixture(|_| {}).await;
        f.service
            .install(&f.upload("test-sink", "1.0.0"))
            .await
            .unwrap();
        f.add_node("n1", "test-sink", "{}").await;
        let err = f.service.delete("test-sink").await.unwrap_err();
        assert!(matches!(err, ServiceError::InUse(nodes) if nodes == ["n1"]));

        let db = f.service.db.raw();
        db.execute("DELETE FROM scene_nodes", flwrs_core::sqlite::args![])
            .await
            .unwrap();
        f.service.delete("test-sink").await.unwrap();
        assert!(matches!(
            f.service.get("test-sink").await.unwrap_err(),
            ServiceError::NotFound
        ));
        assert!(!f.dir.path().join("plugins/test-sink").exists());
        assert!(matches!(
            f.service.delete("test-sink").await.unwrap_err(),
            ServiceError::NotFound
        ));
    }

    #[tokio::test]
    async fn startup_check_reports_missing_files() {
        let f = fixture(|_| {}).await;
        let plugin = f
            .service
            .install(&f.upload("test-sink", "1.0.0"))
            .await
            .unwrap();
        std::fs::remove_dir_all(&plugin.install_path).unwrap();
        assert_eq!(
            f.service.check_installations().await.unwrap(),
            ["test-sink"]
        );
    }

    #[tokio::test]
    async fn a_definition_fits_only_remote_nodes() {
        let f = fixture(|_| {}).await;
        let def = |version: &str| -> crate::modules::plugin::definition::Definition {
            serde_json::from_value(serde_json::json!({
                "manifest": {"manifest_version": 2, "id": "far", "name": "Far", "version": version,
                             "type": "SINK", "launch": "remote", "payload_schemas": {"in": "in.json"}},
                "files": {"in.json": {"json": {"fields": [{"key": "a", "type": "STRING"}]}}}
            }))
            .unwrap()
        };
        let plugin = f.service.register_definition(&def("1.0.0")).await.unwrap();
        assert!(f.service.is_installed(&plugin));
        f.add_node("n-remote", "far", r#"{"launch": "remote"}"#)
            .await;
        f.service
            .replace_definition("far", &def("1.1.0"))
            .await
            .unwrap();
        f.add_node("n-local", "far", "{}").await;
        match f.service.replace_definition("far", &def("1.2.0")).await {
            Err(ServiceError::IncompatibleNodes(problems)) => {
                assert_eq!(problems.len(), 1, "{problems:?}");
                assert!(problems[0].starts_with("node n-local"), "{problems:?}");
            }
            other => panic!("{other:?}"),
        }
        // Exported, it's a package any server takes.
        let (name, zip) = f.service.export_definition("far").await.unwrap();
        assert_eq!(name, "far-1.1.0.zip");
        let upload = f.service.new_upload_path();
        std::fs::write(&upload, &zip).unwrap();
        let other = fixture(|_| {}).await;
        let path = other.service.new_upload_path();
        std::fs::rename(&upload, &path).unwrap();
        let copy = other.service.install(&path).await.unwrap();
        assert_eq!((copy.id.as_str(), copy.version.as_str()), ("far", "1.1.0"));
        assert!(copy.parsed_manifest().unwrap().is_remote_only());
        // A package isn't replaced by a definition.
        f.service.install(&f.upload("pkg", "1.0.0")).await.unwrap();
        assert!(matches!(
            f.service.replace_definition("pkg", &def("1.0.0")).await,
            Err(ServiceError::InvalidPackage(_))
        ));
    }
}
