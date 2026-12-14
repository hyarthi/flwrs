use super::config::PluginsConfig;
use super::manifest::{self, Manifest};
use super::node_rules::NodeRules;
use super::package::{self, Limits, Package, PackageError};
use crate::modules::changes::ChangeLock;
use crate::modules::director::DirectorHandle;
use crate::modules::scene::service::Store;
use crate::storage::{MainStore, Ops, StoreError};
use chrono::Local;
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
    fn from_package(p: Package, install_path: &Path, archive_sha256: String) -> Self {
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
            install_path: install_path.to_string_lossy().into_owned(),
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
}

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
    platform: String,
    /// Told to reload enabled scenes after a plugin upgrade.
    director: DirectorHandle,
    /// Serializes registry changes, so folder swaps and DB writes never interleave.
    lock: ChangeLock,
    /// Where uploads are and a configurator's limits (set by the scene
    /// service at start-up): an upgrade runs the new package's configurator.
    configure_env: std::sync::OnceLock<crate::modules::configurator::Env>,
    /// `[director] spill_default` and `plugin_threads` (set at start-up), for
    /// the node defaults the API shows; unset (tests): off and none.
    node_server_defaults: std::sync::OnceLock<(bool, Option<u32>, String)>,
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
        Self::with_platform(db, config, manifest::current_platform(), director)
    }

    pub(crate) fn with_platform(
        db: &'static dyn MainStore,
        config: PluginsConfig,
        platform: String,
        director: DirectorHandle,
    ) -> Self {
        Self {
            db,
            config,
            platform,
            director,
            lock: ChangeLock::new(),
            configure_env: std::sync::OnceLock::new(),
            node_server_defaults: std::sync::OnceLock::new(),
        }
    }

    /// Where uploads are and a configurator's limits; set once at start-up.
    pub(crate) fn set_configure_env(&self, env: crate::modules::configurator::Env) {
        let _ = self.configure_env.set(env);
    }

    /// The server's part of a node's run-time defaults: `[director]
    /// spill_default`, `plugin_threads` and `queue_store`.
    pub(crate) fn set_node_server_defaults(
        &self,
        spill_default: bool,
        plugin_threads: Option<u32>,
        queue_store: String,
    ) {
        let _ = self
            .node_server_defaults
            .set((spill_default, plugin_threads, queue_store));
    }

    /// `[director] plugin_threads`.
    pub(crate) fn server_plugin_threads(&self) -> Option<u32> {
        self.node_server_defaults.get().and_then(|d| d.1)
    }

    /// What a node of this plugin gets for each run-time setting it leaves
    /// out (`supervisor::spec::node_defaults`).
    pub(crate) fn node_defaults(&self, manifest: Option<&Manifest>) -> serde_json::Value {
        let (spill, threads, store) = self.node_server_defaults.get().cloned().unwrap_or((
            false,
            None,
            flwrs_core::store::BUILT_IN.to_string(),
        ));
        let defaults = manifest
            .and_then(|m| crate::modules::supervisor::runtime_defaults(m).ok())
            .unwrap_or_default();
        crate::modules::supervisor::node_defaults(&defaults, spill, threads, &store)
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

    pub(crate) async fn get(&self, id: &str) -> Result<Plugin, ServiceError> {
        if let Some(builtin) = crate::modules::builtin::builtin(id) {
            return Ok(builtin);
        }
        let mut conn = self.conn().await?;
        Ok(conn.get_plugin(id).await?)
    }

    pub(crate) async fn list(&self) -> Result<Vec<Plugin>, ServiceError> {
        let mut conn = self.conn().await?;
        let mut plugins = conn.list_plugins().await?;
        plugins.extend(crate::modules::builtin::builtins());
        Ok(plugins)
    }

    /// Whether the plugin's folder and executable (a remote plugin
    /// definition: its manifest) are present on disk.
    pub(crate) fn is_installed(&self, plugin: &Plugin) -> bool {
        if crate::modules::builtin::is_builtin(&plugin.id) {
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
        let dir = PathBuf::from(&plugin.install_path);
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
        let (package, staged, sha) = self.unpack(upload).await?;
        let mut staged_cleanup = Cleanup(Some(staged.clone()));

        let id = package.manifest.id.clone();
        match self.get(&id).await {
            Ok(_) => return Err(ServiceError::AlreadyExists(id)),
            Err(ServiceError::NotFound) => {}
            Err(e) => return Err(e),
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

        let new = NewPlugin::from_package(package, &target, sha);
        let mut conn = self.conn().await?;
        let plugin = match conn.insert_plugin(&new).await {
            Ok(p) => p,
            Err(e) => {
                return Err(match ServiceError::from(e) {
                    ServiceError::AlreadyExists(_) => ServiceError::AlreadyExists(id),
                    other => other,
                });
            }
        };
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
        let (package, staged, sha) = self.unpack(upload).await?;
        let _staged_cleanup = Cleanup(Some(staged.clone()));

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
        let reconfigured = self.check_nodes_against(&package, &staged).await?;

        // A new version goes into its own folder; the old one stays until
        // the next start (running nodes may still use it). The same version
        // again swaps folders: current → trash, staged → current. Undo on failure.
        let target = self.install_dir(id, &package.manifest.version);
        let same_folder = Path::new(&existing.install_path) == target;
        if !same_folder && target.exists() {
            tokio::fs::remove_dir_all(&target).await?; // a leftover
        }
        tokio::fs::create_dir_all(self.plugin_dir(id)).await?;
        let parked = self.trash_dir().join(format!("{id}-{}", Ulid::generate()));
        let had_folder = same_folder && target.exists();
        if had_folder {
            tokio::fs::rename(&target, &parked).await?;
        }
        if let Err(e) = tokio::fs::rename(&staged, &target).await {
            if had_folder {
                let _ = tokio::fs::rename(&parked, &target).await;
            }
            return Err(e.into());
        }
        let new = NewPlugin::from_package(package, &target, sha);
        let mut conn = self.conn().await?;
        let plugin = match conn.update_plugin_package(&new).await {
            Ok(p) => p,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&target).await;
                if had_folder {
                    let _ = tokio::fs::rename(&parked, &target).await;
                }
                return Err(e.into());
            }
        };
        // The nodes now follow the new version (and its configurator's results).
        let mut tx = conn.begin().await?;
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

    /// Hashes and unpacks the upload into a fresh staging folder. Runs on a
    /// blocking thread (ZIP handling and hashing are synchronous).
    async fn unpack(&self, upload: &Path) -> Result<(Package, PathBuf, String), ServiceError> {
        let staged = self.staging_dir().join(Ulid::generate().to_string());
        let (upload, dest, limits, platform) = (
            upload.to_path_buf(),
            staged.clone(),
            self.limits(),
            self.platform.clone(),
        );
        let result =
            tokio::task::spawn_blocking(move || -> Result<(Package, String), ServiceError> {
                let sha = sha256::try_digest(upload.as_path())?;
                let package = package::extract_and_validate(&upload, &dest, &limits, &platform)?;
                Ok((package, sha))
            })
            .await
            .map_err(|e| ServiceError::Internal(format!("unpack task failed: {e}")))?;
        match result {
            Ok((package, sha)) => Ok((package, staged, sha)),
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&staged).await;
                Err(e)
            }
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
    ) -> Result<Vec<Reconfigured>, ServiceError> {
        let mut conn = self.conn().await?;
        let nodes = conn.nodes_using(&package.manifest.id).await?;
        if nodes.is_empty() {
            return Ok(vec![]);
        }
        let configurator = package.manifest.configurator.is_some().then(|| {
            crate::modules::configurator::PackageRef {
                dir: staged.to_path_buf(),
                manifest: package.manifest.clone(),
                launch_args_schema: package.launch_args_schema.clone(),
            }
        });
        let mut reconfigured = vec![];
        let rules = NodeRules::from_parts(
            package.manifest.clone(),
            &package.launch_args_schema,
            &package.in_schema,
            &package.out_schema,
        )
        .map_err(ServiceError::Internal)?;
        let mut problems = vec![];
        for (node_id, config) in nodes {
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
            Ok(reconfigured)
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
        Ok(self.db.conn().await?)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::modules::plugin::package::tests::{PLATFORM, valid_package};

    pub(crate) struct Fixture {
        pub dir: tempfile::TempDir,
        pub service: &'static Service,
        pub director: tokio::sync::Mutex<
            tokio::sync::mpsc::Receiver<crate::modules::director::handle::DirectorCommand>,
        >,
    }

    pub(crate) async fn fixture(config: impl FnOnce(&mut PluginsConfig)) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::test_db(&dir.path().join("main.db")).await;
        let mut cfg = PluginsConfig {
            dir: dir.path().join("plugins"),
            ..PluginsConfig::default()
        };
        config(&mut cfg);
        let (director, rx) = DirectorHandle::channel();
        let service: &'static Service = Box::leak(Box::new(Service::with_platform(
            db,
            cfg,
            PLATFORM.to_string(),
            director,
        )));
        service.prepare_dirs().await.unwrap();
        Fixture {
            dir,
            service,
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
