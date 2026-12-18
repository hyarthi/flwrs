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
pub(crate) mod assign;
#[cfg(feature = "cluster")]
pub(crate) mod backbone;
pub(crate) mod config;
#[cfg(feature = "cluster")]
pub(crate) mod files;
#[cfg(feature = "cluster")]
pub(crate) mod forward;
#[cfg(feature = "cluster")]
pub(crate) mod gossip;
#[cfg(feature = "cluster")]
pub(crate) mod locations;
#[cfg(feature = "cluster")]
pub(crate) mod packages;
#[cfg(feature = "cluster")]
pub(crate) mod proxy;
#[cfg(feature = "cluster")]
pub(crate) mod redirect;
#[cfg(feature = "cluster")]
pub(crate) mod runtime;
#[cfg(feature = "cluster")]
pub(crate) mod status;

use config::{ClusterSettings, StoreUse};
use flwrs_core::store::{BUILT_IN, stores};
use std::sync::OnceLock;

/// Cluster mode as [`init`] resolved it: `None` = off.
static SETTINGS: OnceLock<Option<ClusterSettings>> = OnceLock::new();

/// The cluster database, open while cluster mode is on.
#[cfg(feature = "cluster")]
static DB: OnceLock<flwrs_core::db::Database> = OnceLock::new();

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

/// This instance's id in cluster mode.
pub(crate) fn instance_id() -> Option<&'static str> {
    SETTINGS
        .get()
        .and_then(Option::as_ref)
        .map(|s| s.instance_id.as_str())
}

/// In cluster mode: this instance's id and labels (`[cluster] labels`).
pub(crate) fn identity() -> Option<(String, std::collections::BTreeMap<String, String>)> {
    SETTINGS
        .get()
        .and_then(Option::as_ref)
        .map(|s| (s.instance_id.clone(), s.labels.clone()))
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

/// The director stopped `scene_id` here (cluster mode: its lease may go).
pub(crate) fn scene_stopped(scene_id: &str) {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        rt.stopped(scene_id);
    }
    let _ = scene_id;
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
            .assignments()
            .into_iter()
            .find(|a| a.scene_id == scene_id)
            .map(|a| (a.instance_id, a.problem));
    }
    let _ = scene_id;
    None
}

/// How long finding a scene's instance may take before the request is
/// answered here.
#[cfg(feature = "cluster")]
const PEER_LOOKUP: std::time::Duration = std::time::Duration::from_secs(2);

/// The other instance a request about `scene_id` goes to: the one holding
/// its lease, else, while nobody does, the one it's assigned to; `None`
/// when that's this instance or none (or not a live member with an
/// internal address, or the cluster database didn't answer in time).
#[cfg(feature = "cluster")]
pub(crate) async fn scene_peer(scene_id: &str) -> Option<forward::Peer> {
    let rt = RUNTIME.get()?;
    let me = &rt.settings().instance_id;
    if rt.owned().borrow().contains_key(scene_id) {
        return None;
    }
    let resource = format!("{}{scene_id}", runtime::SCENE_PREFIX);
    let holder = tokio::time::timeout(PEER_LOOKUP, rt.backbone().holder(&resource)).await;
    let owner = match holder {
        Ok(Ok(Some(holder))) => holder.owner,
        Ok(Ok(None)) => rt
            .assignments()
            .into_iter()
            .find(|a| a.scene_id == scene_id)
            .and_then(|a| a.instance_id)?,
        Ok(Err(err)) => {
            log::debug!("Cluster mode: who runs scene {scene_id}? {err}");
            return None;
        }
        Err(_) => return None,
    };
    if &owner == me {
        return None;
    }
    let address = rt
        .view()
        .addresses
        .get(&owner)?
        .get("internal")?
        .as_str()
        .and_then(redirect::parse_address)?;
    Some(forward::Peer {
        instance_id: owner,
        address,
    })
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
        let resource = format!("{}{scene_id}", runtime::SCENE_PREFIX);
        let unavailable = |e: flwrs_core::store::StoreError| {
            PurgeRefused::Unavailable(format!("cluster database: {e}"))
        };
        if let Some(holder) = rt.backbone().holder(&resource).await.map_err(unavailable)? {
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
            .last_epoch(&resource)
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

/// Whether this instance is the assigner now (never with cluster mode off).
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
                    .filter_map(|(r, _)| r.strip_prefix(runtime::SCENE_PREFIX).map(str::to_string))
                    .collect()
            })
            .map_err(|e| e.to_string());
    }
    Ok(Default::default())
}

/// How long lease rows of deleted scenes are kept after they expired.
#[cfg(feature = "cluster")]
const LEASE_KEEP: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Deletes the lease rows of scenes that are gone (not in `scenes`) and
/// expired a day ago (cluster mode); how many went.
pub(crate) async fn prune_scene_leases(
    scenes: &std::collections::HashSet<String>,
) -> Result<u64, String> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        let keep = scenes
            .iter()
            .map(|id| format!("{}{id}", runtime::SCENE_PREFIX))
            .collect();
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
        return rt.assignments().into_iter().any(|a| {
            a.scene_id == scene_id
                && a.instance_id.as_ref().is_some_and(|to| to != me)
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
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
                r = status.changed() => if r.is_err() { return },
                r = view.changed() => if r.is_err() { return },
                r = scenes.changed() => if r.is_err() { return },
                r = plugins.changed() => if r.is_err() { return },
            }
            let me = rt.status();
            let Some(epoch) = me.assigner_epoch else {
                continue;
            };
            if let Err(e) = assign_once(rt, &me.incarnation, epoch).await
                && warn.allow()
            {
                log::warn!("Cluster: couldn't assign scenes: {e}");
            }
        }
    });
}

#[cfg(feature = "cluster")]
async fn assign_once(
    rt: &'static runtime::Runtime,
    incarnation: &str,
    epoch: i64,
) -> Result<(), String> {
    let needs = crate::modules::scene::service()
        .placement_needs()
        .await
        .map_err(|e| e.to_string())?;
    let view = rt.view();
    let members: Vec<assign::Candidate> = view
        .members
        .iter()
        .filter(|(id, _)| view.active.contains(id))
        .filter_map(|(id, caps)| {
            Some(assign::Candidate {
                id: id.clone(),
                caps: read_caps(caps)?,
                features: read_features(caps),
            })
        })
        .collect();
    let current = rt
        .backbone()
        .assignments()
        .await
        .map_err(|e| e.to_string())?;
    let decision = assign::plan(&current, &members, &needs);
    if decision.is_empty() {
        return Ok(());
    }
    let id = rt.settings().instance_id.clone();
    match rt
        .backbone()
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
            for a in &decision.set {
                match (&a.instance_id, &a.problem) {
                    (Some(to), _) => log::info!("Cluster: scene [{}] → {to}", a.scene_id),
                    (None, Some(why)) => {
                        log::warn!("Cluster: scene [{}] can't run: {why}", a.scene_id)
                    }
                    (None, None) => {}
                }
            }
            rt.committed();
        }
        None => log::info!("Cluster: no longer the assigner; assignments not written"),
    }
    Ok(())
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
    /// On the assigner: enabled scenes no live instance can run.
    pub scenes_unplaced: Option<u64>,
}

/// The counters and state for telemetry: `None` with cluster mode off.
pub(crate) fn stats() -> Option<ClusterStats> {
    #[cfg(feature = "cluster")]
    if let Some(rt) = RUNTIME.get() {
        use std::sync::atomic::Ordering::Relaxed;
        let status = rt.status();
        let c = &rt.counters;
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
            scenes_unplaced: status.assigner.then(|| {
                rt.assignments()
                    .iter()
                    .filter(|a| a.instance_id.is_none())
                    .count() as u64
            }),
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
        let mut changes = crate::modules::plugin::service().changes();
        let mut scene_changes = crate::modules::scene::service().changes();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
                changed = changes.changed() => if changed.is_err() { return },
                changed = scene_changes.changed() => if changed.is_err() { return },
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
    use std::collections::BTreeMap;
    use std::sync::OnceLock;

    /// The bump per topic (`Topic::All` last), for the cluster schema.
    static BUMPS: OnceLock<[String; 4]> = OnceLock::new();

    /// Sets the main database's commit hook (before anything writes).
    pub(super) fn install(db: &flwrs_core::db::Database) {
        let Some(bumps) = bumps(db) else {
            return;
        };
        let _ = BUMPS.set(bumps);
        crate::storage::set_feed(crate::storage::Feed { bump, committed });
    }

    /// The bump per topic for the cluster database `db` (`None` for SQLite,
    /// which is never shared).
    fn bumps(db: &flwrs_core::db::Database) -> Option<[String; 4]> {
        let statement = |topics: &[&str]| -> Option<String> {
            let list = topics
                .iter()
                .map(|t| format!("'{t}'"))
                .collect::<Vec<_>>()
                .join(", ");
            Some(match db {
                flwrs_core::db::Database::Postgres(db) => format!(
                    "WITH bumped AS (UPDATE \"{s}\".feed SET version = version + 1 WHERE topic IN ({list})) \
                     UPDATE \"{s}\".changes SET version = version + 1 WHERE id = 1",
                    s = db.schema
                ),
                flwrs_core::db::Database::Mysql(db) => format!(
                    "UPDATE \"{s}\".feed f, \"{s}\".changes c \
                     SET f.version = f.version + 1, c.version = c.version + 1 \
                     WHERE f.topic IN ({list}) AND c.id = 1",
                    s = db.schema
                ),
                flwrs_core::db::Database::SQLite(_) => return None,
            })
        };
        let all = [Topic::Scenes, Topic::Plugins, Topic::Probes, Topic::All]
            .map(|t| statement(t.names()));
        let [Some(a), Some(b), Some(c), Some(d)] = all else {
            return None;
        };
        Some([a, b, c, d])
    }

    fn bump(topic: Topic) -> &'static str {
        let bumps = BUMPS.get().expect("set before the hook");
        &bumps[match topic {
            Topic::Scenes => 0,
            Topic::Plugins => 1,
            Topic::Probes => 2,
            Topic::All => 3,
        }]
    }

    fn committed() {
        if let Some(rt) = super::RUNTIME.get() {
            rt.committed();
        }
    }

    /// Wakes what shows a topic when its counter moves (the first read
    /// only sets where it stands).
    pub(super) fn follow(mut feed: tokio::sync::watch::Receiver<BTreeMap<String, i64>>) {
        tokio::spawn(async move {
            let mut seen: Option<BTreeMap<String, i64>> = None;
            loop {
                let now = feed.borrow_and_update().clone();
                if let Some(seen) = &seen {
                    for topic in moved(seen, &now) {
                        wake(topic);
                    }
                }
                if !now.is_empty() {
                    seen = Some(now);
                }
                if feed.changed().await.is_err() {
                    return;
                }
            }
        });
    }

    /// The topics whose counters differ.
    pub(super) fn moved<'a>(
        seen: &BTreeMap<String, i64>,
        now: &'a BTreeMap<String, i64>,
    ) -> Vec<&'a str> {
        now.iter()
            .filter(|(topic, version)| seen.get(*topic) != Some(version))
            .map(|(topic, _)| topic.as_str())
            .collect()
    }

    fn wake(topic: &str) {
        log::debug!("Cluster: \"{topic}\" changed");
        match topic {
            "scenes" => crate::modules::scene::service().changed_elsewhere(),
            "plugins" => crate::modules::plugin::service().changed_elsewhere(),
            "probes" => crate::modules::capabilities::uploads_changed(),
            _ => {}
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn moved_topics() {
            let map = |v: &[(&str, i64)]| -> BTreeMap<String, i64> {
                v.iter().map(|(k, n)| (k.to_string(), *n)).collect()
            };
            let seen = map(&[("scenes", 1), ("plugins", 4)]);
            let now = map(&[("scenes", 2), ("plugins", 4), ("probes", 0)]);
            assert_eq!(moved(&seen, &now), ["probes", "scenes"]);
        }

        /// The bumps run in another schema's transaction (as the main
        /// database's do): committed, they move the topics' counters and
        /// the change counter; rolled back, nothing.
        #[tokio::test]
        async fn bumps_move_the_counters_with_the_transaction() {
            let migrations = || crate::db::cluster_migrations().unwrap();
            let mut ran = 0;
            if let Some(store) = flwrs_core::postgres::test_store() {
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
                let bumps = bumps(&cluster).unwrap();
                let run = async |statement: &str, commit: bool| {
                    let mut c = other.get().await.unwrap();
                    let tx = c.transaction().await.unwrap();
                    tx.batch_execute(statement).await.unwrap();
                    if commit {
                        tx.commit().await.unwrap();
                    }
                };
                check("postgres", &cluster, &bumps, run).await;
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
                let bumps = bumps(&cluster).unwrap();
                let run = async |statement: &str, commit: bool| {
                    use flwrs_core::mysql::mysql_async::prelude::Queryable;
                    let mut c = other.get().await.unwrap();
                    c.query_drop("START TRANSACTION").await.unwrap();
                    c.query_drop(statement).await.unwrap();
                    c.query_drop(if commit { "COMMIT" } else { "ROLLBACK" })
                        .await
                        .unwrap();
                };
                check(var, &cluster, &bumps, run).await;
                ran += 1;
            }
            if ran == 0 {
                eprintln!("skipped: none of FLWRS_TEST_POSTGRES / _MYSQL / _MARIADB is set");
            }
        }

        async fn check(
            label: &str,
            cluster: &flwrs_core::db::Database,
            bumps: &[String; 4],
            run: impl AsyncFn(&str, bool),
        ) {
            let backbone = super::super::backbone::of(cluster).unwrap();
            let read = async || {
                (
                    backbone.feed().await.unwrap(),
                    backbone.version().await.unwrap(),
                )
            };
            let (feed, version) = read().await;
            assert_eq!(
                feed.values().copied().collect::<Vec<_>>(),
                [0, 0, 0],
                "{label}"
            );
            run(&bumps[0], true).await; // scenes
            let (feed, v1) = read().await;
            assert_eq!(
                (feed["scenes"], feed["plugins"], v1),
                (1, 0, version + 1),
                "{label}"
            );
            run(&bumps[3], true).await; // all: the change counter once
            let (feed, v2) = read().await;
            assert_eq!(
                (feed["scenes"], feed["plugins"], feed["probes"], v2),
                (2, 1, 1, v1 + 1),
                "{label}"
            );
            run(&bumps[1], false).await; // rolled back
            assert_eq!(read().await, (feed, v2), "{label}");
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
            feed::follow(rt.feed());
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
            collect_files(rt, shutdown.clone());
            sweep_caches(shutdown.clone());
            assign_scenes(rt, shutdown.clone());
            rt.run(addresses(rt), capabilities(), conditions(rt), shutdown)
                .await;
        }
        Ok(())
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
            map.insert(
                "features".into(),
                serde_json::to_value(crate::modules::server_config::api::features())
                    .unwrap_or_default(),
            );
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
    let queues = crate::modules::director::config::DirectorConfig::read().queue_store;
    [
        ("[db.main] store", main),
        ("[db.cluster] store", cluster),
        ("[director] queue_store", queues),
    ]
    .into_iter()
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
