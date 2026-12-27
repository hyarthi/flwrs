//! Nodes' state kept on the server (capability `STATE`, manifest `state`):
//! a keyed store per node, in a store every instance of a cluster shares, so
//! the state follows the node when its scene moves.
//!
//! Each node has tables of its own (the kit's `state` module: `_state`,
//! `_outbox`, `_meta` with its totals and fence), so one node's load never
//! contends with another's. SQLite: a file per node,
//! `<[plugins] state_dir>/<plugin id>/<node prefix>.db`; Postgres / MySQL: a
//! schema (database) per plugin type, `<[plugins] state_schema_prefix>_<id>`,
//! holding each node's tables and a `nodes` registry (scene, node, prefix).
//!
//! In cluster mode a node's commits are fenced by its scene's lease epoch:
//! its first request raises the node's fence, and each commit checks it under
//! the node's row lock, so a previous owner's commits are refused (`FENCED`)
//! once the new owner has started.

#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;
mod sqlite;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use flwrs_core::store::{StoreConfig, StoreError, Stores};
use flwrs_plugin::plugin::state::{MAX_KEY_BYTES, MAX_SCAN, MAX_VALUE_BYTES};
use flwrs_plugin::schema::protocol::{
    StateCommit, StateEntry, StateGet, StateOptions, StateOutbox, StateResult, StateScan,
    state_status::Enum as Status,
};
pub(crate) use flwrs_plugin_kit::state::{Commit, Committed, Fence, Limits, Page, Rules, Tables};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Outbox records a node keeps when its plugin doesn't say.
pub(crate) const DEFAULT_OUTBOX_WINDOW: u64 = flwrs_plugin::plugin::state::DEFAULT_OUTBOX_WINDOW;

/// Whose state.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct NodeKey {
    pub plugin_id: String,
    pub scene_id: String,
    pub node_id: String,
}

impl NodeKey {
    /// The prefix of the node's tables.
    pub(crate) fn prefix(&self) -> String {
        Tables::node_prefix(&format!("{}/{}", self.scene_id, self.node_id))
    }
}

/// After a claim of `slots`: refused if one stands higher than ours.
pub(crate) fn slots_claimed(
    scene: &str,
    slots: &[(u32, i64)],
    now: &[(u32, i64)],
) -> Result<(), StoreError> {
    for (slot, ours) in slots {
        let theirs = now.iter().find(|(s, _)| s == slot).map_or(0, |(_, e)| *e);
        if theirs != *ours {
            return Err(fenced(scene, *ours, theirs));
        }
    }
    Ok(())
}

/// The fence message: another instance's epoch.
pub(crate) fn fenced(scene: &str, ours: i64, theirs: i64) -> StoreError {
    StoreError::Fenced(format!(
        "scene {scene}'s state is written under lease epoch {theirs} now, this instance's is {ours}: \
         the scene runs on another instance"
    ))
}

/// A place in a store for the state of plugins' nodes, each node's apart.
#[async_trait]
pub(crate) trait StateStore: Send + Sync {
    fn describe(&self) -> String;

    /// Raises the fences of the node's `slots` to their epochs (a
    /// partitioned scene's), or refuses if one stands higher.
    async fn claim_slots(&self, node: &NodeKey, slots: &[(u32, i64)]) -> Result<(), StoreError>;

    /// Raises the node's fence to `epoch`, or refuses a lower one
    /// ([`StoreError::Fenced`]).
    async fn claim(&self, node: &NodeKey, epoch: i64) -> Result<(), StoreError>;

    /// The node's unexpired values of `keys`.
    async fn get(
        &self,
        node: &NodeKey,
        keys: &[String],
        now: i64,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError>;

    /// The node's unexpired entries with `from <= key < to` (`to` empty: no
    /// bound), in key order, at most `limit`.
    async fn scan(
        &self,
        node: &NodeKey,
        from: &str,
        to: &str,
        limit: u32,
        now: i64,
    ) -> Result<Page, StoreError>;

    /// The data of the node's outbox record `id`, written at or after
    /// `oldest`.
    async fn outbox(
        &self,
        node: &NodeKey,
        id: &str,
        oldest: i64,
    ) -> Result<Option<Vec<u8>>, StoreError>;

    /// Applies `commit` at once, or nothing; with `fence`, only while the
    /// node's fence stands at it.
    async fn commit(
        &self,
        node: &NodeKey,
        fence: Option<Fence>,
        commit: &Commit,
        rules: &Rules,
        now: i64,
    ) -> Result<Committed, StoreError>;

    /// The plugin types with a place in this store.
    async fn plugins(&self) -> Result<Vec<String>, StoreError>;

    /// The nodes with state kept for `plugin`, as (scene, node).
    async fn nodes(&self, plugin: &str) -> Result<Vec<(String, String)>, StoreError>;

    /// Drops what's kept for these nodes of `plugin` (scene, node).
    async fn drop_nodes(&self, plugin: &str, nodes: &[(String, String)]) -> Result<(), StoreError>;

    /// Drops `plugin`'s keys expired by `now`, every node's; how many.
    async fn sweep(&self, plugin: &str, now: i64) -> Result<u64, StoreError>;
}

/// Drops the state of nodes no scene has any more (`live`: scene → its
/// nodes).
pub(crate) async fn collect(
    store: &dyn StateStore,
    live: &HashMap<String, HashSet<String>>,
) -> Result<(), StoreError> {
    for plugin in store.plugins().await? {
        let gone: Vec<(String, String)> = store
            .nodes(&plugin)
            .await?
            .into_iter()
            .filter(|(scene, node)| !live.get(scene).is_some_and(|nodes| nodes.contains(node)))
            .collect();
        if !gone.is_empty() {
            store.drop_nodes(&plugin, &gone).await?;
        }
    }
    Ok(())
}

/// Tests: a SQLite store in `dir`.
#[cfg(test)]
pub(crate) fn sqlite_at(dir: std::path::PathBuf) -> Arc<dyn StateStore> {
    Arc::new(sqlite::SqliteState::new(dir))
}

/// [`collect`] on the server's store, its outcome logged.
pub(crate) async fn collect_logged(live: &HashMap<String, HashSet<String>>) {
    let Some(settings) = settings() else {
        return;
    };
    if let Err(err) = collect(&*settings.store, live).await {
        log::warn!(
            "Plugin state: couldn't drop the state of gone nodes ({}): {err}",
            settings.store.describe()
        );
    }
}

/// How often expired keys are swept.
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Sweeps expired keys of every plugin type every [`SWEEP_EVERY`]: on a
/// single server, or on the cluster's assigner.
pub(crate) async fn sweep_now_and_then(stop: tokio_util::sync::CancellationToken) {
    let Some(settings) = settings() else {
        return;
    };
    let mut every = tokio::time::interval(SWEEP_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = every.tick() => {}
        }
        if crate::modules::cluster::enabled() && !crate::modules::cluster::is_assigner() {
            continue;
        }
        let plugins = match settings.store.plugins().await {
            Ok(plugins) => plugins,
            Err(err) => {
                log::debug!("Plugin state: can't list the plugins' state: {err}");
                continue;
            }
        };
        for plugin in plugins {
            match settings.store.sweep(&plugin, now_ms()).await {
                Ok(0) => {}
                Ok(n) => log::debug!("Plugin state: {plugin}: {n} expired key(s) dropped"),
                Err(err) => log::debug!("Plugin state: {plugin}: couldn't sweep: {err}"),
            }
        }
    }
}

/// The schema (database) name of `plugin`'s state: `<prefix>_<id>`, cut to
/// 63 bytes with a hash of the whole when longer.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "only database stores name schemas")
)]
pub(crate) fn schema_name(prefix: &str, plugin: &str) -> String {
    let name = format!("{prefix}_{plugin}");
    if name.len() <= 63 {
        return name;
    }
    let digest = sha256::digest(name.as_str());
    format!("{}_{}", &name[..63 - 9], &digest[..8])
}

/// The plugin a schema of this prefix holds (the id it was named after),
/// when it's whole.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "only database stores name schemas")
)]
pub(crate) fn plugin_of(prefix: &str, schema: &str) -> Option<String> {
    let id = schema.strip_prefix(prefix)?.strip_prefix('_')?;
    flwrs_plugin::package::is_valid_id(id).then(|| id.to_string())
}

/// The server's state store, as `[plugins]` configures it.
pub(crate) struct Settings {
    pub store: Arc<dyn StateStore>,
    pub limits: Limits,
}

static SETTINGS: OnceLock<Option<Settings>> = OnceLock::new();

/// Opens the state store `[plugins] state_store` names (else `[director]
/// queue_store`'s). Cluster mode refuses SQLite stores. Runs at start-up;
/// an error stops it.
pub(crate) fn init(
    stores: &Stores,
    config: &crate::modules::plugin::config::PluginsConfig,
    queue_store: &str,
    shared_only: bool,
) -> Result<(), String> {
    let settings = build(stores, config, queue_store, shared_only)?;
    let _ = SETTINGS.set(Some(settings));
    Ok(())
}

/// The server's state store (none before [`init`], e.g. in tests).
pub(crate) fn settings() -> Option<&'static Settings> {
    SETTINGS.get().and_then(Option::as_ref)
}

pub(crate) fn build(
    stores: &Stores,
    config: &crate::modules::plugin::config::PluginsConfig,
    queue_store: &str,
    shared_only: bool,
) -> Result<Settings, String> {
    let name = config.state_store.as_deref().unwrap_or(queue_store);
    let what = if config.state_store.is_some() {
        "[plugins] state_store"
    } else {
        "[plugins] state_store (unset: [director] spill_queue_store's, else queue_store's)"
    };
    let store: Arc<dyn StateStore> = match stores.get(name).map_err(|e| format!("{what}: {e}"))? {
        StoreConfig::Sqlite(_) if shared_only => {
            return Err(format!(
                "{what}: store \"{name}\" is a SQLite store: cluster mode needs stores every instance shares (Postgres, MySQL / MariaDB)"
            ));
        }
        StoreConfig::Sqlite(sqlite) => {
            Arc::new(sqlite::SqliteState::new(sqlite.resolve(&config.state_dir)))
        }
        StoreConfig::Nats(_) | StoreConfig::Kafka(_) => {
            return Err(format!(
                "{what}: store \"{name}\" is a message broker: it holds node queues only"
            ));
        }
        #[cfg(feature = "postgres")]
        StoreConfig::Postgres(pg) => Arc::new(postgres::PostgresState::new(
            pg.clone(),
            &config.state_schema_prefix,
        )?),
        #[cfg(feature = "mysql")]
        StoreConfig::Mysql(my) => Arc::new(mysql::MysqlState::new(
            my.clone(),
            &config.state_schema_prefix,
        )?),
        #[allow(unreachable_patterns, reason = "without the postgres / mysql features")]
        _ => {
            return Err(format!(
                "{what}: store \"{name}\" needs a backend this build doesn't have"
            ));
        }
    };
    Ok(Settings {
        store,
        limits: Limits {
            max_keys: config.state_max_keys,
            max_bytes: config.state_max_bytes,
        },
    })
}

/// Checks a state schema prefix: a plain identifier.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "only database stores name schemas")
)]
pub(crate) fn valid_prefix(prefix: &str) -> Result<(), String> {
    let ok = !prefix.is_empty()
        && prefix.len() <= 40
        && prefix
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && prefix
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "[plugins] state_schema_prefix {prefix:?}: 1-40 lower-case letters, digits and underscores"
        ))
    }
}

/// Milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// One node's state as the hub serves it.
pub(crate) struct NodeState {
    pub store: Arc<dyn StateStore>,
    pub key: NodeKey,
    /// The scene's lease epoch (cluster mode).
    pub fence: Option<i64>,
    pub limits: Limits,
    claimed: tokio::sync::OnceCell<()>,
    /// Slots claimed (cluster mode), at their epochs.
    slots_claimed: parking_lot::Mutex<HashMap<u32, i64>>,
}

/// What fences a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum At {
    /// The node's fence (a plugin without `SLOTS`).
    Node,
    /// A slot and the epoch this instance holds it at (`SLOTS`): a
    /// partitioned scene's instances fence their slots each.
    Slot(u32, i64),
    /// Nothing: a read that names no slot on a connection with `SLOTS`
    /// (an outbox read), which mustn't raise the node's fence.
    Unfenced,
}

impl std::fmt::Debug for NodeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeState")
            .field("store", &self.store.describe())
            .field("key", &self.key)
            .field("fence", &self.fence)
            .finish()
    }
}

impl PartialEq for NodeState {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.fence == other.fence && self.limits == other.limits
    }
}

impl NodeState {
    pub(crate) fn new(
        store: Arc<dyn StateStore>,
        key: NodeKey,
        fence: Option<i64>,
        limits: Limits,
    ) -> Self {
        Self {
            store,
            key,
            fence,
            limits,
            claimed: tokio::sync::OnceCell::new(),
            slots_claimed: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    /// The server's store for a node of `plugin`, if one is set up.
    pub(crate) fn of(plugin_id: &str, scene_id: &str, node_id: &str) -> Option<Self> {
        let settings = settings()?;
        Some(Self::new(
            settings.store.clone(),
            NodeKey {
                plugin_id: plugin_id.into(),
                scene_id: scene_id.into(),
                node_id: node_id.into(),
            },
            crate::modules::cluster::fence(scene_id),
            settings.limits,
        ))
    }

    /// Before the node's first request: its fence raised. A request naming
    /// its slot claims that slot instead (the node's fence is the whole
    /// node's: instances holding its slots at other epochs would fence each
    /// other).
    async fn claim(&self, at: At) -> Result<(), StoreError> {
        let Some(node_epoch) = self.fence else {
            return Ok(());
        };
        match at {
            At::Unfenced => return Ok(()),
            At::Slot(slot, epoch) => {
                if self.slots_claimed.lock().get(&slot) == Some(&epoch) {
                    return Ok(());
                }
                self.store.claim_slots(&self.key, &[(slot, epoch)]).await?;
                self.slots_claimed.lock().insert(slot, epoch);
                return Ok(());
            }
            At::Node => {}
        }
        let epoch = node_epoch;
        self.claimed
            .get_or_try_init(|| async { self.store.claim(&self.key, epoch).await })
            .await
            .map(|_| ())
    }

    pub(crate) async fn get(&self, request: StateGet, at: At) -> StateResult {
        let id = request.request_id;
        if let Err(m) = check_keys(request.keys.iter()) {
            return refused(id, m);
        }
        let answer = async {
            self.claim(at).await?;
            self.store.get(&self.key, &request.keys, now_ms()).await
        };
        match answer.await {
            Ok(entries) => StateResult {
                request_id: id,
                status: Status::Ok as i32,
                entries: to_entries(entries),
                ..Default::default()
            },
            Err(e) => failed(id, e),
        }
    }

    pub(crate) async fn scan(&self, request: StateScan, at: At) -> StateResult {
        let id = request.request_id;
        if request.limit == 0 || request.limit > MAX_SCAN {
            return refused(id, format!("a scan's limit must be 1..{MAX_SCAN}"));
        }
        let answer = async {
            self.claim(at).await?;
            self.store
                .scan(
                    &self.key,
                    &request.from,
                    &request.to,
                    request.limit,
                    now_ms(),
                )
                .await
        };
        match answer.await {
            Ok((entries, more)) => StateResult {
                request_id: id,
                status: Status::Ok as i32,
                entries: to_entries(entries),
                more,
                ..Default::default()
            },
            Err(e) => failed(id, e),
        }
    }

    pub(crate) async fn outbox(
        &self,
        request: StateOutbox,
        options: &StateOptions,
        at: At,
    ) -> StateResult {
        let id = request.request_id;
        let answer = async {
            self.claim(at).await?;
            self.store
                .outbox(&self.key, &request.id, oldest(options))
                .await
        };
        match answer.await {
            Ok(found) => StateResult {
                request_id: id,
                status: Status::Ok as i32,
                found: found.is_some(),
                outbox_data: found.unwrap_or_default(),
                ..Default::default()
            },
            Err(e) => failed(id, e),
        }
    }

    pub(crate) async fn commit(
        &self,
        request: StateCommit,
        options: &StateOptions,
        at: At,
    ) -> StateResult {
        let id = request.request_id;
        if let Err(m) = check_keys(request.changes.iter().map(|c| &c.key)) {
            return refused(id, m);
        }
        let now = now_ms();
        let mut commit = Commit::default();
        for change in request.changes {
            if change.value.len() > MAX_VALUE_BYTES {
                return refused(
                    id,
                    format!(
                        "the value of {:?} has {} bytes; at most {MAX_VALUE_BYTES}",
                        change.key,
                        change.value.len()
                    ),
                );
            }
            let value = (!change.delete).then(|| {
                let expiry = (change.ttl_ms > 0)
                    .then(|| now.saturating_add(change.ttl_ms.min(i64::MAX as u64) as i64));
                (change.value, expiry)
            });
            commit.changes.insert(change.key, value);
        }
        if !request.outbox_id.is_empty() {
            commit.outbox = Some((request.outbox_id, request.outbox_data));
        }
        let rules = Rules {
            limits: self.limits,
            outbox_window: match options.outbox_window {
                0 => DEFAULT_OUTBOX_WINDOW,
                n => n.min(flwrs_plugin::plugin::state::MAX_OUTBOX_WINDOW),
            },
            outbox_oldest: oldest(options),
        };
        let answer = async {
            self.claim(at).await?;
            self.store
                .commit(&self.key, self.commit_fence(at), &commit, &rules, now)
                .await
        };
        let answer = answer.await;
        if matches!(
            answer,
            Ok(Committed::Fenced { .. }) | Err(StoreError::Fenced(_))
        ) {
            crate::modules::cluster::state_commit_fenced();
        }
        match answer {
            Ok(Committed::Applied(usage)) => StateResult {
                request_id: id,
                status: Status::Ok as i32,
                usage_keys: usage.keys,
                usage_bytes: usage.bytes,
                ..Default::default()
            },
            Ok(Committed::AlreadyApplied(data)) => StateResult {
                request_id: id,
                status: Status::AlreadyApplied as i32,
                found: true,
                outbox_data: data,
                ..Default::default()
            },
            Ok(Committed::Refused(broken)) => refused(
                id,
                broken.message("[plugins] state_max_keys", "[plugins] state_max_bytes"),
            ),
            Ok(Committed::Fenced { theirs }) => {
                let ours = match at {
                    At::Slot(_, epoch) => epoch,
                    _ => self.fence.unwrap_or_default(),
                };
                failed(id, fenced(&self.key.scene_id, ours, theirs))
            }
            Err(e) => failed(id, e),
        }
    }
}

impl NodeState {
    /// What a commit is fenced by (cluster mode): its slot's fence, or the
    /// node's.
    fn commit_fence(&self, at: At) -> Option<Fence> {
        let node = self.fence?;
        Some(match at {
            At::Slot(slot, epoch) => Fence::Slot { slot, epoch },
            At::Node | At::Unfenced => Fence::Node(node),
        })
    }
}

fn oldest(options: &StateOptions) -> i64 {
    match options.outbox_ttl_ms {
        0 => i64::MIN,
        ttl => now_ms().saturating_sub(ttl.min(i64::MAX as u64) as i64),
    }
}

fn to_entries(entries: Vec<(String, Vec<u8>)>) -> Vec<StateEntry> {
    entries
        .into_iter()
        .map(|(key, value)| StateEntry { key, value })
        .collect()
}

fn refused(request_id: u64, message: String) -> StateResult {
    StateResult {
        request_id,
        status: Status::Refused as i32,
        message,
        ..Default::default()
    }
}

/// A store error as the plugin sees it: fenced, or unavailable (to retry).
fn failed(request_id: u64, error: StoreError) -> StateResult {
    let status = match &error {
        StoreError::Fenced(_) => Status::Fenced,
        _ => Status::Unavailable,
    };
    StateResult {
        request_id,
        status: status as i32,
        message: error.to_string(),
        ..Default::default()
    }
}

fn check_keys<'a>(keys: impl Iterator<Item = &'a String>) -> Result<(), String> {
    for key in keys {
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(format!(
                "a key must have 1..{MAX_KEY_BYTES} bytes (one has {})",
                key.len()
            ));
        }
    }
    Ok(())
}
