//! Cluster mode (`[cluster] enabled`, builds with the `cluster` feature):
//! several servers sharing a Postgres or MySQL / MariaDB backbone.
//!
//! With cluster mode off (the default, and every build without the feature)
//! nothing here does anything: the server runs single-server, as before.
//! With it on, [`init`] checks the set-up first (an instance id; every store
//! the server uses a shared one: SQLite is refused) and opens the cluster
//! database (`[db.cluster]`: its own migration chain, in the main database's
//! store unless it names another), so a single-server deployment never gets
//! cluster tables. It then binds the internal channel, and [`service`]
//! runs this instance's part in the cluster ([`runtime`]): joining,
//! heartbeats, leases, the assigner role, change notices.

#[cfg(feature = "cluster")]
pub(crate) mod api;
#[cfg(feature = "cluster")]
mod api_instance;
#[cfg(feature = "cluster")]
pub(crate) mod assign;
#[cfg(feature = "cluster")]
pub(crate) mod autoscale;
#[cfg(feature = "cluster")]
pub(crate) mod backbone;
#[cfg(feature = "cluster")]
pub(crate) mod balance;
#[cfg(feature = "cluster")]
pub(crate) mod capacity;
pub(crate) mod config;
#[cfg(feature = "cluster")]
pub(crate) mod cool_status;
#[cfg(feature = "cluster")]
pub(crate) mod files;
#[cfg(feature = "cluster")]
pub(crate) mod forward;
#[cfg(feature = "cluster")]
pub(crate) mod gossip;
#[cfg(feature = "cluster")]
pub(crate) mod locations;
#[cfg(feature = "cluster")]
pub(crate) mod orchestration;
#[cfg(feature = "cluster")]
pub(crate) mod orders;
#[cfg(feature = "cluster")]
pub(crate) mod packages;
#[cfg(feature = "cluster")]
pub(crate) mod proxy;
#[cfg(feature = "cluster")]
pub(crate) mod redirect;
#[cfg(feature = "cluster")]
pub(crate) mod role;
#[cfg(feature = "cluster")]
pub(crate) mod runtime;
#[cfg(feature = "cluster")]
pub(crate) mod status;

use config::{ClusterSettings, StoreUse};
use flwrs_core::store::{BUILT_IN, stores};
use std::sync::{Arc, OnceLock};

/// Cluster mode as [`init`] resolved it: `None` = off.
static SETTINGS: OnceLock<Option<ClusterSettings>> = OnceLock::new();

/// The cluster database, open while cluster mode is on.
#[cfg(feature = "cluster")]
static DB: OnceLock<flwrs_core::db::Database> = OnceLock::new();

/// The cluster DB, once cluster mode has opened it.
#[cfg(feature = "cluster")]
pub(crate) fn database() -> Option<&'static flwrs_core::db::Database> {
    DB.get()
}

/// This instance's part in the cluster, set up while cluster mode is on.
#[cfg(feature = "cluster")]
static RUNTIME: OnceLock<runtime::Runtime> = OnceLock::new();

/// The shared files (`[cluster.files]`), open while cluster mode is on.
#[cfg(feature = "cluster")]
static FILES: OnceLock<files::SharedFiles> = OnceLock::new();
/// The internal address' TCP listener (passed-through plugins), until the
/// service takes it.
#[cfg(feature = "cluster")]
static PROXY_LISTENER: parking_lot::Mutex<Option<tokio::net::TcpListener>> =
    parking_lot::Mutex::new(None);

/// What this instance may use (`capacity.rs`), found once in cluster mode.
#[cfg(feature = "cluster")]
pub(crate) fn capacity() -> Option<&'static capacity::Capacity> {
    static CAPACITY: OnceLock<Option<capacity::Capacity>> = OnceLock::new();
    CAPACITY
        .get_or_init(|| {
            let settings = SETTINGS.get()?.as_ref()?;
            let env = |name: &str| std::env::var(name).ok();
            let found = capacity::detect(&env, std::path::Path::new("/"));
            let c = capacity::choose(&settings.capacity, &found);
            log::info!(
                "Cluster mode: capacity {:.2} cores, {} MiB memory, {:.0} events/s, {:.0} MiB/s ({})",
                c.cores,
                c.memory_bytes >> 20,
                c.events_per_second,
                c.bytes_per_second / (1024.0 * 1024.0),
                c.sources
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            Some(c)
        })
        .as_ref()
}

/// The shared files, in cluster mode.
#[cfg(feature = "cluster")]
pub(crate) fn files() -> Option<&'static files::SharedFiles> {
    FILES.get()
}

/// Reads `[cluster]` and, in cluster mode, checks the set-up and opens the
/// cluster database. Runs at start-up before anything opens a store; any
/// problem stops the start (cluster mode wasn't asked for to run without it).
pub(crate) async fn init() -> Result<(), String> {
    if SETTINGS.get().is_some() {
        return Ok(());
    }
    let section = config::read()?;
    let settings = section
        .resolve(
            config::Env::read(),
            &store_uses(),
            cfg!(feature = "cluster"),
        )
        .map_err(|problems| format!("cluster mode: {}", problems.join("; ")))?;
    #[cfg(feature = "cluster")]
    if let Some(settings) = &settings {
        // Every server log line from here on names this instance.
        flwrs_core::logging::set_tag(&settings.instance_id);
        if let Some(path) = &settings.labels_file {
            read_labels_file(path);
        }
        // Before any store is opened: an instance that stalls inside a
        // transaction gives its locks up about when its leases run out.
        flwrs_core::store::limit_idle_transactions(settings.lease_ttl);
        let db = flwrs_core::db::build_db_or(
            "cluster",
            &main_store(),
            crate::db::cluster_migrations().map_err(|e| format!("cluster DB: {e}"))?,
            None,
        )
        .await
        .map_err(|e| format!("cluster DB: {e}"))?;
        let backbone = backbone::of(&db).map_err(|e| format!("cluster DB: {e}"))?;
        feed::install(&db);
        let _ = DB.set(db);
        let shared = files::SharedFiles::open(&settings.files)
            .await
            .map_err(|e| format!("[cluster.files] {e}"))?;
        log::info!("Cluster mode: shared files on {}", shared.describe());
        let _ = FILES.set(shared);
        let (gossip, listener) = bind_internal(settings)
            .await
            .map_err(|e| format!("[cluster.internal] {}: {e}", settings.internal))?;
        let internal = listener.local_addr().unwrap_or(settings.internal);
        *PROXY_LISTENER.lock() = Some(listener);
        let _ = RUNTIME.set(runtime::Runtime::new(settings.clone(), backbone, gossip));
        log::info!(
            "Cluster mode: instance \"{}\", internal channel on {internal} (UDP and TCP)",
            settings.instance_id,
        );
    }
    let _ = SETTINGS.set(settings);
    Ok(())
}

/// The internal address: UDP for change notices, TCP on the same port for
/// plugins passed through. With port 0, both on one free port (tried a few
/// times: the TCP port may be taken where the UDP one isn't).
#[cfg(feature = "cluster")]
async fn bind_internal(
    settings: &config::ClusterSettings,
) -> std::io::Result<(gossip::Gossip, tokio::net::TcpListener)> {
    let mut attempts = 0;
    loop {
        let gossip =
            gossip::Gossip::bind(settings.internal, &settings.secret, &settings.instance_id)
                .await?;
        let at = std::net::SocketAddr::new(settings.internal.ip(), gossip.local_addr()?.port());
        match tokio::net::TcpListener::bind(at).await {
            Ok(listener) => return Ok((gossip, listener)),
            Err(err) if settings.internal.port() == 0 && attempts < 10 => {
                attempts += 1;
                log::debug!(
                    "Cluster mode: TCP port {} taken ({err}); trying another",
                    at.port()
                );
            }
            Err(err) => return Err(err),
        }
    }
}

/// Whether cluster mode is on (after [`init`]).
pub(crate) fn enabled() -> bool {
    matches!(SETTINGS.get(), Some(Some(_)))
}

/// Cluster mode: how long a drain-move waits for a scene's queues to empty
/// (`[cluster] drain_timeout`); `None` with cluster mode off.
pub(crate) fn drain_timeout() -> Option<std::time::Duration> {
    SETTINGS
        .get()
        .and_then(Option::as_ref)
        .map(|s| s.drain_timeout)
}

/// What the director's drain-moves did (counted here for telemetry).
static DRAIN_MOVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DRAIN_TIMEOUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DRAIN_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A drain-move ended: it took `gap` with ingest stopped, and `timed_out`
/// when it moved on with events left.
pub(crate) fn drain_moved(gap: std::time::Duration, timed_out: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    DRAIN_MOVES.fetch_add(1, Relaxed);
    DRAIN_MS.fetch_add(gap.as_millis() as u64, Relaxed);
    if timed_out {
        DRAIN_TIMEOUTS.fetch_add(1, Relaxed);
    }
}

/// Commits to a node's state refused because another owner took its scene
/// over (counted here for telemetry).
static FENCED_STATE_COMMITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A commit to a node's state on the server was refused by its fence.
pub(crate) fn state_commit_fenced() {
    FENCED_STATE_COMMITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How many [`state_commit_fenced`] counted.
#[cfg(any(test, feature = "cluster"))]
pub(crate) fn fenced_state_commits() -> u64 {
    FENCED_STATE_COMMITS.load(std::sync::atomic::Ordering::Relaxed)
}

/// This instance's id in cluster mode.
pub(crate) fn instance_id() -> Option<&'static str> {
    SETTINGS
        .get()
        .and_then(Option::as_ref)
        .map(|s| s.instance_id.as_str())
}

/// In cluster mode: this instance's id and labels (`[cluster] labels`,
/// the labels file's, `FLWRS_LABELS`').
pub(crate) fn identity() -> Option<(String, std::collections::BTreeMap<String, String>)> {
    SETTINGS
        .get()
        .and_then(Option::as_ref)
        .map(|s| (s.instance_id.clone(), s.merged_labels(&file_labels())))
}

/// The labels file's contents and labels, as last read.
static FILE_LABELS: parking_lot::Mutex<
    Option<(String, std::collections::BTreeMap<String, String>)>,
> = parking_lot::Mutex::new(None);

/// The labels in `[cluster] labels_file`, as last read (none without one).
pub(crate) fn file_labels() -> std::collections::BTreeMap<String, String> {
    FILE_LABELS
        .lock()
        .as_ref()
        .map(|(_, l)| l.clone())
        .unwrap_or_default()
}

#[cfg(feature = "cluster")]
/// Reads the labels file again: whether its labels changed. A missing or
/// unreadable file has no labels (a WARN when it was there before).
fn read_labels_file(path: &std::path::Path) -> bool {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!(
                    "Cluster: can't read the labels file {}: {e}",
                    path.display()
                );
            }
            String::new()
        }
    };
    let mut last = FILE_LABELS.lock();
    if last.as_ref().is_some_and(|(t, _)| *t == text) {
        return false;
    }
    let (labels, skipped) = config::parse_labels_file(&text);
    for why in skipped {
        log::warn!("Cluster: labels file {}: skipped {why}", path.display());
    }
    let changed = last.as_ref().is_none_or(|(_, l)| *l != labels);
    *last = Some((text, labels));
    changed
}

/// How often the labels file is read again (Kubernetes updates a mounted
/// one within about a minute of a change).
#[cfg(feature = "cluster")]
const LABELS_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Reads the labels file every [`LABELS_EVERY`]; a change goes out with
/// the capabilities (placement goes by them).
#[cfg(feature = "cluster")]
fn watch_labels(rt: &'static runtime::Runtime, shutdown: tokio_util::sync::CancellationToken) {
    let Some(path) = rt.settings().labels_file.clone() else {
        return;
    };
    tokio::spawn(async move {
        let mut every = tokio::time::interval(LABELS_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
            }
            let read = {
                let path = path.clone();
                tokio::task::spawn_blocking(move || read_labels_file(&path)).await
            };
            if read.unwrap_or(false) {
                log::info!(
                    "Cluster: labels now {:?}",
                    rt.settings().merged_labels(&file_labels())
                );
                crate::modules::capabilities::declarations_changed();
            }
        }
    });
}

/// Whether the cluster database answers: `None` with cluster mode off.
pub(crate) async fn ping() -> Option<Result<(), flwrs_core::store::StoreError>> {
    #[cfg(feature = "cluster")]
    if let Some(db) = DB.get() {
        return Some(db.ping().await);
    }
    None
}

/// This instance's part in the cluster, in cluster mode.
#[cfg(feature = "cluster")]
pub(crate) fn runtime() -> Option<&'static runtime::Runtime> {
    RUNTIME.get()
}

/// The scenes this instance runs (id → its lease's epoch), as they change:
/// `None` with cluster mode off, where it runs every enabled scene.
/// Scenes the change log said changed (here or elsewhere), for what
/// follows only some of them: the director's scenes, the redirector's
/// index. A receiver that lags takes it as [`SceneChange::All`].
#[derive(Debug, Clone)]
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode's change log")
)]
pub(crate) enum SceneChange {
    Some(std::sync::Arc<std::collections::BTreeSet<String>>),
    All,
}

static SCENE_CHANGES: std::sync::LazyLock<tokio::sync::broadcast::Sender<SceneChange>> =
    std::sync::LazyLock::new(|| tokio::sync::broadcast::channel(256).0);

/// Every later scene change the change log names (cluster mode).
pub(crate) fn scene_changes() -> tokio::sync::broadcast::Receiver<SceneChange> {
    SCENE_CHANGES.subscribe()
}

/// What a read of the change log found in the main database's changes.
#[cfg(feature = "cluster")]
pub(crate) fn changes_read(
    scenes: Option<&std::collections::BTreeSet<String>>,
    plugins: bool,
    probes: bool,
) {
    feed::wake(scenes, plugins, probes);
}

pub(crate) fn ownership()
-> Option<tokio::sync::watch::Receiver<std::collections::BTreeMap<String, i64>>> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return Some(rt.owned());
    }
    None
}

/// Whether this instance runs `scene_id` (always, with cluster mode off).
pub(crate) fn owns(scene_id: &str) -> bool {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt.owned().borrow().contains_key(scene_id);
    }
    let _ = scene_id;
    true
}

/// [`owns`], for the scene as it's now read: only a cool scene (`cool`) runs
/// on an instance without a lease on it, as its replicas. One that was cool
/// until now waits for its lease: it runs on one instance (or each slot on
/// one), and the instances that had replicas would all start it.
pub(crate) fn runs(scene_id: &str, cool: bool) -> bool {
    owns(scene_id) && (cool || fence(scene_id) != Some(0))
}

/// The epoch queues of `scene_id` are written under: the lease this
/// instance holds on it (0 when it holds none, which every store refuses);
/// `None` with cluster mode off (nothing fenced).
pub(crate) fn fence(scene_id: &str) -> Option<i64> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return Some(rt.owned().borrow().get(scene_id).copied().unwrap_or(0));
    }
    let _ = scene_id;
    None
}

/// Cluster mode: the move of `scene_id` away from this instance, if it
/// may give it up (a rebalance whose drain ran out of time, losing events
/// not allowed): the assignment's identity (its instance and time), to
/// tell it from a later one.
pub(crate) fn optional_move(scene_id: &str) -> Option<String> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        let me = rt.settings().instance_id.as_str();
        return rt
            .assignment_of(scene_id)
            .filter(|a| {
                a.cause.as_deref() == Some(assign::REBALANCE)
                    && a.abandonable
                    && a.instance_id.as_deref().is_some_and(|i| i != me)
            })
            .map(|a| {
                format!(
                    "{}@{}",
                    a.instance_id.unwrap_or_default(),
                    a.assign_time.unwrap_or_default()
                )
            });
    }
    let _ = scene_id;
    None
}

/// Cluster mode: gives up the move of `scene_id` (this instance keeps
/// running it): recorded for the assigner, which puts the assignment back.
/// `false` when it can't be (the lease is gone, the database didn't
/// answer): the move goes on.
pub(crate) async fn abandon_move(scene_id: &str) -> bool {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        let Some(epoch) = rt.held_epoch(scene_id) else {
            return false;
        };
        let (id, incarnation) = (rt.settings().instance_id.clone(), rt.status().incarnation);
        let call = rt
            .backbone()
            .abandon_move(scene_id, &id, &incarnation, epoch);
        return match tokio::time::timeout(std::time::Duration::from_secs(5), call).await {
            Ok(Ok(true)) => {
                rt.committed();
                true
            }
            Ok(Ok(false)) => false,
            Ok(Err(e)) => {
                log::warn!("Cluster: couldn't give up the move of scene [{scene_id}]: {e}");
                false
            }
            Err(_) => {
                log::warn!(
                    "Cluster: couldn't give up the move of scene [{scene_id}]: the database didn't answer"
                );
                false
            }
        };
    }
    let _ = scene_id;
    false
}

/// Cluster mode: whether this instance holds `scene_id`'s lease now (it
/// runs the scene or is stopping it, and nobody else can have taken it
/// over). False with cluster mode off.
pub(crate) fn holds_lease(scene_id: &str) -> bool {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt.holds(scene_id);
    }
    let _ = scene_id;
    false
}

/// The director stopped `scene_id` here (cluster mode: its lease may go).
pub(crate) fn scene_stopped(scene_id: &str) {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        rt.stopped(scene_id);
    }
    let _ = scene_id;
}

/// The director handed `range` of `scene_id` over to its next host (cluster
/// mode: those slots' leases may go).
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "slots are handed over only in cluster mode")
)]
pub(crate) fn slots_released(scene_id: &str, range: crate::modules::slots::SlotRange) {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        rt.slots_released(scene_id, range);
    }
    let _ = (scene_id, range);
}

/// The director stopped every scene at shutdown (cluster mode: every scene
/// lease may go, those of scenes it never started too).
pub(crate) fn director_stopped() {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        rt.stopped(runtime::ALL_STOPPED);
    }
}

/// Where the assigner placed `scene_id`: `Some(instance)` or `Some(None)`
/// with the reason it couldn't; `None` when it hasn't (or cluster mode is
/// off).
pub(crate) fn assignment(scene_id: &str) -> Option<(Option<String>, Option<String>)> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt
            .assignment_of(scene_id)
            .map(|a| (a.instance_id, a.problem));
    }
    let _ = scene_id;
    None
}

/// A scene's status as JSON, with the other instances' replicas merged in
/// for a cool scene (as it is otherwise, or with cluster mode off).
pub(crate) async fn cool_status(scene_id: &str, local: serde_json::Value) -> serde_json::Value {
    #[cfg(feature = "cluster")]
    return cool_status::merged(scene_id, local).await;
    #[cfg(not(feature = "cluster"))]
    {
        let _ = scene_id;
        local
    }
}

/// The instances running a cool scene's node's replicas, as the
/// assignments were last read (none off cluster mode).
pub(crate) fn replica_instances(scene_id: &str, node_id: &str) -> Vec<String> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt
            .assignment_of(scene_id)
            .and_then(|a| a.replicas.into_iter().find(|r| r.node_id == node_id))
            .map(|r| r.instances)
            .unwrap_or_default();
    }
    let _ = (scene_id, node_id);
    vec![]
}

/// Nudges the other instances running replicas of a cool scene's node:
/// rows were added to (or given back to) its shared queue. Nothing off
/// cluster mode.
pub(crate) async fn nudge_replicas(scene_id: &str, node_id: &str) {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        rt.nudge(scene_id, node_id).await;
    }
    let _ = (scene_id, node_id);
}

/// The cool scenes this instance runs replicas of, and their nodes with a
/// replica here, as they change (`None` with cluster mode off: every node
/// runs here, once).
pub(crate) fn replicas_watch() -> Option<
    tokio::sync::watch::Receiver<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, i64>>,
    >,
> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return Some(rt.replicas());
    }
    None
}

/// Keyed nodes' partitions this instance holds (unit `<scene>/<node>` →
/// ranges with epochs); `None` off cluster mode.
pub(crate) fn partitions_watch()
-> Option<tokio::sync::watch::Receiver<std::sync::Arc<crate::modules::slots::OwnedSlots>>> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return Some(rt.partitions());
    }
    None
}

/// A cool scene's nodes with a replica here (none off cluster mode), each
/// with the epoch of its own lease (a tunnel node's; 0 for the others).
pub(crate) fn cool_nodes_here(scene_id: &str) -> std::collections::BTreeMap<String, i64> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt
            .replicas()
            .borrow()
            .get(scene_id)
            .cloned()
            .unwrap_or_default();
    }
    let _ = scene_id;
    Default::default()
}

/// The slot ranges of the scenes this instance runs, as they change
/// (`None` with cluster mode off: every scene's slots are here).
pub(crate) fn slots_watch()
-> Option<tokio::sync::watch::Receiver<Arc<crate::modules::slots::OwnedSlots>>> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return Some(rt.slots());
    }
    None
}

/// The instance the slot map puts `slot` of `scene_id` on (`None`: off
/// cluster mode, or nowhere now).
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "events are forwarded only in cluster mode")
)]
pub(crate) fn slot_host(scene_id: &str, slot: u32) -> Option<String> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        let map = rt.assignment_of(scene_id)?.slot_map();
        return crate::modules::slots::host_of(&map, slot).map(str::to_string);
    }
    let _ = (scene_id, slot);
    None
}

/// The assignments as they're read (`None` with cluster mode off).
#[cfg(feature = "cluster")]
pub(crate) fn assignments_changed()
-> Option<tokio::sync::watch::Receiver<Vec<backbone::Assignment>>> {
    RUNTIME.get().map(|rt| rt.assignments_watch())
}

/// How long finding a scene's instance may take before the request is
/// answered here.
#[cfg(feature = "cluster")]
const PEER_LOOKUP: std::time::Duration = std::time::Duration::from_secs(2);

/// Where a run-time call about a node goes: for a cool scene's node, this
/// instance if a replica of it runs here, else the first instance running
/// one (`None`: answered here: nowhere, or here); otherwise the scene's
/// ([`scene_peer`]).
#[cfg(feature = "cluster")]
pub(crate) async fn node_peer(scene_id: &str, node_id: &str) -> Option<forward::Peer> {
    let rt = RUNTIME.get()?;
    let me = &rt.settings().instance_id;
    let cool = rt.assignment_of(scene_id).filter(|a| a.is_cool());
    let Some(a) = cool else {
        return scene_peer(scene_id).await;
    };
    let instances: Vec<String> = a
        .replicas
        .iter()
        .find(|r| r.node_id == node_id)
        .map(|r| r.instances.clone())
        .unwrap_or_default();
    if instances.is_empty() || instances.iter().any(|i| i == me) {
        return None;
    }
    instances.iter().find_map(|i| peer_of(rt, i))
}

/// An instance's internal address, as it publishes it.
#[cfg(feature = "cluster")]
fn peer_of(rt: &runtime::Runtime, instance: &str) -> Option<forward::Peer> {
    let address = rt
        .view()
        .addresses
        .get(instance)?
        .get("internal")?
        .as_str()
        .and_then(redirect::parse_address)?;
    Some(forward::Peer {
        instance_id: instance.to_string(),
        address,
    })
}

/// The other instance a request about `scene_id` goes to: the one holding
/// its lease (a scene spread over several: slot 0's), else, while nobody
/// does, the one it's assigned to; `None`
/// when that's this instance or none (or not a live member with an
/// internal address, or the cluster database didn't answer in time).
#[cfg(feature = "cluster")]
pub(crate) async fn scene_peer(scene_id: &str) -> Option<forward::Peer> {
    let rt = RUNTIME.get()?;
    let me = &rt.settings().instance_id;
    // Who runs slot 0 (singleton sources' slot): the scene's whole, unless
    // it's partitioned. Running other slots of it isn't enough to answer.
    let runs_here = rt.owned().borrow().contains_key(scene_id)
        && rt
            .slots()
            .borrow()
            .get(scene_id)
            .is_none_or(|slots| slots.is_empty() || slots.iter().any(|(r, _)| r.contains(0)));
    if runs_here {
        return None;
    }
    let holder = tokio::time::timeout(PEER_LOOKUP, rt.backbone().slot_holder(scene_id, 0)).await;
    let owner = match holder {
        Ok(Ok(Some(holder))) => holder.owner,
        Ok(Ok(None)) => rt.assignment_of(scene_id).and_then(|a| a.instance_id)?,
        Ok(Err(err)) => {
            log::debug!("Cluster mode: who runs scene {scene_id}? {err}");
            return None;
        }
        Err(_) => return None,
    };
    if &owner == me {
        return None;
    }
    peer_of(rt, &owner)
}

/// The other instance running a tunnel node: a cool scene's node has a lease
/// of its own (its holder, else where it's assigned), any other its scene's
/// ([`scene_peer`]). `None` as for a scene.
#[cfg(feature = "cluster")]
pub(crate) async fn tunnel_peer(scene_id: &str, node_id: &str) -> Option<forward::Peer> {
    let rt = RUNTIME.get()?;
    let Some(a) = rt.assignment_of(scene_id).filter(|a| a.is_cool()) else {
        return scene_peer(scene_id).await;
    };
    let me = &rt.settings().instance_id;
    let unit = backbone::partition_unit(scene_id, node_id);
    if rt.partitions().borrow().contains_key(&unit) {
        return None;
    }
    let holder = tokio::time::timeout(PEER_LOOKUP, rt.backbone().slot_holder(&unit, 0)).await;
    let owner = match holder {
        Ok(Ok(Some(holder))) => holder.owner,
        Ok(Ok(None)) => {
            let node = a.replicas.into_iter().find(|r| r.node_id == node_id)?;
            node.instances.into_iter().next()?
        }
        Ok(Err(err)) => {
            log::debug!("Cluster mode: who runs node {unit}? {err}");
            return None;
        }
        Err(_) => return None,
    };
    if &owner == me {
        return None;
    }
    peer_of(rt, &owner)
}

/// Where a request pinned to instance `id` (`forward::INSTANCE_HEADER`)
/// goes: `Ok(None)` for this one, else a live instance's internal address;
/// `Err` when no live instance has that id.
#[cfg(feature = "cluster")]
pub(crate) fn instance_peer(id: &str) -> Result<Option<forward::Peer>, String> {
    let rt = RUNTIME.get().ok_or("cluster mode is off")?;
    if id == rt.settings().instance_id {
        return Ok(None);
    }
    let address = rt
        .view()
        .addresses
        .get(id)
        .and_then(|a| a.get("internal"))
        .and_then(|a| a.as_str())
        .and_then(redirect::parse_address)
        .ok_or_else(|| format!("no live instance \"{id}\""))?;
    Ok(Some(forward::Peer {
        instance_id: id.to_string(),
        address,
    }))
}

/// The cluster secret and this instance's id, for opening internal
/// connections (cluster mode).
#[cfg(feature = "cluster")]
pub(crate) fn internal_identity() -> Option<(std::sync::Arc<Vec<u8>>, String)> {
    let rt = RUNTIME.get()?;
    Some((
        std::sync::Arc::new(rt.settings().secret.clone()),
        rt.settings().instance_id.clone(),
    ))
}

/// Why a purge of a scene that doesn't run here can't go ahead.
#[derive(Debug)]
#[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "cluster mode"))]
pub(crate) enum PurgeRefused {
    /// Another instance runs it (or this one is stopping it).
    Elsewhere(String),
    /// The cluster database didn't answer.
    Unavailable(String),
}

/// The fence a purge of `scene_id`'s stored queues goes under when the
/// scene doesn't run here: this instance's lease's epoch if it holds one;
/// else, while no instance does, the scene lease's last epoch (an owner
/// taking it over meanwhile raises the fence above it, so the purge never
/// drops what the new owner adopted); `None` with cluster mode off, or
/// when the scene never ran in the cluster. Refused while another instance
/// holds the lease.
pub(crate) async fn purge_fence(scene_id: &str) -> Result<Option<i64>, PurgeRefused> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        if let Some(epoch) = rt.owned().borrow().get(scene_id) {
            return Ok(Some(*epoch));
        }
        let prefix = backbone::scene_leases(scene_id);
        let unavailable = |e: flwrs_core::store::StoreError| {
            PurgeRefused::Unavailable(format!("cluster database: {e}"))
        };
        let holders = rt.backbone().holders(&prefix).await.map_err(unavailable)?;
        if let Some((_, holder)) = holders.into_iter().next() {
            return Err(PurgeRefused::Elsewhere(
                if holder.owner == rt.settings().instance_id {
                    "the scene is stopping on this instance; try again in a moment".to_string()
                } else {
                    format!(
                        "the scene runs on instance {}; purge it there",
                        holder.owner
                    )
                },
            ));
        }
        return rt
            .backbone()
            .last_epoch_under(&prefix)
            .await
            .map_err(unavailable);
    }
    let _ = scene_id;
    Ok(None)
}

/// The overview to show: this server's `local` one, or in cluster mode the
/// cluster's (every live instance's last report merged in).
pub(crate) async fn overview(
    local: crate::modules::director::handle::Overview,
) -> crate::modules::director::handle::Overview {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return status::merged(rt, local).await;
    }
    local
}

/// A partitioned scene's slots on each instance running it, as reported
/// (`None` with cluster mode off).
pub(crate) async fn scene_slots(
    scene_id: &str,
) -> Option<Vec<crate::modules::director::handle::SlotHost>> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return Some(status::scene_slots(rt, scene_id).await);
    }
    let _ = scene_id;
    None
}

/// Whether this instance is the assigner now (never with cluster mode off).
/// Follows whether this instance holds the assigner role (never changes
/// without cluster mode).
pub(crate) struct RoleWatch {
    #[cfg(feature = "cluster")]
    status: Option<tokio::sync::watch::Receiver<runtime::Status>>,
}

/// A [`RoleWatch`] from now on.
pub(crate) fn role_watch() -> RoleWatch {
    RoleWatch {
        #[cfg(feature = "cluster")]
        status: RUNTIME.get().map(|rt| rt.status_watch()),
    }
}

impl RoleWatch {
    /// Waits until this instance takes or loses the assigner role; `None`
    /// once the runtime is gone.
    pub(crate) async fn changed(&mut self) -> Option<()> {
        #[cfg(feature = "cluster")]
        if let Some(rx) = &mut self.status {
            let was = rx.borrow_and_update().assigner;
            loop {
                rx.changed().await.ok()?;
                if rx.borrow_and_update().assigner != was {
                    return Some(());
                }
            }
        }
        std::future::pending().await
    }
}

pub(crate) fn is_assigner() -> bool {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt.status().assigner;
    }
    false
}

/// The scenes some instance holds a lease on now (cluster mode).
pub(crate) async fn held_scenes() -> Result<std::collections::HashSet<String>, String> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt
            .backbone()
            .holders(runtime::SCENE_PREFIX)
            .await
            .map(|held| {
                held.into_iter()
                    .filter_map(|(r, _)| backbone::lease_slots(&r).map(|(s, _)| s.to_string()))
                    .collect()
            })
            .map_err(|e| e.to_string());
    }
    Ok(Default::default())
}

/// The instances alive now, as the cluster DB says (cluster mode; `None`
/// off it).
pub(crate) async fn live_instances() -> Result<Option<std::collections::HashSet<String>>, String> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return rt
            .backbone()
            .members(rt.settings().lease_ttl)
            .await
            .map(|members| {
                Some(
                    members
                        .into_iter()
                        .filter(|m| m.alive)
                        .map(|m| m.id)
                        .collect(),
                )
            })
            .map_err(|e| e.to_string());
    }
    Ok(None)
}

/// How long lease rows of deleted scenes are kept after they expired.
#[cfg(feature = "cluster")]
const LEASE_KEEP: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Deletes the lease rows of scenes that are gone (not in `scenes`) and
/// expired a day ago, and gone scenes' pins (cluster mode); how many leases
/// went.
pub(crate) async fn prune_scene_leases(
    scenes: &std::collections::HashSet<String>,
) -> Result<u64, String> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        let keep = scenes
            .iter()
            .map(|id| format!("{}{id}", runtime::SCENE_PREFIX))
            .collect();
        // Their pins too (an hour old: a scene just made may not be listed).
        rt.backbone()
            .prune_pins(scenes, std::time::Duration::from_secs(3600))
            .await
            .map_err(|e| e.to_string())?;
        return rt
            .backbone()
            .prune_leases(runtime::SCENE_PREFIX, &keep, LEASE_KEEP)
            .await
            .map_err(|e| e.to_string());
    }
    let _ = scenes;
    Ok(0)
}

/// Whether `scene_id` was assigned to another instance at least `age` ago
/// and doesn't run here (cluster mode; by the assignments as last read).
pub(crate) fn moved_away(scene_id: &str, age: std::time::Duration) -> bool {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        if rt.owned().borrow().contains_key(scene_id) {
            return false;
        }
        let me = &rt.settings().instance_id;
        return rt.assignment_of(scene_id).is_some_and(|a| {
            a.instance_id.as_ref().is_some_and(|to| to != me)
                && a.assign_time
                    .as_deref()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .is_some_and(|t| {
                        chrono::Utc::now().signed_duration_since(t)
                            > chrono::TimeDelta::from_std(age).unwrap_or(chrono::TimeDelta::MAX)
                    })
        });
    }
    let _ = (scene_id, age);
    false
}

/// The assigner's work: while this instance holds the assigner lease, it
/// places every enabled scene (`assign.rs`) when scenes, plugins or members
/// change, and every `check_every`; written fenced by the lease's epoch.
/// How long the assigner waits after something changed before a round, so
/// a burst of changes (edits, members, plugins) makes one round.
#[cfg(feature = "cluster")]
const ROUND_QUIET: std::time::Duration = std::time::Duration::from_millis(250);

/// The least time between two rounds' starts: under steady changes, rounds
/// (each reading the enabled scenes) don't run back to back.
#[cfg(feature = "cluster")]
const ROUND_SPACING: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(feature = "cluster")]
fn assign_scenes(rt: &'static runtime::Runtime, shutdown: tokio_util::sync::CancellationToken) {
    tokio::spawn(async move {
        let mut status = rt.status_watch();
        let mut view = rt.view_watch();
        let mut scenes = crate::modules::scene::service().changes();
        let mut plugins = crate::modules::plugin::service().changes();
        let mut every = tokio::time::interval(rt.settings().check_every);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let warn = crate::modules::rate_limit::RateLimit::new(std::time::Duration::from_secs(60));
        let mut rounds = Rounds::default();
        let mut last_round: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
                r = status.changed() => if r.is_err() { return },
                r = view.changed() => if r.is_err() { return },
                r = scenes.changed() => if r.is_err() { return },
                r = plugins.changed() => if r.is_err() { return },
            }
            // What changes while it waits is part of this round.
            let quiet = tokio::time::Instant::now() + ROUND_QUIET;
            let start = last_round.map_or(quiet, |t| (t + ROUND_SPACING).max(quiet));
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep_until(start) => {}
            }
            status.borrow_and_update();
            view.borrow_and_update();
            scenes.borrow_and_update();
            plugins.borrow_and_update();
            last_round = Some(tokio::time::Instant::now());
            let me = rt.status();
            let Some(epoch) = me.assigner_epoch else {
                // Another assigner's; started over if this one takes it.
                rounds = Rounds::default();
                FIGURES.lock().imbalance = None;
                orchestration::reset();
                continue;
            };
            let round = assign_once(rt, &me.incarnation, epoch, &mut rounds);
            if let Err(e) = orchestration::measured(round).await
                && warn.allow()
            {
                log::warn!("Cluster: couldn't assign scenes: {e}");
            }
        }
    });
}

/// What the assigner's work costs this instance, at least its reserve.
#[cfg(feature = "cluster")]
fn own_load(rt: &runtime::Runtime) -> balance::Load {
    let reserve = rt.settings().assigner_reserve;
    capacity().map_or_else(Default::default, |c| {
        orchestration::load(orchestration::cores(), reserve, c)
    })
}

/// Runs work only the assigner does (or a single server), counting the time
/// it takes as the role's.
pub(crate) async fn as_assigner<T>(work: impl Future<Output = T>) -> T {
    #[cfg(feature = "cluster")]
    if RUNTIME.get().is_some() {
        return orchestration::measured(work).await;
    }
    work.await
}

/// What the assigner remembers between rounds, for rebalancing.
#[cfg(feature = "cluster")]
#[derive(Default)]
struct Rounds {
    /// Since when the spread has been over the threshold (and in Unix ms).
    over_since: Option<(std::time::Instant, i64)>,
    /// The latest moves made.
    recent: Vec<assign::Move>,
    /// `recent` read from the database (a new assigner carries them on).
    seeded: bool,
    /// The state last written, and when.
    written: Option<(assign::RebalanceState, std::time::Instant)>,
    /// Cool scenes' nodes scaled by their backlogs.
    scaler: autoscale::Scaler,
    /// Each enabled scene's tunnel broadcast ids, as last placed (`None`
    /// before the first round of this role).
    tunnels: Option<std::collections::HashMap<String, std::collections::BTreeSet<String>>>,
}

#[cfg(feature = "cluster")]
impl Rounds {
    /// Whether the spread has been over the threshold for `sustain`.
    fn sustained(&self, now: std::time::Instant, sustain: std::time::Duration) -> bool {
        self.over_since
            .is_some_and(|(at, _)| now.duration_since(at) >= sustain)
    }

    /// Notes a round's spread: one within the threshold starts the wait
    /// over.
    fn saw(&mut self, over: bool, now: std::time::Instant, now_ms: i64) {
        if over {
            self.over_since.get_or_insert((now, now_ms));
        } else {
            self.over_since = None;
        }
    }
}

#[cfg(feature = "cluster")]
/// The scenes whose tunnel broadcast ids changed since the last round
/// (enabled, disabled, or edited), and the ids they had or have now;
/// `last` becomes the current ids. Nothing on the role's first round.
fn retunnelled(
    needs: &[crate::modules::scene::placement::Needs],
    last: &mut Option<std::collections::HashMap<String, std::collections::BTreeSet<String>>>,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    let now: std::collections::HashMap<String, std::collections::BTreeSet<String>> = needs
        .iter()
        .map(|n| (n.scene_id.clone(), n.tunnels.iter().cloned().collect()))
        .collect();
    let mut scenes = std::collections::BTreeSet::new();
    let mut ids = std::collections::BTreeSet::new();
    if let Some(before) = last.as_ref() {
        let empty = std::collections::BTreeSet::new();
        for scene in before.keys().chain(now.keys()) {
            let (was, is) = (
                before.get(scene).unwrap_or(&empty),
                now.get(scene).unwrap_or(&empty),
            );
            if was != is {
                scenes.insert(scene.clone());
                ids.extend(was.symmetric_difference(is).cloned());
            }
        }
    }
    *last = Some(now);
    (scenes, ids)
}

#[cfg(feature = "cluster")]
/// The instances running scenes that share a tunnel broadcast id with a
/// scene `decision` places or removes, or with a scene whose ids changed
/// (`retunnelled`: those scenes, and the ids they gained or lost), as
/// placed after it (the changed scenes' own instances are told anyway).
fn tunnel_partners(
    needs: &[crate::modules::scene::placement::Needs],
    current: &[backbone::Assignment],
    decision: &assign::Decision,
    retunnelled: &(
        std::collections::BTreeSet<String>,
        std::collections::BTreeSet<String>,
    ),
) -> std::collections::BTreeSet<String> {
    let changed: std::collections::BTreeSet<&str> = decision
        .set
        .iter()
        .map(|a| a.scene_id.as_str())
        .chain(decision.remove.iter().map(String::as_str))
        .chain(retunnelled.0.iter().map(String::as_str))
        .collect();
    let ids: std::collections::BTreeSet<&str> = needs
        .iter()
        .filter(|n| changed.contains(n.scene_id.as_str()))
        .flat_map(|n| n.tunnels.iter().map(String::as_str))
        .chain(retunnelled.1.iter().map(String::as_str))
        .collect();
    if ids.is_empty() {
        return Default::default();
    }
    let placed = |scene: &str| {
        decision
            .set
            .iter()
            .find(|a| a.scene_id == scene)
            .or_else(|| current.iter().find(|a| a.scene_id == scene))
            .map(runtime::instances_of)
            .unwrap_or_default()
    };
    needs
        .iter()
        .filter(|n| !changed.contains(n.scene_id.as_str()))
        .filter(|n| n.tunnels.iter().any(|t| ids.contains(t.as_str())))
        .flat_map(|n| placed(&n.scene_id))
        .collect()
}

/// How many recent moves are kept.
#[cfg(feature = "cluster")]
const RECENT_MOVES: usize = 20;

/// The rebalancer's state is written when it changes, and at least this
/// often.
#[cfg(feature = "cluster")]
const STATE_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// What autoscaling asked of a node this round: (scene, node, from, to).
#[cfg(feature = "cluster")]
type Scaling = (String, String, u32, u32);

/// Replicas added and taken away by the rows written: of the nodes
/// autoscaling changed, how far their placed counts went its way.
#[cfg(feature = "cluster")]
fn scalings(asked: &[Scaling], written: &[backbone::Assignment]) -> (u64, u64) {
    let (mut up, mut down) = (0, 0);
    for (scene, node, from, to) in asked {
        let Some(placed) = written
            .iter()
            .find(|a| &a.scene_id == scene)
            .and_then(|a| a.replicas.iter().find(|r| &r.node_id == node))
            .map(|r| r.instances.len() as u32)
        else {
            continue;
        };
        if to > from && placed > *from {
            up += u64::from(placed.min(*to) - from);
        } else if to < from && placed < *from {
            down += u64::from(from - placed.max(*to));
        }
    }
    (up, down)
}

/// Cool scenes' nodes that scale (`replicas.max` above `min`) get the
/// count their backlogs call for, in place of `min`, before placing; the
/// changes asked for.
#[cfg(feature = "cluster")]
async fn scale(
    rt: &'static runtime::Runtime,
    current: &[backbone::Assignment],
    needs: &mut [crate::modules::scene::placement::Needs],
    scaler: &mut autoscale::Scaler,
) -> Vec<Scaling> {
    let mut asked = vec![];
    let scaling = |n: &crate::modules::scene::placement::NodeNeeds| n.max_replicas > n.replicas;
    if !needs
        .iter()
        .any(|s| s.cool.as_ref().is_some_and(|c| c.iter().any(scaling)))
    {
        scaler.retain(|_, _| false);
        return asked;
    }
    let fresh = status::STALE_AFTER.as_millis() as i64;
    let reports: Vec<serde_json::Value> = status::reports(rt)
        .await
        .into_iter()
        .filter(|r| r.age_ms <= fresh)
        .map(|r| r.report)
        .collect();
    let backlogs = autoscale::backlogs(&reports);
    let settings = &rt.settings().autoscale;
    let now = std::time::Instant::now();
    let mut scaled = std::collections::BTreeSet::new();
    for scene in needs.iter_mut() {
        let Some(nodes) = scene.cool.as_mut() else {
            continue;
        };
        let placed = current.iter().find(|a| a.scene_id == scene.scene_id);
        for node in nodes.iter_mut().filter(|n| n.max_replicas > n.replicas) {
            let bounds = autoscale::Bounds {
                min: node.replicas,
                max: node.max_replicas,
                target: node.target_backlog.unwrap_or(settings.target_backlog),
                down_after: settings.scale_down_after,
            };
            let now_running = placed
                .and_then(|a| a.replicas.iter().find(|r| r.node_id == node.node_id))
                .map_or(bounds.min, |r| r.instances.len() as u32);
            let key = (scene.scene_id.clone(), node.node_id.clone());
            let backlog = backlogs.get(&key).copied();
            let to = scaler.decide(
                &scene.scene_id,
                &node.node_id,
                now_running,
                backlog,
                bounds,
                now,
            );
            if to != now_running {
                asked.push((
                    scene.scene_id.clone(),
                    node.node_id.clone(),
                    now_running,
                    to,
                ));
                log::info!(
                    "Cluster: scene [{}] node [{}]: {now_running} → {to} replicas (backlog {})",
                    scene.scene_id,
                    node.node_id,
                    backlog.unwrap_or(0)
                );
            }
            node.replicas = to;
            scaled.insert(key);
        }
    }
    scaler.retain(|s, n| scaled.contains(&(s.to_string(), n.to_string())));
    asked
}

#[cfg(feature = "cluster")]
async fn assign_once(
    rt: &'static runtime::Runtime,
    incarnation: &str,
    epoch: i64,
    rounds: &mut Rounds,
) -> Result<(), String> {
    let mut needs = crate::modules::scene::service()
        .placement_needs()
        .await
        .map_err(|e| e.to_string())?;
    let retunnelled = retunnelled(&needs, &mut rounds.tunnels);
    let view = rt.view();
    let taints = rt.backbone().taints().await.map_err(|e| e.to_string())?;
    let own = orchestration::Orchestration {
        instance_id: rt.settings().instance_id.clone(),
        load: own_load(rt),
    };
    let members: Vec<assign::Candidate> = view
        .members
        .iter()
        .filter(|(id, _)| view.active.contains(id))
        .filter_map(|(id, caps)| candidate(id, caps, &taints, Some(&own)))
        .collect();
    let current = rt
        .backbone()
        .assignments()
        .await
        .map_err(|e| e.to_string())?;
    // The scenes' loads as last measured; without them, placement goes by
    // estimates (each scene's nodes).
    let figures: std::collections::BTreeMap<String, balance::Figures> =
        match rt.backbone().scene_loads().await {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|row| {
                    let figures: balance::Figures = serde_json::from_value(row.figures).ok()?;
                    figures.load.sane().then_some((row.scene_id, figures))
                })
                .collect(),
            Err(e) => {
                log::debug!("Cluster: the scenes' loads didn't read: {e}");
                Default::default()
            }
        };
    let known = balance::with_hosts(figures, &mut needs);
    let b = rt.backbone();
    let scaled = scale(rt, &current, &mut needs, &mut rounds.scaler).await;
    let settings = &rt.settings().rebalance;
    if !rounds.seeded {
        if let Ok(Some((state, _))) = b.rebalance_state().await
            && let Ok(state) = serde_json::from_value::<assign::RebalanceState>(state)
        {
            rounds.recent = state.recent;
        }
        rounds.seeded = true;
    }
    // Moves their owners gave up go back to them.
    let abandons = b.move_abandons().await.map_err(|e| e.to_string())?;
    let (planned, handled) = if abandons.is_empty() {
        (current.clone(), vec![])
    } else {
        let holders: std::collections::BTreeMap<String, (String, i64)> = b
            .holders(runtime::SCENE_PREFIX)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter_map(|(r, h)| {
                Some((backbone::lease_slots(&r)?.0.to_string(), (h.owner, h.epoch)))
            })
            .collect();
        assign::take_abandons(&current, &abandons, &holders)
    };
    let sustained = rounds.sustained(std::time::Instant::now(), settings.sustain);
    // A pass an operator asked for is made now, its waits lifted.
    let run = b.rebalance_order().await.map_err(|e| e.to_string())?;
    let rebalance = match &run {
        Some(_) => assign::Rebalance::out_of_band(settings.threshold),
        None => assign::Rebalance {
            mode: settings.mode,
            threshold: settings.threshold,
            max_moves: settings.max_moves as usize,
            sustained,
            cooldown_ms: settings.cooldown.as_millis() as i64,
        },
    };
    // Orders before pins: an order read without its pin yet is carried out
    // all the same.
    let ordered = b.move_orders().await.map_err(|e| e.to_string())?;
    let pins = b.pins().await.map_err(|e| e.to_string())?;
    let orders = orders::Orders::read(&ordered, &pins, settings.sustain);
    // Off the runtime's workers: a round placing thousands of scenes takes
    // seconds (heartbeats run on the same runtime).
    let mut decision = {
        let (planned, members, needs, known, rebalance, orders) = (
            planned.clone(),
            members.clone(),
            needs.clone(),
            known.clone(),
            rebalance,
            orders,
        );
        tokio::task::spawn_blocking(move || {
            let start = std::time::Instant::now();
            let decision = assign::plan(&planned, &members, &needs, &known, &rebalance, &orders);
            orchestration::spent(start.elapsed());
            decision
        })
        .await
        .map_err(|e| format!("the placement round failed: {e}"))?
    };
    assign::include_changes(&mut decision, &planned, &current);
    FIGURES.lock().imbalance = decision.imbalance.as_ref().map(|i| i.spread);
    let over = decision
        .imbalance
        .as_ref()
        .is_some_and(|i| i.spread > settings.threshold);
    rounds.saw(over, std::time::Instant::now(), now_ms());
    let applied = rebalance.mode == assign::RebalanceMode::Auto
        && rebalance.sustained
        && !decision.moves.is_empty();
    let mut written = decision.is_empty();
    if !decision.is_empty() {
        let id = rt.settings().instance_id.clone();
        // Read before the write; only a move off an instance needs it.
        let leaving = leaving(rt, &current, &decision).await;
        match b
            .assign(
                runtime::ASSIGNER,
                &id,
                incarnation,
                epoch,
                &decision.set,
                &decision.remove,
            )
            .await
            .map_err(|e| e.to_string())?
        {
            Some(_) => {
                written = true;
                let (moves, given_up) =
                    assign::moves_by_cause(&decision, applied, &current, &planned, &leaving);
                {
                    let mut figures = FIGURES.lock();
                    figures.moves.add(&moves);
                    figures.given_up += given_up;
                    let (up, down) = scalings(&scaled, &decision.set);
                    figures.scaled_up += up;
                    figures.scaled_down += down;
                }
                let made: Vec<&assign::Move> = decision
                    .ordered
                    .iter()
                    .chain(decision.moves.iter().filter(|_| applied))
                    .collect();
                let moved: std::collections::HashSet<&str> = made
                    .iter()
                    .flat_map(|m| m.scenes.iter().map(String::as_str))
                    .collect();
                for a in &decision.set {
                    match (&a.instance_id, &a.problem) {
                        (Some(_), _) if moved.contains(a.scene_id.as_str()) => {}
                        (Some(to), _) => log::info!("Cluster: scene [{}] → {to}", a.scene_id),
                        (None, Some(why)) => {
                            log::warn!("Cluster: scene [{}] can't run: {why}", a.scene_id)
                        }
                        (None, None) => {}
                    }
                }
                for m in made {
                    log::info!(
                        "Cluster: moving scene(s) [{}] from {} ({:.0} %) to {} ({:.0} %) {}{}",
                        m.scenes.join(", "),
                        m.from,
                        m.from_before * 100.0,
                        m.to,
                        m.to_before * 100.0,
                        match m.cause.as_str() {
                            assign::MANUAL => "as ordered",
                            assign::PIN => "where it's pinned",
                            _ => "to even the load out",
                        },
                        if m.drains { "; it drains first" } else { "" }
                    );
                    rounds.recent.push(assign::Move {
                        time: Some(now_ms()),
                        ..m.clone()
                    });
                }
                let extra = rounds.recent.len().saturating_sub(RECENT_MOVES);
                rounds.recent.drain(..extra);
                // The instances running the changed scenes' tunnel partners
                // hear of it at once too (a push sink sends to its sources
                // wherever they run).
                rt.committed_telling(tunnel_partners(&needs, &current, &decision, &retunnelled));
            }
            None => log::info!("Cluster: no longer the assigner; assignments not written"),
        }
    } else if !retunnelled.0.is_empty() {
        // Nothing placed, but a scene's tunnels changed: its partners'
        // instances read the log now (a push sink finds a new source).
        rt.tell(tunnel_partners(&needs, &current, &decision, &retunnelled));
    }
    if written {
        for (scene, why) in &decision.refused {
            log::warn!("Cluster: scene [{scene}] wasn't moved as ordered: {why}");
        }
        let done: Vec<String> = ordered.into_iter().map(|o| o.order_id).collect();
        b.clear_orders(&done).await.map_err(|e| e.to_string())?;
        if let Some(run) = &run {
            log::info!(
                "Cluster: rebalanced as ordered: {} move(s)",
                decision.moves.len()
            );
            b.clear_rebalance_order(run)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    if written && !handled.is_empty() {
        b.clear_abandons(&handled)
            .await
            .map_err(|e| e.to_string())?;
    }
    let state = assign::RebalanceState {
        mode: settings.mode,
        threshold: settings.threshold,
        sustain_ms: settings.sustain.as_millis() as u64,
        cooldown_ms: settings.cooldown.as_millis() as u64,
        max_moves: settings.max_moves,
        imbalance: decision.imbalance.clone(),
        over_since: rounds.over_since.map(|(_, t)| t),
        sustained,
        planned: if applied { vec![] } else { decision.moves },
        recent: rounds.recent.clone(),
        orchestration: Some(own),
    };
    let due = rounds
        .written
        .as_ref()
        .is_none_or(|(had, at)| *had != state || at.elapsed() >= STATE_EVERY);
    if due {
        let json = serde_json::to_value(&state).map_err(|e| e.to_string())?;
        b.put_rebalance(&json).await.map_err(|e| e.to_string())?;
        rounds.written = Some((state, std::time::Instant::now()));
    }
    Ok(())
}

/// What became of the instances scenes move off in `decision` that take
/// none any more (for counting moves by cause): those draining or stopped
/// are [`assign::Leaving::Drained`]; the others died.
#[cfg(feature = "cluster")]
async fn leaving(
    rt: &runtime::Runtime,
    current: &[backbone::Assignment],
    decision: &assign::Decision,
) -> std::collections::BTreeMap<String, assign::Leaving> {
    let active = &rt.view().active;
    let gone: std::collections::BTreeSet<&String> = decision
        .set
        .iter()
        .filter_map(|a| current.iter().find(|c| c.scene_id == a.scene_id))
        .filter_map(|a| a.instance_id.as_ref())
        .filter(|id| !active.contains(*id))
        .collect();
    if gone.is_empty() {
        return Default::default();
    }
    let members = rt
        .backbone()
        .members(rt.settings().lease_ttl)
        .await
        .unwrap_or_else(|e| {
            log::debug!("Cluster: the members didn't read: {e}");
            vec![]
        });
    gone.into_iter()
        .map(|id| {
            let drained = members
                .iter()
                .any(|m| m.id == *id && (m.state == "left" || (m.alive && m.state == "draining")));
            let how = if drained {
                assign::Leaving::Drained
            } else {
                assign::Leaving::Died
            };
            (id.clone(), how)
        })
        .collect()
}

/// An instance as the assigner sees it, from its row's capabilities, and
/// its taints: those set at run time (`set`, by instance) where there are,
/// else its config's (advertised beside its capabilities).
#[cfg(feature = "cluster")]
fn candidate(
    id: &str,
    caps: &serde_json::Value,
    set: &[backbone::TaintRow],
    orchestration: Option<&orchestration::Orchestration>,
) -> Option<assign::Candidate> {
    Some(assign::Candidate {
        base: orchestration::Orchestration::on(orchestration, id),
        id: id.to_string(),
        caps: read_caps(caps)?,
        features: read_features(caps),
        capacity: caps
            .get("capacity")
            .and_then(|c| serde_json::from_value(c.clone()).ok())
            .unwrap_or_default(),
        taints: taints_of(id, caps, set),
    })
}

/// An instance's taints in effect: set at run time, else its config's.
/// Taints that don't read (a newer instance's) are left out.
#[cfg(feature = "cluster")]
pub(crate) fn taints_of(
    id: &str,
    caps: &serde_json::Value,
    set: &[backbone::TaintRow],
) -> Vec<flwrs_types::groups::Taint> {
    let list = set
        .iter()
        .find(|r| r.instance_id == id)
        .map(|r| &r.taints)
        .or_else(|| caps.get("taints"));
    list.and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|t| serde_json::from_value(t.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Now, in Unix ms.
#[cfg(feature = "cluster")]
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A member's capabilities as its row holds them, read leniently: instances
/// of different versions share a cluster during an upgrade, and a newer one
/// may write what this build doesn't know (new keys, a device's new field).
/// What doesn't read is left out, field by field and device by device; only
/// a row without its OS and architecture isn't a member to place on.
#[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "cluster mode's"))]
fn read_caps(value: &serde_json::Value) -> Option<flwrs_plugin::package::Capabilities> {
    use flwrs_plugin::package::{Capabilities, Device};
    if let Ok(caps) = serde_json::from_value::<Capabilities>(value.clone()) {
        return Some(caps);
    }
    let map = value.as_object()?;
    fn field<T: serde::de::DeserializeOwned + Default>(
        map: &serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> T {
        map.get(key)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
    let device = |v: &serde_json::Value| -> Option<Device> {
        let d = v.as_object()?;
        let text = |key: &str| d.get(key).and_then(|v| v.as_str()).map(str::to_string);
        Some(Device {
            class: text("class")?,
            name: text("name")?,
            label: text("label"),
        })
    };
    Some(Capabilities {
        os: map.get("os")?.as_str()?.to_string(),
        arch: map.get("arch")?.as_str()?.to_string(),
        libc: field(map, "libc"),
        cpu_features: field(map, "cpu_features"),
        cores: field(map, "cores"),
        libraries: field(map, "libraries"),
        accelerators: field(map, "accelerators"),
        devices: map
            .get("devices")
            .and_then(|v| v.as_array())
            .map(|list| list.iter().filter_map(device).collect())
            .unwrap_or_default(),
        labels: field(map, "labels"),
    })
}

/// The build features a member's row advertises (`features`, beside its
/// capabilities).
#[cfg_attr(not(feature = "cluster"), allow(dead_code, reason = "cluster mode's"))]
fn read_features(value: &serde_json::Value) -> std::collections::BTreeSet<String> {
    value
        .get("features")
        .and_then(|f| f.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|f| f.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Where scenes could run, as this instance last read the cluster: the live
/// members' capabilities (those whose rows hold readable ones). `None` with
/// cluster mode off.
pub(crate) struct Placement {
    pub members: Vec<(String, flwrs_plugin::package::Capabilities)>,
    /// The build features each advertises.
    pub features: crate::modules::scene::placement::Features,
}

pub(crate) fn placement() -> Option<Placement> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        let view = rt.view();
        return Some(Placement {
            features: view
                .members
                .iter()
                .map(|(id, caps)| (id.clone(), read_features(caps)))
                .collect(),
            members: view
                .members
                .into_iter()
                .filter_map(|(id, caps)| Some((id, read_caps(&caps)?)))
                .collect(),
        });
    }
    None
}

/// Whether this instance is a member in good standing: joined (not waiting
/// for its id) and the cluster database answers. `None` with cluster mode
/// off.
pub(crate) fn member_ready() -> Option<bool> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        return Some(rt.ready());
    }
    None
}

/// This instance in its cluster, for telemetry.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ClusterStats {
    /// Joined, and the cluster database answers.
    pub ready: bool,
    pub assigner: bool,
    pub members_alive: u64,
    pub membership_changes: u64,
    pub assigner_changes: u64,
    pub renewal_failures: u64,
    pub leases_lost: u64,
    pub backbone_errors: u64,
    pub gossip_refused: u64,
    /// Scenes it runs now.
    pub scenes_owned: u64,
    pub scenes_taken: u64,
    pub scenes_released: u64,
    pub handover_ms: u64,
    /// Drain-moves: scenes whose ingest stopped while their queues emptied
    /// before they left this instance, those that ran out of time, and the
    /// time ingest was stopped, summed.
    pub drain_moves: u64,
    pub drain_timeouts: u64,
    pub drain_ms: u64,
    /// On the assigner: enabled scenes no live instance can run.
    pub scenes_unplaced: Option<u64>,
    /// Scenes this instance, as the assigner, moved between instances.
    pub moves: Moves,
    /// Rebalancing moves it took back: the owner kept the scene, whose
    /// queues didn't empty in time.
    pub moves_given_up: u64,
    /// Replicas autoscaling added to cool scenes' nodes, and took away
    /// (counted by the assigner once written).
    pub replicas_added: u64,
    pub replicas_removed: u64,
    /// On the assigner: how far apart the most and the least loaded
    /// instances are (none with fewer than two).
    pub imbalance: Option<f64>,
    /// What this instance runs against its capacity, as last measured
    /// (none while unknown).
    pub load: Option<LoadShares>,
    /// Commits to nodes' state refused: another owner had taken over.
    pub fenced_state_commits: u64,
}

/// Scenes moved from one instance to another, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Moves {
    /// Their instance died.
    pub failover: u64,
    /// It's draining, or was stopped.
    pub drain: u64,
    pub rebalance: u64,
    /// An operator's order.
    pub manual: u64,
    /// Back to where they're pinned.
    pub pin: u64,
    /// Their instance no longer met their needs.
    pub unfit: u64,
}

impl Moves {
    #[cfg(feature = "cluster")]
    fn add(&mut self, other: &Moves) {
        self.failover += other.failover;
        self.drain += other.drain;
        self.rebalance += other.rebalance;
        self.manual += other.manual;
        self.pin += other.pin;
        self.unfit += other.unfit;
    }
}

/// An instance's load as shares of its capacity (1 = full): the largest,
/// and each dimension that has a capacity.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LoadShares {
    pub dominant: f64,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub events: Option<f64>,
    pub bytes: Option<f64>,
    pub scenes: Option<f64>,
    pub nodes: Option<f64>,
}

/// What the assigner's rounds and [`measure_load`] leave for [`stats`].
#[cfg(feature = "cluster")]
#[derive(Default)]
struct Figures {
    moves: Moves,
    given_up: u64,
    /// Replicas autoscaling added and took away (nodes' counts moved).
    scaled_up: u64,
    scaled_down: u64,
    imbalance: Option<f64>,
    load: Option<LoadShares>,
}

#[cfg(feature = "cluster")]
static FIGURES: std::sync::LazyLock<parking_lot::Mutex<Figures>> =
    std::sync::LazyLock::new(Default::default);

/// The counters and state for telemetry: `None` with cluster mode off.
pub(crate) fn stats() -> Option<ClusterStats> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        use std::sync::atomic::Ordering::Relaxed;
        let status = rt.status();
        let c = &rt.counters;
        let figures = FIGURES.lock();
        return Some(ClusterStats {
            ready: rt.ready(),
            assigner: status.assigner,
            members_alive: status.members_alive as u64,
            membership_changes: c.membership_changes.load(Relaxed),
            assigner_changes: c.assigner_changes.load(Relaxed),
            renewal_failures: c.renewal_failures.load(Relaxed),
            leases_lost: c.leases_lost.load(Relaxed),
            backbone_errors: c.backbone_errors.load(Relaxed),
            gossip_refused: c.gossip_refused.load(Relaxed),
            scenes_owned: status.scenes as u64,
            scenes_taken: c.scenes_taken.load(Relaxed),
            scenes_released: c.scenes_released.load(Relaxed),
            handover_ms: c.handover_ms.load(Relaxed),
            drain_moves: DRAIN_MOVES.load(Relaxed),
            drain_timeouts: DRAIN_TIMEOUTS.load(Relaxed),
            drain_ms: DRAIN_MS.load(Relaxed),
            scenes_unplaced: status.assigner.then(|| {
                rt.assignments()
                    .iter()
                    .filter(|a| a.instance_id.is_none())
                    .count() as u64
            }),
            moves: figures.moves,
            moves_given_up: figures.given_up,
            replicas_added: figures.scaled_up,
            replicas_removed: figures.scaled_down,
            imbalance: figures.imbalance.filter(|_| status.assigner),
            load: figures.load,
            fenced_state_commits: fenced_state_commits(),
        });
    }
    None
}

/// The registry service running this instance's part in the cluster, in
/// cluster mode.
#[cfg(feature = "cluster")]
pub(crate) fn service() -> Option<&'static dyn flwrs_core::registry::Service> {
    static SERVICE: Member = Member;
    RUNTIME
        .get()
        .map(|_| &SERVICE as &dyn flwrs_core::registry::Service)
}

#[cfg(feature = "cluster")]
struct Member;

/// How often the assigner looks for shared files no row names.
#[cfg(feature = "cluster")]
const COLLECT_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Shared files' garbage collection, on the assigner only (one instance
/// deletes; the grace covers uploads between their file and their row).
#[cfg(feature = "cluster")]
fn collect_files(rt: &'static runtime::Runtime, shutdown: tokio_util::sync::CancellationToken) {
    let Some(shared) = FILES.get() else {
        return;
    };
    tokio::spawn(async move {
        let mut every = tokio::time::interval(COLLECT_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
            }
            if !rt.status().assigner {
                continue;
            }
            let in_use = match crate::modules::scene::service().stored_files().await {
                Ok(names) => names,
                Err(e) => {
                    log::warn!("Shared files: couldn't list the files in use: {e}");
                    continue;
                }
            };
            match shared.collect(&in_use).await {
                Ok(0) => {}
                Ok(n) => log::info!("Shared files: deleted {n} unused file(s)"),
                Err(e) => log::warn!("Shared files: couldn't collect unused files: {e}"),
            }
            let live = match crate::modules::plugin::service().list().await {
                Ok(plugins) => crate::modules::shared_packages::live_keys(&plugins),
                Err(e) => {
                    log::warn!("Shared packages: couldn't list the installed plugins: {e}");
                    continue;
                }
            };
            match packages::collect(shared, &live).await {
                Ok((0, 0)) => {}
                Ok((indexes, files)) => log::info!(
                    "Shared packages: deleted {indexes} unused package version(s) and {files} unused file(s)"
                ),
                Err(e) => log::warn!("Shared packages: couldn't collect unused packages: {e}"),
            }
        }
    });
}

/// Trims this instance's copies of shared packages and uploaded files now
/// and then (packages also after each fetch): what's no longer installed or
/// used goes, and each cache keeps to its size limit.
#[cfg(feature = "cluster")]
fn sweep_caches(shutdown: tokio_util::sync::CancellationToken) {
    if FILES.get().is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut every = tokio::time::interval(COLLECT_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Not on every scene change: copies a scene no longer names wait
        // for the timer (or a plugin change), and nothing reads them meanwhile.
        let mut changes = crate::modules::plugin::service().changes();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
                changed = changes.changed() => if changed.is_err() { return },
            }
            crate::modules::shared_packages::sweep().await;
            crate::modules::shared_files::sweep().await;
        }
    });
}

/// The change feed: the main database's write transactions bump their
/// topic's counter in the cluster schema (by qualified name, in the same
/// transaction), and counters others moved wake this instance's live views.
#[cfg(feature = "cluster")]
mod feed {
    use crate::storage::Topic;
    use std::sync::OnceLock;

    /// Which backend and schema the cluster database is in.
    static TARGET: OnceLock<(Backend, String)> = OnceLock::new();

    #[derive(Clone, Copy)]
    enum Backend {
        Postgres,
        Mysql,
    }

    /// Sets the main database's commit hook (before anything writes).
    pub(super) fn install(db: &flwrs_core::db::Database) {
        let target = match db {
            flwrs_core::db::Database::Postgres(db) => (Backend::Postgres, db.schema.clone()),
            flwrs_core::db::Database::Mysql(db) => (Backend::Mysql, db.schema.clone()),
            // Never shared.
            flwrs_core::db::Database::SQLite(_) => return,
        };
        let _ = TARGET.set(target);
        crate::storage::set_feed(crate::storage::Feed { bump, committed });
    }

    /// An item the log may name as it is (ids are ULIDs; anything else is
    /// logged as "anything in the topic").
    fn plain(item: &str) -> bool {
        !item.is_empty()
            && item.len() <= 512
            && item
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
    }

    /// The log rows for a transaction of `topic` that touched `touched`.
    pub(super) fn rows(
        topic: Topic,
        touched: &crate::storage::Touched,
    ) -> Vec<(&'static str, Option<String>)> {
        let mut rows = vec![];
        for name in topic.names() {
            if *name == "scenes"
                && !touched.unknown
                && !touched.scenes.is_empty()
                && touched.scenes.iter().all(|s| plain(s))
            {
                rows.extend(touched.scenes.iter().map(|s| (*name, Some(s.clone()))));
            } else {
                rows.push((*name, None));
            }
        }
        rows
    }

    /// The statements counting a transaction (run just before it commits):
    /// the change counter (its row lock orders the versions), the topics'
    /// counters, and the change log's rows at the new version.
    fn bump(topic: Topic, touched: &crate::storage::Touched) -> Vec<String> {
        let (backend, schema) = TARGET.get().expect("set before the hook");
        statements(*backend, schema, topic, touched)
    }

    fn statements(
        backend: Backend,
        schema: &str,
        topic: Topic,
        touched: &crate::storage::Touched,
    ) -> Vec<String> {
        let topics = topic
            .names()
            .iter()
            .map(|t| format!("'{t}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let s = schema;
        let literal = |item: &Option<String>| match item {
            Some(i) => format!("'{i}'"),
            None => "NULL".to_string(),
        };
        let rows = rows(topic, touched);
        let values = match backend {
            Backend::Postgres => format!(
                "(VALUES {}) AS x(t, i)",
                rows.iter()
                    .map(|(t, i)| format!("('{t}', {}::text)", literal(i)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Backend::Mysql => format!(
                "({}) AS x",
                rows.iter()
                    .map(|(t, i)| format!(
                        "SELECT '{t}' AS t, CAST({} AS CHAR(512)) AS i",
                        literal(i)
                    ))
                    .collect::<Vec<_>>()
                    .join(" UNION ALL ")
            ),
        };
        vec![
            format!("UPDATE \"{s}\".changes SET version = version + 1 WHERE id = 1"),
            format!("UPDATE \"{s}\".feed SET version = version + 1 WHERE topic IN ({topics})"),
            format!(
                "INSERT INTO \"{s}\".change_log (version, topic, item) \
                 SELECT c.version, x.t, x.i FROM \"{s}\".changes c, {values} WHERE c.id = 1"
            ),
        ]
    }

    fn committed() {
        if let Some(rt) = super::RUNTIME.get() {
            rt.committed();
        }
    }

    /// Wakes what shows the main database's changes the change log named:
    /// scenes (`None`: any), plugins, probes.
    pub(super) fn wake(
        scenes: Option<&std::collections::BTreeSet<String>>,
        plugins: bool,
        probes: bool,
    ) {
        match scenes {
            None => {
                log::debug!("Cluster: scenes changed");
                let _ = super::SCENE_CHANGES.send(super::SceneChange::All);
                if let Some(scenes) = crate::modules::scene::try_service() {
                    scenes.changed_elsewhere();
                }
            }
            Some(ids) if !ids.is_empty() => {
                log::debug!("Cluster: {} scene(s) changed", ids.len());
                let _ = super::SCENE_CHANGES
                    .send(super::SceneChange::Some(std::sync::Arc::new(ids.clone())));
                if let Some(scenes) = crate::modules::scene::try_service() {
                    scenes.changed_elsewhere();
                }
            }
            Some(_) => {}
        }
        if plugins && let Some(registry) = crate::modules::plugin::try_service() {
            registry.changed_elsewhere();
        }
        if probes {
            crate::modules::capabilities::uploads_changed();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rows_name_the_touched_scenes() {
            let touched = |ids: &[&str], unknown| crate::storage::Touched {
                scenes: ids.iter().map(|s| s.to_string()).collect(),
                unknown,
            };
            let some = |s: &str| Some(s.to_string());
            assert_eq!(
                rows(Topic::Scenes, &touched(&["a", "b"], false)),
                [("scenes", some("a")), ("scenes", some("b"))]
            );
            // Nothing named, something unnamed, or an odd id: anything.
            for t in [
                touched(&[], false),
                touched(&["a"], true),
                touched(&["a'b"], false),
            ] {
                assert_eq!(rows(Topic::Scenes, &t), [("scenes", None)]);
            }
            assert_eq!(
                rows(Topic::All, &touched(&["a"], false)),
                [("scenes", some("a")), ("plugins", None), ("probes", None)]
            );
            assert_eq!(
                rows(Topic::Plugins, &touched(&["a"], false)),
                [("plugins", None)]
            );
        }

        /// The bumps run in another schema's transaction (as the main
        /// database's do): committed, they move the topics' counters and
        /// the change counter and log their rows; rolled back, nothing.
        #[tokio::test]
        async fn bumps_move_the_counters_with_the_transaction() {
            let migrations = || crate::db::cluster_migrations().unwrap();
            let mut ran = 0;
            if let Some(store) = flwrs_core::postgres::test_store() {
                use flwrs_core::postgres::GenericClient;
                let (name, _drop) = flwrs_core::postgres::test_schema(&store);
                let (other_name, _drop_other) = flwrs_core::postgres::test_schema(&store);
                let cluster = flwrs_core::db::build_db_in_postgres(
                    "cluster",
                    &store,
                    &name,
                    migrations(),
                    None,
                )
                .await
                .unwrap();
                let other = flwrs_core::postgres::open(&store, &other_name)
                    .await
                    .unwrap();
                let run = async |statements: Vec<String>, commit: bool| {
                    let mut c = other.get().await.unwrap();
                    let tx = c.transaction().await.unwrap();
                    for statement in statements {
                        tx.batch_execute(&statement).await.unwrap();
                    }
                    if commit {
                        tx.commit().await.unwrap();
                    }
                };
                check("postgres", &cluster, Backend::Postgres, &name, run).await;
                ran += 1;
            }
            for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
                let Some(store) = flwrs_core::mysql::test_store_from(var) else {
                    continue;
                };
                let (name, _drop) = flwrs_core::mysql::test_database(&store);
                let (other_name, _drop_other) = flwrs_core::mysql::test_database(&store);
                let cluster =
                    flwrs_core::db::build_db_in_mysql("cluster", &store, &name, migrations(), None)
                        .await
                        .unwrap();
                let other = flwrs_core::mysql::open(&store, &other_name).await.unwrap();
                let run = async |statements: Vec<String>, commit: bool| {
                    use flwrs_core::mysql::Queryable;
                    let mut c = other.get().await.unwrap();
                    c.query_drop("START TRANSACTION").await.unwrap();
                    for statement in statements {
                        c.query_drop(statement).await.unwrap();
                    }
                    c.query_drop(if commit { "COMMIT" } else { "ROLLBACK" })
                        .await
                        .unwrap();
                };
                check(var, &cluster, Backend::Mysql, &name, run).await;
                ran += 1;
            }
            if ran == 0 {
                eprintln!("skipped: none of FLWRS_TEST_POSTGRES / _MYSQL / _MARIADB is set");
            }
        }

        async fn check(
            label: &str,
            cluster: &flwrs_core::db::Database,
            backend: Backend,
            schema: &str,
            run: impl AsyncFn(Vec<String>, bool),
        ) {
            let backbone = super::super::backbone::of(cluster).unwrap();
            let read = async || {
                (
                    backbone.feed().await.unwrap(),
                    backbone.version().await.unwrap(),
                )
            };
            let touched = |ids: &[&str]| crate::storage::Touched {
                scenes: ids.iter().map(|s| s.to_string()).collect(),
                unknown: false,
            };
            let (feed, version) = read().await;
            assert_eq!(
                feed.values().copied().collect::<Vec<_>>(),
                [0, 0, 0],
                "{label}"
            );
            run(
                statements(backend, schema, Topic::Scenes, &touched(&["s1", "s2"])),
                true,
            )
            .await;
            let (feed, v1) = read().await;
            assert_eq!(
                (feed["scenes"], feed["plugins"], v1),
                (1, 0, version + 1),
                "{label}"
            );
            run(statements(backend, schema, Topic::All, &touched(&[])), true).await;
            let (feed, v2) = read().await;
            assert_eq!(
                (feed["scenes"], feed["plugins"], feed["probes"], v2),
                (2, 1, 1, v1 + 1),
                "{label}"
            );
            run(
                statements(backend, schema, Topic::Plugins, &touched(&[])),
                false,
            )
            .await;
            assert_eq!(read().await, (feed, v2), "{label}");
            // The log: each version's rows.
            let tail = backbone.changes_since(version, 100).await.unwrap();
            assert!(!tail.has_gap(version), "{label}");
            let rows: Vec<(i64, String, Option<String>)> = tail
                .rows
                .into_iter()
                .map(|r| (r.version, r.topic, r.item))
                .collect();
            let row = |v: i64, t: &str, i: Option<&str>| (v, t.to_string(), i.map(str::to_string));
            assert_eq!(
                rows,
                [
                    row(v1, "scenes", Some("s1")),
                    row(v1, "scenes", Some("s2")),
                    row(v2, "scenes", None),
                    row(v2, "plugins", None),
                    row(v2, "probes", None),
                ],
                "{label}"
            );
            assert_eq!(tail.version, v2, "{label}");
        }
    }
}

#[cfg(feature = "cluster")]
#[async_trait::async_trait]
impl flwrs_core::registry::Service for Member {
    fn id(&self) -> String {
        "cluster".into()
    }

    async fn start(
        &self,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Result<(), flwrs_core::registry::RegistryError> {
        if let Some(rt) = RUNTIME.get() {
            let hub = crate::modules::hub::get();
            hub.set_redirector(std::sync::Arc::new(redirect::ClusterRedirector::new(
                rt,
                hub.tls_addr().is_some(),
            )));
            hub.reservations()
                .set_shared(std::sync::Arc::new(locations::ClusterLocations::new(rt)));
            // The API routes forwarded requests are served by (set up with
            // the HTTP server's, also when `[http]` is off).
            let _ = crate::http::server();
            if let Some(listener) = PROXY_LISTENER.lock().take() {
                tokio::spawn(proxy::serve(
                    listener,
                    hub.clone(),
                    std::sync::Arc::new(rt.settings().secret.clone()),
                    rt.settings().instance_id.clone(),
                    shutdown.clone(),
                ));
            }
            status::report(rt, shutdown.clone());
            watch_labels(rt, shutdown.clone());
            collect_files(rt, shutdown.clone());
            sweep_caches(shutdown.clone());
            assign_scenes(rt, shutdown.clone());
            track_loads(rt, shutdown.clone());
            if crate::modules::telemetry::configured() {
                measure_load(rt, shutdown.clone());
            }
            rt.run(addresses(rt), capabilities(), conditions(rt), shutdown)
                .await;
        }
        Ok(())
    }
}

/// How often the assigner takes the status reports in for the scenes' loads.
#[cfg(feature = "cluster")]
const LOADS_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// A scene's load is written again only when its figures moved by more
/// than this share, or after [`LOADS_REFRESH`]: most scenes' figures barely
/// move, and rewriting every scene's row every round was most of the
/// assigner's writes.
#[cfg(feature = "cluster")]
const LOADS_MOVED: f64 = 0.1;

/// The longest a measured scene's load goes unwritten (a new assigner
/// seeds from them).
#[cfg(feature = "cluster")]
const LOADS_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether two figures' JSON differ by more than [`LOADS_MOVED`]: numbers
/// compared relatively (tiny ones as equal), everything else exactly.
#[cfg(feature = "cluster")]
fn loads_moved(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            let (x, y) = (x.as_f64().unwrap_or(0.0), y.as_f64().unwrap_or(0.0));
            let diff = (x - y).abs();
            diff > 1e-3 && diff > LOADS_MOVED * x.abs().max(y.abs())
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() != y.len()
                || x.iter()
                    .any(|(k, v)| y.get(k).is_none_or(|w| loads_moved(v, w)))
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() != y.len() || x.iter().zip(y).any(|(v, w)| loads_moved(v, w))
        }
        _ => a != b,
    }
}

/// A scene's load not written for this long goes (gone, or long stopped).
#[cfg(feature = "cluster")]
const LOADS_KEPT: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// The scenes' loads (`balance.rs`), on the assigner: every
/// `LOADS_EVERY` the instances' status reports (fresh ones, each scene from
/// the instance it's assigned to) go into a [`balance::Tracker`], and the
/// loads of the scenes measured go to the cluster database, so they
/// outlive moves, restarts and a new assigner (which starts from them).
/// Rows not written for `LOADS_KEPT` are pruned now and then.
#[cfg(feature = "cluster")]
fn track_loads(rt: &'static runtime::Runtime, shutdown: tokio_util::sync::CancellationToken) {
    use std::time::Duration;
    const CALL: Duration = Duration::from_secs(5);
    const PRUNE_EVERY: Duration = Duration::from_secs(3600);
    tokio::spawn(async move {
        let mut tracker = balance::Tracker::default();
        let mut seeded = false;
        // What was last written per scene, and when.
        let mut written: std::collections::HashMap<
            String,
            (serde_json::Value, tokio::time::Instant),
        > = Default::default();
        let start = tokio::time::Instant::now();
        let mut pruned: Option<tokio::time::Instant> = None;
        let mut every = tokio::time::interval(LOADS_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
            }
            if !rt.status().assigner {
                // Another assigner keeps them meanwhile; this one starts
                // from the database again if it takes the role back.
                tracker = balance::Tracker::default();
                seeded = false;
                written.clear();
                continue;
            }
            let b = rt.backbone().clone();
            if !seeded {
                match tokio::time::timeout(CALL, b.scene_loads()).await {
                    Ok(Ok(rows)) => {
                        for row in rows {
                            if let Ok(figures) = serde_json::from_value(row.figures) {
                                tracker.seed_figures(&row.scene_id, figures);
                            }
                        }
                        seeded = true;
                    }
                    _ => continue,
                }
            }
            let reports = status::reports(rt).await;
            let fresh = status::STALE_AFTER.as_millis() as i64;
            let reports: Vec<(String, i64, serde_json::Value)> = reports
                .into_iter()
                .filter(|r| r.age_ms < fresh)
                .map(|r| (r.instance_id, r.age_ms, r.report))
                .collect();
            let assignments = rt.assignments();
            // Each scene's hosts, the host of slot 0 first.
            let assigned: std::collections::BTreeMap<String, Vec<String>> = assignments
                .iter()
                .filter_map(|a| {
                    let first = a.instance_id.clone()?;
                    let mut hosts = vec![first.clone()];
                    hosts.extend(
                        a.slot_map()
                            .into_iter()
                            .map(|h| h.instance_id)
                            .filter(|h| *h != first),
                    );
                    Some((a.scene_id.clone(), hosts))
                })
                .collect();
            let now_ms = start.elapsed().as_millis() as i64;
            let samples = balance::samples(&reports, &assigned, now_ms);
            for sample in &samples {
                tracker.observe(sample);
            }
            if !assignments.is_empty() {
                let enabled: std::collections::HashSet<&str> =
                    assignments.iter().map(|a| a.scene_id.as_str()).collect();
                tracker.retain(|id| enabled.contains(id));
            }
            let figures = tracker.figures();
            let now = tokio::time::Instant::now();
            let measured: Vec<(String, serde_json::Value)> = samples
                .iter()
                .filter_map(|s| {
                    let f = figures.get(&s.scene_id)?;
                    Some((s.scene_id.clone(), serde_json::to_value(f).ok()?))
                })
                .filter(|(id, f)| {
                    written.get(id).is_none_or(|(last, at)| {
                        now.duration_since(*at) >= LOADS_REFRESH || loads_moved(last, f)
                    })
                })
                .collect();
            if !measured.is_empty() {
                match tokio::time::timeout(CALL, b.put_loads(&measured)).await {
                    Ok(Ok(())) => {
                        for (id, f) in measured {
                            written.insert(id, (f, now));
                        }
                    }
                    Ok(Err(e)) => log::debug!("Cluster: couldn't keep the scenes' loads: {e}"),
                    Err(_) => log::debug!("Cluster: couldn't keep the scenes' loads in time"),
                }
            }
            if !assignments.is_empty() {
                let enabled: std::collections::HashSet<&str> =
                    assignments.iter().map(|a| a.scene_id.as_str()).collect();
                written.retain(|id, _| enabled.contains(id.as_str()));
            }
            if pruned.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
                pruned = Some(tokio::time::Instant::now());
                if let Ok(Ok(n)) = tokio::time::timeout(CALL, b.prune_loads(LOADS_KEPT)).await
                    && n > 0
                {
                    log::info!("Cluster: dropped the loads of {n} scene(s) not run for a week");
                }
            }
        }
    });
}

/// This instance's own load for telemetry, every `LOADS_EVERY`: the loads of
/// the scenes whose lease it holds, as the assigner keeps them, against its
/// capacity (what the Cluster page and the rebalancer go by).
#[cfg(feature = "cluster")]
fn measure_load(rt: &'static runtime::Runtime, shutdown: tokio_util::sync::CancellationToken) {
    const CALL: std::time::Duration = std::time::Duration::from_secs(5);
    tokio::spawn(async move {
        let mut every = tokio::time::interval(LOADS_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
            }
            let rows = tokio::time::timeout(CALL, rt.backbone().scene_loads()).await;
            // Unknown rather than old while the database doesn't answer.
            let load = rows.ok().and_then(Result::ok).and_then(|rows| {
                let held: Vec<Option<balance::Load>> = {
                    let loads: std::collections::HashMap<String, balance::Load> = rows
                        .into_iter()
                        .filter_map(|r| Some((r.scene_id, serde_json::from_value(r.figures).ok()?)))
                        .collect();
                    rt.held_scenes()
                        .iter()
                        .map(|s| loads.get(s).copied())
                        .collect()
                };
                let base = if rt.status().assigner {
                    own_load(rt)
                } else {
                    balance::Load::default()
                };
                let load =
                    balance::instance_load(base, held.iter().map(Option::as_ref), capacity()?);
                Some(load_shares(&load))
            });
            FIGURES.lock().load = load;
        }
    });
}

#[cfg(feature = "cluster")]
fn load_shares(load: &balance::InstanceLoad) -> LoadShares {
    use balance::Dimension;
    let of = |d: Dimension| load.shares.get(&d).copied();
    LoadShares {
        dominant: load.dominant,
        cpu: of(Dimension::Cpu),
        memory: of(Dimension::Memory),
        events: of(Dimension::Events),
        bytes: of(Dimension::Bytes),
        scenes: of(Dimension::Scenes),
        nodes: of(Dimension::Nodes),
    }
}

/// How the other instances (and later, clients) reach this one: the
/// internal channel, the API, the hub, by the advertised host; and where
/// remote plugins are redirected to (`redirect`, `redirect_tls`), unless
/// it takes no redirects.
#[cfg(feature = "cluster")]
fn addresses(rt: &runtime::Runtime) -> serde_json::Value {
    let host = &rt.settings().advertise;
    let at = |port: u16| {
        if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        }
    };
    let mut out = serde_json::Map::new();
    if let Ok(internal) = rt.internal_addr() {
        out.insert("internal".into(), at(internal.port()).into());
    }
    let http = crate::http::server().config();
    if http.enabled() {
        out.insert("api".into(), at(http.port()).into());
    }
    let hub = crate::modules::hub::get();
    out.insert("hub".into(), at(hub.local_addr().port()).into());
    if let Some(tls) = hub.tls_addr() {
        out.insert("hub_tls".into(), at(tls.port()).into());
    }
    // Where remote plugins may be redirected to: only when this instance
    // takes redirects ([cluster.remote_plugins]).
    let remote = &rt.settings().remote_plugins;
    if remote.redirect {
        let host = remote.host.as_deref().unwrap_or(host);
        let at = |port: u16| {
            if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            }
        };
        out.insert(
            "redirect".into(),
            at(remote.port.unwrap_or(hub.local_addr().port())).into(),
        );
        if let Some(tls) = hub.tls_addr() {
            out.insert(
                "redirect_tls".into(),
                at(remote.tls_port.unwrap_or(tls.port())).into(),
            );
        }
    }
    out.into()
}

/// What this instance is (for placement): the server's version and
/// features, and its machine's capabilities as they change (probes).
#[cfg(feature = "cluster")]
fn capabilities() -> tokio::sync::watch::Receiver<serde_json::Value> {
    let of = |report: &crate::modules::capabilities::Report| {
        let mut caps = serde_json::to_value(&report.capabilities).unwrap_or_default();
        if let Some(map) = caps.as_object_mut() {
            map.insert("version".into(), env!("CARGO_PKG_VERSION").into());
            if let Some(c) = capacity() {
                map.insert(
                    "capacity".into(),
                    serde_json::to_value(c).unwrap_or_default(),
                );
            }
            map.insert(
                "features".into(),
                serde_json::to_value(crate::modules::server_config::api::features())
                    .unwrap_or_default(),
            );
            if let Some(s) = SETTINGS.get().and_then(Option::as_ref)
                && s.assigner != config::AssignerRole::Allow
            {
                map.insert(
                    "assigner".into(),
                    serde_json::to_value(s.assigner).unwrap_or_default(),
                );
            }
            if let Some(s) = SETTINGS.get().and_then(Option::as_ref)
                && !s.taints.is_empty()
            {
                map.insert(
                    "taints".into(),
                    serde_json::to_value(&s.taints).unwrap_or_default(),
                );
            }
        }
        caps
    };
    let mut reports = crate::modules::capabilities::subscribe();
    let (tx, rx) = tokio::sync::watch::channel(of(&reports.borrow_and_update()));
    tokio::spawn(async move {
        while reports.changed().await.is_ok() {
            let caps = of(&reports.borrow_and_update());
            tx.send_if_modified(|old| {
                let changed = *old != caps;
                *old = caps;
                changed
            });
            if tx.is_closed() {
                break;
            }
        }
    });
    rx
}

/// The issues this instance keeps open while they hold: installed plugins
/// it can't run (re-checked when its capabilities or the plugins change),
/// and databases whose schema moved past this build's compatibility floor
/// (checked every `check_every`; the runtime then stands aside).
#[cfg(feature = "cluster")]
fn conditions(
    rt: &'static runtime::Runtime,
) -> tokio::sync::watch::Receiver<std::collections::BTreeMap<String, String>> {
    use std::collections::BTreeMap;
    let (tx, rx) = tokio::sync::watch::channel(BTreeMap::new());
    tokio::spawn(async move {
        let mut caps = crate::modules::capabilities::subscribe();
        let mut plugins = crate::modules::plugin::service().changes();
        let mut schema_check = tokio::time::interval(rt.settings().check_every);
        schema_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut unrunnable: Option<String> = None;
        let mut schema: Option<String> = None;
        let mut plugins_moved = true;
        loop {
            if plugins_moved {
                caps.borrow_and_update();
                plugins.borrow_and_update();
                unrunnable = unrunnable_message().await;
            }
            let mut open = BTreeMap::new();
            if let Some(message) = &unrunnable {
                open.insert(
                    runtime::kind::PLUGIN_UNRUNNABLE.to_string(),
                    message.clone(),
                );
            }
            if let Some(message) = &schema {
                open.insert(
                    runtime::kind::SCHEMA_INCOMPATIBLE.to_string(),
                    message.clone(),
                );
            }
            tx.send_if_modified(|old| {
                let changed = *old != open;
                *old = open;
                changed
            });
            tokio::select! {
                changed = caps.changed() => if changed.is_err() { break } else { plugins_moved = true },
                changed = plugins.changed() => if changed.is_err() { break } else { plugins_moved = true },
                _ = schema_check.tick() => {
                    plugins_moved = false;
                    schema = schema_problem().await;
                    rt.set_incompatible(schema.clone());
                }
                _ = tx.closed() => break,
            }
        }
    });
    rx
}

/// Installed plugins this instance can't run, as an issue's message.
#[cfg(feature = "cluster")]
async fn unrunnable_message() -> Option<String> {
    const MAX_MESSAGE: usize = 4000;
    let unrunnable = crate::modules::capabilities::unrunnable_plugins().await;
    if unrunnable.is_empty() {
        return None;
    }
    let mut message = format!(
        "this instance can't run {} installed plugin(s): {}",
        unrunnable.len(),
        unrunnable.join("; ")
    );
    if message.len() > MAX_MESSAGE {
        let mut cut = MAX_MESSAGE;
        while !message.is_char_boundary(cut) {
            cut -= 1;
        }
        message.truncate(cut);
        message.push('…');
    }
    Some(message)
}

/// Databases whose schema a newer version moved past this build's
/// compatibility floor (a breaking migration), as an issue's message. A
/// database that doesn't answer isn't a schema problem (its outage is
/// reported apart).
#[cfg(feature = "cluster")]
async fn schema_problem() -> Option<String> {
    let mut problems = Vec::new();
    let mut check =
        |name: &str, compat: Result<flwrs_core::db::Compat, flwrs_core::db::DbError>| match compat {
            Ok(c) if !c.compatible() => problems.push(format!(
                "the {name} database's schema is at {} and needs a build knowing its migrations \
                 up to {} (this one knows {})",
                c.current, c.floor, c.known
            )),
            Ok(_) => {}
            Err(e) => log::debug!("Cluster: the {name} database's schema: {e}"),
        };
    if let Some(main) = crate::db::main_compat().await {
        check("main", main);
    }
    if let Some(db) = DB.get() {
        check("cluster", db.compat().await);
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

/// The store the main database is in.
fn main_store() -> String {
    flwrs_core::db::configured_store("main").unwrap_or_else(|| BUILT_IN.to_string())
}

/// The stores the server is set to use, for cluster mode's check: the main
/// and cluster databases and node queues' default (nodes' and scenes' own
/// choices are checked when scenes are, as for unknown stores).
fn store_uses() -> Vec<StoreUse> {
    let main = main_store();
    let cluster = flwrs_core::db::configured_store("cluster").unwrap_or_else(|| main.clone());
    let director = crate::modules::director::config::DirectorConfig::read();
    [
        ("[db.main] store", Some(main)),
        ("[db.cluster] store", Some(cluster)),
        ("[director] queue_store", Some(director.queue_store)),
        ("[director] spill_queue_store", director.spill_queue_store),
        (
            "[director] durable_queue_store",
            director.durable_queue_store,
        ),
        ("[director] cool_queue_store", director.cool_queue_store),
    ]
    .into_iter()
    .filter_map(|(setting, store)| store.map(|s| (setting, s)))
    .map(|(setting, store)| StoreUse {
        setting,
        backend: stores()
            .get(&store)
            .map(|s| s.backend())
            .map_err(|e| e.to_string()),
        store,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A scene's tunnels changed: it and the ids it gained or lost; none on
    /// the role's first round.
    #[cfg(feature = "cluster")]
    #[test]
    fn retunnelled_scenes_are_found() {
        use crate::modules::scene::placement::Needs;
        let needs = |scene: &str, tunnels: &[&str]| Needs {
            scene_id: scene.into(),
            tunnels: tunnels.iter().map(|t| t.to_string()).collect(),
            ..Default::default()
        };
        let set = |v: &[&str]| {
            v.iter()
                .map(|s| s.to_string())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let mut last = None;
        let first = super::retunnelled(&[needs("sink", &["t1"])], &mut last);
        assert_eq!(
            first,
            (set(&[]), set(&[])),
            "first round: nothing to compare"
        );
        let same = super::retunnelled(&[needs("sink", &["t1"])], &mut last);
        assert_eq!(same, (set(&[]), set(&[])));
        // A source enabled with t1, the sink losing t2 it never had.
        let added = super::retunnelled(
            &[needs("sink", &["t1"]), needs("source", &["t1"])],
            &mut last,
        );
        assert_eq!(added, (set(&["source"]), set(&["t1"])));
        // The source edited to t2, then disabled.
        let edited = super::retunnelled(
            &[needs("sink", &["t1"]), needs("source", &["t2"])],
            &mut last,
        );
        assert_eq!(edited, (set(&["source"]), set(&["t1", "t2"])));
        let gone = super::retunnelled(&[needs("sink", &["t1"])], &mut last);
        assert_eq!(gone, (set(&["source"]), set(&["t2"])));
        // The sink's instance is told when the source was added: its
        // partners are those sharing t1.
        let current = [backbone::Assignment {
            scene_id: "sink".into(),
            instance_id: Some("b".into()),
            ..Default::default()
        }];
        let told = super::tunnel_partners(
            &[needs("sink", &["t1"]), needs("source", &["t1"])],
            &current,
            &Default::default(),
            &added,
        );
        assert_eq!(told.into_iter().collect::<Vec<_>>(), ["b"]);
    }

    /// A scene placed or moved: the instances running scenes that share a
    /// tunnel with it are told too, as placed after the decision.
    #[cfg(feature = "cluster")]
    #[test]
    fn tunnel_partners_are_told() {
        use crate::modules::scene::placement::Needs;
        let needs = |scene: &str, tunnels: &[&str]| Needs {
            scene_id: scene.into(),
            tunnels: tunnels.iter().map(|t| t.to_string()).collect(),
            ..Default::default()
        };
        let on = |scene: &str, instance: &str| backbone::Assignment {
            scene_id: scene.into(),
            instance_id: Some(instance.into()),
            ..Default::default()
        };
        let all = [
            needs("source", &["t1"]),
            needs("sink", &["t1", "t2"]),
            needs("other", &["t2"]),
            needs("alone", &["t9"]),
        ];
        let current = [
            on("source", "a"),
            on("sink", "b"),
            on("other", "c"),
            on("alone", "d"),
        ];
        let told = |set: Vec<backbone::Assignment>, remove: Vec<String>| {
            let decision = assign::Decision {
                set,
                remove,
                ..Default::default()
            };
            super::tunnel_partners(&all, &current, &decision, &Default::default())
                .into_iter()
                .collect::<Vec<_>>()
        };
        // The source moves to e: the sink's instance.
        assert_eq!(told(vec![on("source", "e")], vec![]), ["b"]);
        // The sink moves: both its partners'.
        assert_eq!(told(vec![on("sink", "e")], vec![]), ["a", "c"]);
        // The sink and its source move together: other's only, and the
        // source as placed now isn't listed (it's told as a changed scene).
        assert_eq!(
            told(vec![on("sink", "e"), on("source", "f")], vec![]),
            ["c"]
        );
        // Removed (disabled): its partners hear of it.
        assert_eq!(told(vec![], vec!["other".into()]), ["b"]);
        // No tunnel: nobody more.
        assert!(told(vec![on("alone", "e")], vec![]).is_empty());
    }

    #[cfg(feature = "cluster")]
    #[test]
    fn loads_are_written_when_they_move() {
        use serde_json::json;
        let a = json!({"cpu_cores": 1.0, "events_per_second": 1000, "hosts": [{"x": 5}]});
        assert!(!super::loads_moved(&a, &a));
        let close = json!({"cpu_cores": 1.05, "events_per_second": 950, "hosts": [{"x": 5}]});
        assert!(!super::loads_moved(&a, &close));
        let far = json!({"cpu_cores": 1.5, "events_per_second": 1000, "hosts": [{"x": 5}]});
        assert!(super::loads_moved(&a, &far));
        let host =
            json!({"cpu_cores": 1.0, "events_per_second": 1000, "hosts": [{"x": 5}, {"x": 1}]});
        assert!(super::loads_moved(&a, &host));
        // Tiny figures (idle scenes) don't count as moving.
        assert!(!super::loads_moved(&json!(0.0001), &json!(0.0003)));
    }

    /// Only what autoscaling asked for, as far as it was placed.
    #[cfg(feature = "cluster")]
    #[test]
    fn scalings_count_what_was_placed() {
        let row = |node: &str, n: usize| backbone::Assignment {
            scene_id: "s".into(),
            replicas: vec![crate::modules::cool::NodeReplicas {
                node_id: node.into(),
                instances: (0..n).map(|i| format!("i{i}")).collect(),
                partitions: vec![],
                single: false,
            }],
            ..Default::default()
        };
        let asked = |node: &str, from, to| ("s".to_string(), node.to_string(), from, to);
        // Asked for 1 → 4, two instances fit: one added.
        assert_eq!(scalings(&[asked("n", 1, 4)], &[row("n", 2)]), (1, 0));
        assert_eq!(scalings(&[asked("n", 3, 2)], &[row("n", 2)]), (0, 1));
        // Not written (unchanged rows aren't): nothing.
        assert_eq!(scalings(&[asked("n", 1, 3)], &[]), (0, 0));
        assert_eq!(scalings(&[], &[row("n", 5)]), (0, 0));
    }

    /// The gap has to last: a round within the threshold starts the wait
    /// over.
    #[cfg(feature = "cluster")]
    #[test]
    fn the_spread_must_last_before_moves_are_made() {
        use std::time::{Duration, Instant};
        let sustain = Duration::from_secs(120);
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut rounds = Rounds::default();
        assert!(!rounds.sustained(at(0), sustain));
        rounds.saw(true, at(0), 1_000);
        rounds.saw(true, at(60), 61_000);
        assert_eq!(rounds.over_since, Some((at(0), 1_000)), "the first one's");
        assert!(!rounds.sustained(at(119), sustain));
        assert!(rounds.sustained(at(120), sustain));
        rounds.saw(false, at(120), 121_000);
        assert!(!rounds.sustained(at(300), sustain), "started over");
        rounds.saw(true, at(130), 131_000);
        assert!(!rounds.sustained(at(249), sustain));
        assert!(rounds.sustained(at(250), sustain));
    }

    /// A newer instance's row: new keys, a device with a new field, a libc
    /// this build reads differently. Still a member to place on.
    #[test]
    fn a_newer_instances_capabilities_read_leniently() {
        let caps = read_caps(&json!({
            "os": "linux",
            "arch": "x86_64",
            "cores": 8,
            "libc": "a shape this build doesn't know",
            "labels": {"zone": "a"},
            "devices": [
                {"class": "camera", "name": "/dev/video0", "bus": "usb"},
                {"class": "serial"},
            ],
            "memory_bytes": 17179869184u64,
            "version": "9.0.0",
        }))
        .expect("readable");
        assert_eq!(caps.platform(), "linux-x86_64");
        assert_eq!(caps.cores, 8);
        assert!(caps.libc.is_none());
        assert_eq!(caps.labels.get("zone").map(String::as_str), Some("a"));
        assert_eq!(
            caps.devices.len(),
            1,
            "the device without a name is left out"
        );
        assert_eq!(caps.devices[0].name, "/dev/video0");
        assert!(read_caps(&json!({"arch": "x86_64"})).is_none());
    }
}
