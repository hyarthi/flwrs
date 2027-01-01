//! The director's engine: one worker per scene, so commands for a scene run
//! in order and a slow stop of one scene doesn't hold up the others.

use super::handle::{
    DirectorCommand, DirectorError, DrainStatus, FailedUpdate, Overview, PreflightIssue,
    PreflightRetryStatus, SceneState, SceneStatus, SceneSummary, StatsSnapshot, Usage,
};
use super::inject::InjectError;
use super::preflight::{WaitEnd, WaitProgress, gave_up_line, preflight_loop};
use super::queue::store::{LiveQueues, QueueBackend, Stored, StoredQueue};
use super::running::{Context, NodeFailure, ReloadError, RunningScene, nodes_to_start};
use crate::modules::configurator::{self, PreflightTarget};
use crate::modules::scene::service::{SceneSnapshot, Service as SceneService, ServiceError};
use crate::modules::supervisor::{NodeState, workdir};
use flwrs_core::store::StoreError;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

pub(crate) struct Engine {
    ctx: Context,
    scenes: &'static SceneService,
    /// When the shutdown began: drain-moves end in time for the cluster's
    /// `drain_timeout`.
    shutdown_at: std::sync::OnceLock<tokio::time::Instant>,
}

type Done = oneshot::Sender<Result<(), DirectorError>>;

/// A load held back by its pre-flight check. It runs on a task of its own,
/// so the scene's worker keeps answering commands.
struct Waiting {
    cancel: CancellationToken,
    task: JoinHandle<WaitEnd>,
    progress: watch::Receiver<WaitProgress>,
    snapshot: SceneSnapshot,
    dones: Vec<Done>,
}

impl Waiting {
    /// Stops the checks (their programs are killed); returns who's waiting.
    fn cancel(self) -> Vec<Done> {
        self.cancel.cancel();
        self.dones
    }
}

/// Resolves when the wait (if any) ends. Cancel-safe.
async fn wait_end(waiting: &mut Option<Waiting>) -> WaitEnd {
    match waiting {
        Some(w) => (&mut w.task).await.unwrap_or_else(|e| WaitEnd::Problems {
            issues: vec![PreflightIssue {
                node_id: String::new(),
                message: format!("the pre-flight check failed: {e}"),
                retryable: false,
            }],
            gave_up: None,
        }),
        None => std::future::pending().await,
    }
}

impl Engine {
    pub(crate) fn new(ctx: Context, scenes: &'static SceneService) -> Self {
        Self {
            ctx,
            scenes,
            shutdown_at: std::sync::OnceLock::new(),
        }
    }

    /// Cluster mode, once the shutdown began: when drain-moves must have
    /// ended, a little before the cluster stops waiting for its scenes
    /// (`[cluster] drain_timeout`) and gives their leases up.
    fn shutdown_deadline(&self) -> Option<tokio::time::Instant> {
        let at = *self.shutdown_at.get()?;
        let timeout = crate::modules::cluster::drain_timeout()?;
        let margin = (timeout / 5).min(std::time::Duration::from_secs(5));
        Some(at + timeout - margin)
    }

    /// Starts every enabled scene, then serves `commands` until `shutdown`
    /// (or until the command channel closes). Stops every scene before
    /// returning.
    pub(crate) async fn run(
        self,
        mut commands: mpsc::Receiver<DirectorCommand>,
        shutdown: CancellationToken,
    ) {
        let engine = Arc::new(self);
        engine.scenes.set_director_context(engine.ctx.clone());
        init_queue_stores(&engine).await;
        clean_nodes_dir(&engine).await;
        let mut workers: HashMap<String, mpsc::UnboundedSender<DirectorCommand>> = HashMap::new();
        let mut tasks = JoinSet::new();

        // Cluster mode: only the scenes this instance owns run here.
        if let Some(owned) = crate::modules::cluster::ownership() {
            let housekeeping = tokio::spawn(housekeeping(engine.clone()));
            let mut owner = Owner::new(owned, engine.scenes).await;
            for scene_id in owner.start() {
                dispatch(&engine, &mut workers, &mut tasks, reload(scene_id));
            }
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    command = commands.recv() => match command {
                        Some(command) => dispatch(&engine, &mut workers, &mut tasks, command),
                        None => break,
                    },
                    ids = owner.next() => match ids {
                        Some(ids) => {
                            for scene_id in ids {
                                dispatch(&engine, &mut workers, &mut tasks, reload(scene_id));
                            }
                        }
                        None => break,
                    },
                }
            }
            housekeeping.abort();
            let _ = engine.shutdown_at.set(tokio::time::Instant::now());
            log::info!("Director: stopping this instance's scenes");
            drop(workers);
            tasks.join_all().await;
            // Nothing runs here any more, whatever leases remain: a scene
            // assigned here just before the stop was never started, so no
            // worker reports it.
            crate::modules::cluster::director_stopped();
            return;
        }

        match engine.scenes.enabled_scene_ids().await {
            Ok(ids) => {
                log::info!("Director: starting {} enabled scenes", ids.len());
                for scene_id in ids {
                    let command = DirectorCommand::Reload {
                        scene_id,
                        done: None,
                    };
                    dispatch(&engine, &mut workers, &mut tasks, command);
                }
            }
            Err(err) => log::error!("Director: couldn't list the enabled scenes: {err}"),
        }

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                command = commands.recv() => match command {
                    Some(command) => dispatch(&engine, &mut workers, &mut tasks, command),
                    None => break,
                },
            }
        }

        log::info!("Director: stopping all scenes");
        drop(workers); // each worker stops its scene when its channel closes
        tasks.join_all().await;
        log::debug!("Director: stopped");
    }
}

fn reload(scene_id: String) -> DirectorCommand {
    DirectorCommand::Reload {
        scene_id,
        done: None,
    }
}

/// Cluster mode: which scenes to reload as ownership and scenes change.
struct Owner {
    owned: watch::Receiver<std::collections::BTreeMap<String, i64>>,
    held: std::collections::BTreeMap<String, i64>,
    /// The scenes the change log says changed.
    changes: tokio::sync::broadcast::Receiver<crate::modules::cluster::SceneChange>,
    scenes: &'static SceneService,
    /// Each scene's (revision, enabled), as last read.
    known: HashMap<String, (i64, bool)>,
    /// The slots of the scenes it runs (partitioned scenes on several
    /// hosts start or stop their one-host nodes as slot 0 comes and goes).
    slots: Option<watch::Receiver<Arc<crate::modules::slots::OwnedSlots>>>,
    slots_seen: Arc<crate::modules::slots::OwnedSlots>,
    /// The cool scenes' nodes with a replica here: a scene whose set
    /// changes reloads.
    replicas: Option<watch::Receiver<Replicas>>,
    replicas_seen: Replicas,
}

type Replicas = std::collections::BTreeMap<String, std::collections::BTreeMap<String, i64>>;

impl Owner {
    async fn new(
        owned: watch::Receiver<std::collections::BTreeMap<String, i64>>,
        scenes: &'static SceneService,
    ) -> Self {
        let mut owner = Self {
            owned,
            held: Default::default(),
            changes: crate::modules::cluster::scene_changes(),
            scenes,
            known: HashMap::new(),
            slots: crate::modules::cluster::slots_watch(),
            slots_seen: Default::default(),
            replicas: crate::modules::cluster::replicas_watch(),
            replicas_seen: Default::default(),
        };
        if let Some(slots) = &mut owner.slots {
            owner.slots_seen = slots.borrow_and_update().clone();
        }
        if let Some(replicas) = &mut owner.replicas {
            owner.replicas_seen = replicas.borrow_and_update().clone();
        }
        let held: Vec<String> = owner.owned.borrow().keys().cloned().collect();
        owner.known = owner.versions(&held).await.unwrap_or_default();
        owner
    }

    /// The revisions of these scenes (gone ones left out).
    async fn versions(&self, ids: &[String]) -> Option<HashMap<String, (i64, bool)>> {
        match self.scenes.scene_versions_of(ids).await {
            Ok(v) => Some(v),
            Err(e) => {
                log::warn!("Director: couldn't read the scenes' revisions: {e}");
                None
            }
        }
    }

    /// The scenes owned at the start.
    fn start(&mut self) -> Vec<String> {
        self.held = self.owned.borrow_and_update().clone();
        if !self.held.is_empty() {
            log::info!(
                "Director: starting the {} scene(s) this instance owns",
                self.held.len()
            );
        }
        self.held.keys().cloned().collect()
    }

    /// The next scenes to reload: taken, given up (stopped by the reload),
    /// or changed elsewhere while owned. `None` once ownership is gone.
    async fn next(&mut self) -> Option<Vec<String>> {
        loop {
            tokio::select! {
                r = self.owned.changed() => {
                    r.ok()?;
                    let now = self.owned.borrow_and_update().clone();
                    let ids: Vec<String> = now
                        .iter()
                        .filter(|(id, epoch)| self.held.get(*id) != Some(epoch))
                        .map(|(id, _)| id.clone())
                        .chain(self.held.keys().filter(|id| !now.contains_key(*id)).cloned())
                        .collect();
                    self.held = now;
                    if !ids.is_empty() {
                        return Some(ids);
                    }
                }
                Some(now) = watch_changed(&mut self.slots) => {
                    let ids: Vec<String> = self
                        .held
                        .keys()
                        .filter(|id| now.get(*id) != self.slots_seen.get(*id))
                        .cloned()
                        .collect();
                    self.slots_seen = now;
                    if !ids.is_empty() {
                        return Some(ids);
                    }
                }
                Some(now) = watch_changed(&mut self.replicas) => {
                    let ids: Vec<String> = self
                        .held
                        .keys()
                        .filter(|id| now.get(*id) != self.replicas_seen.get(*id))
                        .cloned()
                        .collect();
                    self.replicas_seen = now;
                    if !ids.is_empty() {
                        return Some(ids);
                    }
                }
                change = self.changes.recv() => {
                    use crate::modules::cluster::SceneChange;
                    use tokio::sync::broadcast::error::RecvError;
                    // Only the scenes held here that changed are read again.
                    let held: Vec<String> = match change {
                        Ok(SceneChange::Some(ids)) => {
                            self.held.keys().filter(|id| ids.contains(*id)).cloned().collect()
                        }
                        Ok(SceneChange::All) | Err(RecvError::Lagged(_)) => {
                            self.held.keys().cloned().collect()
                        }
                        Err(RecvError::Closed) => return None,
                    };
                    if held.is_empty() {
                        continue;
                    }
                    let Some(now) = self.versions(&held).await else { continue };
                    let ids: Vec<String> = held
                        .into_iter()
                        .filter(|id| now.get(id) != self.known.get(id))
                        .collect();
                    for id in &ids {
                        match now.get(id) {
                            Some(v) => self.known.insert(id.clone(), *v),
                            None => self.known.remove(id),
                        };
                    }
                    if !ids.is_empty() {
                        return Some(ids);
                    }
                }
            }
        }
    }
}

/// A watch's next value (never without cluster mode).
async fn watch_changed<T: Clone>(rx: &mut Option<watch::Receiver<T>>) -> Option<T> {
    match rx {
        Some(r) => match r.changed().await {
            Ok(()) => Some(r.borrow_and_update().clone()),
            Err(_) => {
                *rx = None;
                std::future::pending().await
            }
        },
        None => std::future::pending().await,
    }
}

/// Sets up every queue store, then (on a single server) drops what no live
/// queue owns there (scenes and nodes that are gone). Everything else
/// stays: durable queues replay it (disabled scenes keep theirs until they
/// run). In cluster mode other instances use the stores meanwhile, so the
/// assigner collects them instead ([`collect_queues`]).
async fn init_queue_stores(engine: &Engine) {
    let live = if crate::modules::cluster::ownership().is_some() {
        None
    } else {
        match engine.scenes.live_nodes().await {
            Ok(live) => Some(live),
            Err(err) => {
                log::warn!(
                    "Director: can't list the scenes, so queue stores keep their leftovers: {err}"
                );
                None
            }
        }
    };
    for store in engine.ctx.spill.stores.all() {
        if let Err(err) = store.init().await {
            log::error!(
                "Director: couldn't set up queue store {}: {err}",
                store.name()
            );
            continue;
        }
        if let Some(live) = &live {
            store.collect_garbage(live).await;
            collect_pull(&**store, live).await;
            drop_dedup(&**store, dedup_nodes(&**store).await, live).await;
        }
    }
    if let Some(live) = &live {
        crate::modules::plugin_state::collect_logged(live).await;
    }
    for store in engine.ctx.tunnel_logs.all() {
        if let Err(err) = store.init().await {
            log::error!(
                "Director: couldn't set up tunnel log store {}: {err}",
                store.name()
            );
        }
    }
    if live.is_some() {
        collect_tunnel_logs(engine).await;
    }
}

/// Drops the logs of tunnels no live log sink names (in that store), and
/// the places of readers that are gone (no live log source of that scene
/// and node). What each store keeps is listed before the scenes are read,
/// so a log opened meanwhile is never picked. On a single server at start;
/// in cluster mode on the assigner, now and then.
async fn collect_tunnel_logs(engine: &Engine) {
    let logs = &engine.ctx.tunnel_logs;
    let mut listed = vec![];
    for store in logs.all() {
        match store.tunnels().await {
            Ok(ids) => listed.push((store.clone(), ids)),
            Err(err) => log::warn!(
                "Director: couldn't list the tunnel logs of store {}: {err}",
                store.name()
            ),
        }
    }
    let in_use = match engine.scenes.tunnel_logs_in_use().await {
        Ok(in_use) => in_use,
        Err(err) => {
            log::warn!("Director: couldn't list the tunnels; their logs aren't collected: {err}");
            return;
        }
    };
    let readers_of = |store: &str, id: &str| {
        in_use.iter().find_map(|((s, i), readers)| {
            (logs.store_of(s.as_deref()) == store && i == id).then_some(readers)
        })
    };
    for (store, ids) in listed {
        for id in ids {
            let Some(live) = readers_of(store.name(), &id) else {
                match logs.drop_tunnel(store.name(), &id).await {
                    Ok(()) => log::info!(
                        "Director: dropped the log of tunnel {id} (store {}): no sink uses it",
                        store.name()
                    ),
                    Err(err) => log::warn!(
                        "Director: couldn't drop the log of tunnel {id} (store {}): {err}",
                        store.name()
                    ),
                }
                continue;
            };
            let log = match logs.open(Some(store.name()), &id).await {
                Ok(log) => log,
                Err(err) => {
                    log::warn!("Director: couldn't open the log of tunnel {id}: {err}");
                    continue;
                }
            };
            let gone: Vec<String> = match log.readers().await {
                Ok(readers) => readers
                    .into_iter()
                    .map(|r| r.reader)
                    .filter(|r| !live.contains(r))
                    .collect(),
                Err(err) => {
                    log::warn!("Director: couldn't list the readers of tunnel {id}: {err}");
                    continue;
                }
            };
            if !gone.is_empty()
                && let Err(err) = log.drop_readers(&gone).await
            {
                log::warn!("Director: couldn't drop old readers of tunnel {id}: {err}");
            }
        }
    }
}

/// Removes the folders of scenes and nodes that no longer exist. A disabled
/// scene's nodes keep theirs. In cluster mode (at start, and now and then
/// after) scenes running here are left alone, and a scene that moved to
/// another instance a while ago loses its folders here too (what a plugin
/// kept there is behind the new owner's by then).
async fn clean_nodes_dir(engine: &Engine) {
    let cluster = crate::modules::cluster::ownership().is_some();
    let dir = engine.ctx.nodes_dir.clone();
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return; // not created yet
    };
    let mut orphans: Vec<(String, Option<Vec<String>>)> = vec![];
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry.path().is_dir() {
            continue;
        }
        let scene_id = entry.file_name().to_string_lossy().into_owned();
        if cluster && crate::modules::cluster::owns(&scene_id) {
            continue;
        }
        match engine.scenes.snapshot(&scene_id).await {
            Err(ServiceError::NotFound(_)) => orphans.push((scene_id, None)),
            Ok(_) if cluster && crate::modules::cluster::moved_away(&scene_id, MOVED_AWAY) => {
                orphans.push((scene_id, None))
            }
            Ok(snapshot) => {
                let Ok(mut nodes) = tokio::fs::read_dir(entry.path()).await else {
                    continue;
                };
                let mut gone = vec![];
                while let Ok(Some(node)) = nodes.next_entry().await {
                    let name = node.file_name().to_string_lossy().into_owned();
                    let node_id = name.strip_suffix(".links").unwrap_or(&name).to_string();
                    if !snapshot.nodes.iter().any(|n| n.id == node_id) && !gone.contains(&node_id) {
                        gone.push(node_id);
                    }
                }
                if !gone.is_empty() {
                    orphans.push((scene_id, Some(gone)));
                }
            }
            Err(err) => log::warn!("Director: can't check node folders of {scene_id}: {err}"),
        }
    }
    if orphans.is_empty() {
        return;
    }
    let shown = dir.display().to_string();
    let removed = tokio::task::spawn_blocking(move || {
        let mut removed = 0;
        for (scene_id, nodes) in orphans {
            let result = match nodes {
                None => workdir::remove_scene(&dir, &scene_id).map(|()| 1),
                Some(nodes) => nodes.iter().try_fold(0, |n, node| {
                    workdir::remove(&dir.join(&scene_id).join(node)).map(|()| n + 1)
                }),
            };
            match result {
                Ok(n) => removed += n,
                Err(err) => {
                    log::warn!("Director: couldn't remove node folders of {scene_id}: {err}")
                }
            }
        }
        removed
    })
    .await
    .unwrap_or(0);
    if removed > 0 {
        log::info!("Director: removed {removed} orphaned node folder(s) from {shown}");
    }
}

/// Cluster mode: how often the housekeeping runs.
const HOUSEKEEPING_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Cluster mode: how long ago a scene must have moved to another instance
/// before this one drops its node folders (long past its stop here).
const MOVED_AWAY: std::time::Duration = std::time::Duration::from_secs(600);

/// Cluster mode, now and then: this instance's node folders
/// ([`clean_nodes_dir`]), and on the assigner the shared queue stores
/// ([`collect_queues`]).
async fn housekeeping(engine: Arc<Engine>) {
    let mut every = tokio::time::interval(HOUSEKEEPING_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every.tick().await; // the start did both
    loop {
        every.tick().await;
        clean_nodes_dir(&engine).await;
        if crate::modules::cluster::is_assigner() {
            collect_queues(&engine).await;
            collect_tunnel_logs(&engine).await;
        }
    }
}

/// Cluster mode, on the assigner: drops the stored queues of nodes and
/// scenes that are gone, the spill queues of scenes no instance holds a
/// lease on (nothing reads them: an owner starts its spill queues afresh),
/// queues of instances that are gone (spill ones, and durable ones whose
/// rows the slots' next hosts have taken over), the fences of gone scenes,
/// and the lease rows of scenes gone for a day.
/// Durable queues of existing nodes stay (they're delivered when their
/// scene runs). What each store keeps is listed first, before the scenes
/// and leases are read, so a queue opened meanwhile is never picked.
async fn collect_queues(engine: &Engine) {
    let mut listed = vec![];
    // Pull queues, listed before the scenes are read, like the others.
    let mut pull_listed = vec![];
    for store in engine.ctx.spill.stores.all() {
        if let Some(pull) = store.pull() {
            match pull.pull_queues().await {
                Ok(queues) => pull_listed.push((store.clone(), queues)),
                Err(err) => log::warn!(
                    "Director: couldn't list the shared queues of store {}: {err}",
                    store.name()
                ),
            }
        }
    }
    let mut keys_listed = vec![];
    for store in engine.ctx.spill.stores.all() {
        keys_listed.push((store.clone(), dedup_nodes(&**store).await));
    }
    for store in engine.ctx.spill.stores.all() {
        match store.stored().await {
            Ok(stored) => listed.push((store, stored)),
            Err(err) => log::warn!(
                "Director: couldn't list the queues of store {}: {err}",
                store.name()
            ),
        }
    }
    let held = match crate::modules::cluster::held_scenes().await {
        Ok(held) => held,
        Err(err) => {
            log::warn!("Director: couldn't read the scene leases; queues not collected: {err}");
            return;
        }
    };
    let live = match engine.scenes.live_nodes().await {
        Ok(live) => live,
        Err(err) => {
            log::warn!("Director: couldn't list the scenes; queues not collected: {err}");
            return;
        }
    };
    let instances = match crate::modules::cluster::live_instances().await {
        Ok(instances) => instances,
        Err(err) => {
            log::warn!("Director: couldn't read the instances; queues not collected: {err}");
            return;
        }
    };
    for (store, pull) in pull_listed {
        drop_pull(&*store, pull, &live).await;
    }
    for (store, nodes) in keys_listed {
        drop_dedup(&*store, nodes, &live).await;
    }
    for (store, stored) in listed {
        let (queues, fences) = garbage(stored, &live, &held, instances.as_ref());
        if queues.is_empty() && fences.is_empty() {
            continue;
        }
        match store.collect(&queues, &fences).await {
            Ok(events) => log::info!(
                "Director: store {}: dropped {} unused queue(s) ({events} events) and {} old fence(s)",
                store.name(),
                queues.len(),
                fences.len()
            ),
            Err(err) => log::warn!(
                "Director: couldn't collect the queues of store {}: {err}",
                store.name()
            ),
        }
    }
    crate::modules::plugin_state::collect_logged(&live).await;
    let scenes = live.into_keys().collect();
    match crate::modules::cluster::prune_scene_leases(&scenes).await {
        Ok(0) => {}
        Ok(n) => log::info!("Director: deleted the leases of {n} scene(s) gone for a day"),
        Err(err) => log::warn!("Director: couldn't prune old scene leases: {err}"),
    }
}

/// Drops a store's pull queues (cool scenes' shared queues) of nodes that
/// are gone: the director never drops one (replicas elsewhere share it).
async fn collect_pull(store: &dyn QueueBackend, live: &LiveQueues) {
    let Some(pull) = store.pull() else { return };
    match pull.pull_queues().await {
        Ok(queues) => drop_pull(store, queues, live).await,
        Err(err) => log::warn!(
            "Director: couldn't list the shared queues of store {}: {err}",
            store.name()
        ),
    }
}

/// The nodes whose seen idempotency keys a store keeps.
async fn dedup_nodes(store: &dyn QueueBackend) -> Vec<(String, String)> {
    let Some(keys) = store.dedup() else {
        return vec![];
    };
    keys.nodes().await.unwrap_or_else(|err| {
        log::warn!(
            "Director: couldn't list the idempotency keys of store {}: {err}",
            store.name()
        );
        vec![]
    })
}

/// Drops the seen keys of those of `listed` that aren't live.
async fn drop_dedup(store: &dyn QueueBackend, listed: Vec<(String, String)>, live: &LiveQueues) {
    let Some(keys) = store.dedup() else { return };
    for (scene, node) in listed {
        if live.get(&scene).is_some_and(|nodes| nodes.contains(&node)) {
            continue;
        }
        if let Err(err) = keys.clear(&scene, Some(&node)).await {
            log::warn!(
                "Director: couldn't drop the idempotency keys of gone node {scene}/{node} in store {}: {err}",
                store.name()
            );
        }
    }
}

/// Drops those of `listed` whose node isn't live.
async fn drop_pull(
    store: &dyn QueueBackend,
    listed: Vec<super::queue::pull::PullQueue>,
    live: &LiveQueues,
) {
    let Some(pull) = store.pull() else { return };
    let gone: Vec<_> = listed
        .into_iter()
        .filter(|q| {
            !live
                .get(&q.scene)
                .is_some_and(|nodes| nodes.contains(&q.node))
        })
        .map(|q| q.place)
        .collect();
    if gone.is_empty() {
        return;
    }
    match pull.drop_pull(&gone).await {
        Ok(events) => log::info!(
            "Director: store {}: dropped {} shared queue(s) of gone nodes ({events} events)",
            store.name(),
            gone.len()
        ),
        Err(err) => log::warn!(
            "Director: couldn't drop the shared queues of store {}: {err}",
            store.name()
        ),
    }
}

/// What [`collect_queues`] drops of what a store keeps: queues of gone
/// nodes, spill queues of scenes nobody holds, fences of gone scenes.
/// Outbound queues' scene ids start with this (`tunnel_remote`).
const OUTBOUND_PREFIX: &str = "~";

fn garbage(
    stored: Stored,
    live: &LiveQueues,
    held: &std::collections::HashSet<String>,
    instances: Option<&std::collections::HashSet<String>>,
) -> (Vec<StoredQueue>, Vec<(String, i32, i64)>) {
    // Opened by an instance that's gone: a spill queue nobody reads, or a
    // durable one emptied (its slots' next hosts took its rows over).
    let gone = |q: &StoredQueue| {
        q.owner
            .as_ref()
            .zip(instances)
            .is_some_and(|(owner, live)| !live.contains(owner))
            && (!q.durable || q.empty)
    };
    // A cool scene's tunnel source keeps its queue under its own unit,
    // `<scene>/<node>`: its scene's.
    fn scene_of(scene: &str) -> &str {
        scene.split_once('/').map_or(scene, |(scene, _)| scene)
    }
    // A push sink's queues for subscribers elsewhere (cluster mode) go
    // with their sink or their subscriber, and count as their sink scene's.
    let outbound = |scene: &str, node: &str| -> Option<(bool, String)> {
        #[cfg(feature = "cluster")]
        {
            let ((sink_scene, _), _) = super::tunnel_remote::parse(scene, node)?;
            let live = super::tunnel_remote::outbound_is_live(scene, node, live)?;
            Some((live, sink_scene))
        }
        #[cfg(not(feature = "cluster"))]
        {
            let _ = (scene, node);
            None
        }
    };
    let queues = stored
        .queues
        .into_iter()
        .filter(|q| match outbound(&q.scene, &q.node) {
            Some((is_live, sink_scene)) => {
                !is_live || (!q.durable && !held.contains(&sink_scene)) || gone(q)
            }
            None => {
                !live
                    .get(scene_of(&q.scene))
                    .is_some_and(|nodes| nodes.contains(&q.node))
                    || (!q.durable && !held.contains(scene_of(&q.scene)))
                    || gone(q)
            }
        })
        .collect();
    let fences = stored
        .fences
        .into_iter()
        .filter(|(scene, _, _)| {
            let scene = scene
                .strip_prefix(OUTBOUND_PREFIX)
                .and_then(|s| s.split_once('/'))
                .map_or_else(|| scene_of(scene), |(sink_scene, _)| sink_scene);
            !live.contains_key(scene)
        })
        .collect();
    (queues, fences)
}

fn dispatch(
    engine: &Arc<Engine>,
    workers: &mut HashMap<String, mpsc::UnboundedSender<DirectorCommand>>,
    tasks: &mut JoinSet<()>,
    command: DirectorCommand,
) {
    let command = match command {
        DirectorCommand::Ping { reply } => {
            let _ = reply.send(());
            return;
        }
        other => other,
    };
    let scene_id = match &command {
        DirectorCommand::Ping { .. } => unreachable!("answered above"),
        DirectorCommand::Reload { scene_id, .. }
        | DirectorCommand::Stop { scene_id, .. }
        | DirectorCommand::Status { scene_id, .. }
        | DirectorCommand::Inject { scene_id, .. }
        | DirectorCommand::Purge { scene_id, .. } => scene_id.clone(),
        DirectorCommand::Overview { .. } | DirectorCommand::Snapshot { .. } => {
            // Asks every scene worker on a task of its own, so the command
            // loop keeps going meanwhile.
            let workers: Vec<_> = workers
                .iter()
                .map(|(id, tx)| (id.clone(), tx.clone()))
                .collect();
            let engine = engine.clone();
            tokio::spawn(async move {
                let snapshot = gather(&engine, workers).await;
                match command {
                    DirectorCommand::Overview { reply } => {
                        let _ = reply.send(snapshot.overview);
                    }
                    DirectorCommand::Snapshot { reply } => {
                        let _ = reply.send(snapshot);
                    }
                    _ => unreachable!(),
                }
            });
            return;
        }
    };
    if !workers.contains_key(&scene_id) {
        match command {
            DirectorCommand::Status { reply, .. } => {
                let _ = reply.send(None); // never loaded
                return;
            }
            DirectorCommand::Inject { reply, .. } => {
                let _ = reply.send(Err(InjectError::NotRunning));
                return;
            }
            _ => {}
        }
        let (tx, rx) = mpsc::unbounded_channel();
        tasks.spawn(scene_worker(engine.clone(), scene_id.clone(), rx));
        workers.insert(scene_id.clone(), tx);
    }
    if let Some(worker) = workers.get(&scene_id)
        && worker.send(command).is_err()
    {
        log::error!("Director: the worker for scene [{scene_id}] is gone");
    }
}

async fn scene_worker(
    engine: Arc<Engine>,
    scene_id: String,
    mut commands: mpsc::UnboundedReceiver<DirectorCommand>,
) {
    let mut running: Option<RunningScene> = None;
    let mut errors: Vec<String> = vec![];
    let mut backlog: VecDeque<DirectorCommand> = VecDeque::new();
    let mut waiting: Option<Waiting> = None;
    // The problems behind a `FAILED` from a pre-flight check.
    let mut issues: Vec<PreflightIssue> = vec![];
    // An update the running scene couldn't take: it keeps its old graph.
    let mut failed_update: Option<FailedUpdate> = None;
    // Nodes that reached `Failed`.
    let (node_failed, mut node_failures) = mpsc::unbounded_channel();
    loop {
        engine
            .scenes
            .publish_running(&scene_id, running.as_ref().map(|r| r.view()));
        if let Some(scene) = running.as_mut() {
            scene.watch_started(&node_failed);
        }
        let command = match backlog.pop_front() {
            Some(command) => command,
            None => tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(command) => command,
                    None => break,
                },
                Some(failure) = node_failures.recv() => {
                    on_node_failed(&scene_id, failure, &mut running, &mut errors).await;
                    if running.is_none() {
                        failed_update = None;
                        issues.clear();
                    }
                    continue;
                }
                end = wait_end(&mut waiting) => {
                    let wait = waiting.take().expect("a wait just ended");
                    let result = finish_wait(
                        &engine, &scene_id, end, &wait.snapshot,
                        &mut running, &mut errors, &mut issues, &mut failed_update,
                    )
                    .await;
                    for done in wait.dones {
                        let _ = done.send(result.clone());
                    }
                    continue;
                }
            },
        };
        match command {
            DirectorCommand::Reload { done, .. } => {
                // Several queued reloads (e.g. a burst of edits) apply once,
                // with the latest graph.
                let mut dones: Vec<Done> = done.into_iter().collect();
                while let Ok(next) = commands.try_recv() {
                    match next {
                        DirectorCommand::Reload { done, .. } => dones.extend(done),
                        other => {
                            backlog.push_back(other);
                            break;
                        }
                    }
                }
                // A newer graph replaces what was being waited for.
                if let Some(wait) = waiting.take() {
                    dones.extend(wait.cancel());
                }
                issues.clear();
                let inbox = Inbox {
                    commands: &mut commands,
                    backlog: &mut backlog,
                };
                let result = match load(&engine, &scene_id, &mut running, &mut errors, inbox).await
                {
                    Err(result) => result,
                    Ok(snapshot) => {
                        let targets = preflight_targets(&engine, running.as_ref(), &snapshot);
                        if targets.is_empty() {
                            let applied = apply(
                                &engine,
                                &scene_id,
                                &snapshot,
                                &mut running,
                                &mut errors,
                                &mut failed_update,
                            )
                            .await;
                            if applied.is_ok() {
                                failed_update = None;
                            }
                            applied
                        } else {
                            waiting = Some(start_wait(
                                &engine,
                                targets,
                                snapshot,
                                std::mem::take(&mut dones),
                            ));
                            Ok(())
                        }
                    }
                };
                if running.is_none() {
                    failed_update = None;
                }
                for done in dones {
                    let _ = done.send(result.clone());
                }
            }
            DirectorCommand::Stop { done, .. } => {
                if let Some(wait) = waiting.take() {
                    for done in wait.cancel() {
                        let _ = done.send(Ok(()));
                    }
                }
                if let Some(scene) = running.take() {
                    scene.stop().await;
                }
                errors.clear();
                issues.clear();
                failed_update = None;
                if let Some(done) = done {
                    let _ = done.send(Ok(()));
                }
            }
            DirectorCommand::Overview { .. }
            | DirectorCommand::Snapshot { .. }
            | DirectorCommand::Ping { .. } => {} // answered by the engine
            DirectorCommand::Inject {
                node_id,
                what,
                reply,
                ..
            } => {
                // Sent on a task of its own: a script, or a full router, mustn't
                // hold up the scene's commands.
                match running
                    .as_ref()
                    .map(|scene| scene.inject_target(&node_id, what))
                {
                    None => {
                        let _ = reply.send(Err(InjectError::NotRunning));
                    }
                    Some(Err(e)) => {
                        let _ = reply.send(Err(e));
                    }
                    Some(Ok((target, make, preset))) => {
                        tokio::spawn(async move {
                            let sent = target.send(make, preset, true).await;
                            let _ = reply.send(sent.map(Option::unwrap_or_default));
                        });
                    }
                }
            }
            DirectorCommand::Purge { node_id, reply, .. } => {
                let purged = match running.as_ref() {
                    Some(scene) => scene.purge(node_id.as_deref()).await,
                    None => match purge_stored(&engine, &scene_id, node_id.as_deref()).await {
                        Ok(purged) => purged,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            continue;
                        }
                    },
                };
                if purged > 0 {
                    log::info!(
                        "Director: purged {purged} queued events of scene [{scene_id}]{}",
                        node_id.map_or(String::new(), |n| format!(" node [{n}]"))
                    );
                }
                let _ = reply.send(Ok(purged));
            }
            DirectorCommand::Status { reply, .. } => {
                let progress = waiting.as_ref().map(|w| w.progress.borrow().clone());
                let status = SceneStatus {
                    state: match (&progress, &running, errors.is_empty()) {
                        (Some(_), ..) => SceneState::Waiting,
                        (None, Some(_), _) => SceneState::Running,
                        (None, None, true) => SceneState::Stopped,
                        (None, None, false) => SceneState::Failed,
                    },
                    errors: match &progress {
                        Some(p) => p.issues.iter().map(PreflightIssue::line).collect(),
                        None => errors.clone(),
                    },
                    max_hops: running.as_ref().map(|r| r.max_hops()),
                    nodes: running.as_ref().map(|r| r.reports()).unwrap_or_default(),
                    preflight: match &progress {
                        Some(p) => p.issues.clone(),
                        None => issues.clone(),
                    },
                    preflight_retry: progress.map(|p| p.retry),
                    failed_update: failed_update.clone(),
                    drain: None,
                    partition: running.as_ref().and_then(|r| r.partition_status()),
                };
                let _ = reply.send(Some(status));
            }
        }
    }
    engine.scenes.publish_running(&scene_id, None);
    if let Some(wait) = waiting.take() {
        wait.cancel();
    }
    if let Some(mut scene) = running {
        if crate::modules::cluster::enabled() {
            // The scene goes to another instance.
            drain_move(&engine, &scene_id, &mut scene, None).await;
            scene.stop_for_move().await;
        } else {
            scene.stop().await;
        }
    }
    crate::modules::cluster::scene_stopped(&scene_id);
}

/// A scene worker's commands, for a drain-move to answer meanwhile.
pub(super) struct Inbox<'a> {
    pub commands: &'a mut mpsc::UnboundedReceiver<DirectorCommand>,
    pub backlog: &'a mut VecDeque<DirectorCommand>,
}

/// How often a drain-move looks at the scene's queues.
const DRAIN_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// How a drain ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DrainOutcome {
    /// The memory and spill queues emptied.
    Drained,
    /// The deadline came first: what's left is lost.
    TimedOut,
    /// The scene's lease went (another instance may run it now).
    LeaseGone,
    /// The scene is to stop (disabled, deleted).
    Stopped,
}

/// Cluster mode: before a scene that's leaving this instance stops, its
/// ingest stops and its memory and spill queues empty (transforms and sinks
/// run on), so the move loses none of their events. Durable queues move
/// with the scene, so a scene with nothing else doesn't wait. Bounded by
/// the scene's `defaults.drain_timeout`, else `[cluster] drain_timeout`
/// (at a shutdown, by what's left of the latter): past it the move goes on
/// and what's left is lost.
async fn drain_move(
    engine: &Engine,
    scene_id: &str,
    scene: &mut RunningScene,
    inbox: Option<Inbox<'_>>,
) -> Option<DrainOutcome> {
    let timeout = crate::modules::cluster::drain_timeout()?; // a single server: nothing moves
    if !scene.drains() || !crate::modules::cluster::holds_lease(scene_id) {
        return None;
    }
    let timeout = scene.drain_timeout().unwrap_or(timeout);
    let started = tokio::time::Instant::now();
    log::info!("Director: scene [{scene_id}] is moving: its ingest stops while its queues empty");
    let outcome = drain(
        scene_id,
        scene,
        || {
            engine
                .shutdown_deadline()
                .map_or(started + timeout, |d| d.min(started + timeout))
        },
        || crate::modules::cluster::holds_lease(scene_id),
        inbox,
    )
    .await;
    let gap = started.elapsed();
    log::info!(
        "Director: scene [{scene_id}] drain-move ended ({outcome:?}) after {} ms",
        gap.as_millis()
    );
    crate::modules::cluster::drain_moved(gap, outcome == DrainOutcome::TimedOut);
    Some(outcome)
}

/// A drain: stops the scene's ingest, then waits until its memory and
/// spill queues are empty, until `deadline()`, while `holds()` (the lease),
/// or until a `Stop` comes. Meanwhile it answers `inbox`'s status, inject
/// and purge requests and keeps the rest for afterwards.
pub(super) async fn drain(
    scene_id: &str,
    scene: &mut RunningScene,
    deadline: impl Fn() -> tokio::time::Instant,
    holds: impl Fn() -> bool,
    mut inbox: Option<Inbox<'_>>,
) -> DrainOutcome {
    let started = tokio::time::Instant::now();
    let start_time = chrono::Utc::now().timestamp_millis();
    scene.stop_ingest().await;
    let mut empty_once = false;
    loop {
        let deadline = deadline();
        let pending = scene.undrained();
        if pending == 0 {
            // Twice in a row: nothing was on its way between two queues.
            if empty_once {
                return DrainOutcome::Drained;
            }
            empty_once = true;
        } else {
            empty_once = false;
        }
        if !holds() {
            return DrainOutcome::LeaseGone;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            log::warn!(
                "Director: scene [{scene_id}]: its queues didn't empty in time ({pending} event(s) left)"
            );
            return DrainOutcome::TimedOut;
        }
        let next = (now + DRAIN_POLL).min(deadline);
        let open = inbox
            .as_mut()
            .filter(|i| !(i.commands.is_closed() && i.commands.is_empty()));
        let Some(inbox) = open else {
            tokio::time::sleep_until(next).await;
            continue;
        };
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {}
            command = inbox.commands.recv() => match command {
                None => {} // shutting down: the deadline says how long
                Some(DirectorCommand::Status { reply, .. }) => {
                    let allowed = deadline.saturating_duration_since(started);
                    let _ = reply.send(Some(SceneStatus {
                        state: SceneState::Running,
                        errors: vec![],
                        max_hops: Some(scene.max_hops()),
                        nodes: scene.reports(),
                        preflight: vec![],
                        preflight_retry: None,
                        failed_update: None,
                        drain: Some(DrainStatus {
                            start_time,
                            deadline_time: start_time + allowed.as_millis() as i64,
                            pending,
                        }),
                        partition: scene.partition_status(),
                    }));
                }
                Some(DirectorCommand::Inject { reply, .. }) => {
                    let _ = reply.send(Err(InjectError::NotRunning));
                }
                Some(DirectorCommand::Purge { node_id, reply, .. }) => {
                    let _ = reply.send(Ok(scene.purge(node_id.as_deref()).await));
                }
                Some(stop @ DirectorCommand::Stop { .. }) => {
                    inbox.backlog.push_back(stop);
                    return DrainOutcome::Stopped;
                }
                Some(other) => inbox.backlog.push_back(other),
            },
        }
    }
}

/// Drops what's stored for a scene that doesn't run here (or one node's).
/// In cluster mode under the scene's fence ([`cluster::purge_fence`]):
/// refused while another instance runs it, and never dropping what an
/// owner taking it over meanwhile adopted.
///
/// [`cluster::purge_fence`]: crate::modules::cluster::purge_fence
async fn purge_stored(
    engine: &Engine,
    scene_id: &str,
    node_id: Option<&str>,
) -> Result<u64, DirectorError> {
    use crate::modules::cluster::PurgeRefused;
    let fence = crate::modules::cluster::purge_fence(scene_id)
        .await
        .map_err(|e| match e {
            PurgeRefused::Elsewhere(m) => DirectorError::Conflict(m),
            PurgeRefused::Unavailable(m) => DirectorError::Failed(m),
        })?;
    let mut purged = 0;
    let fence = fence.map(super::queue::store::Fencing::Epoch);
    for store in engine.ctx.spill.stores.all() {
        // A cool scene's tunnel sources keep theirs under units of their
        // own (`<scene>/<node>`).
        let units = match &fence {
            Some(_) => units_of(&**store, scene_id, node_id).await,
            None => Default::default(),
        };
        for (unit, node) in units {
            match store.drop_stored(&unit, Some(&node), fence.clone()).await {
                Ok(n) => purged += n,
                Err(err) => log::warn!(
                    "Director: couldn't drop the stored queue of [{unit}] in store {}: {err}",
                    store.name()
                ),
            }
        }
        match store.drop_stored(scene_id, node_id, fence.clone()).await {
            Ok(n) => purged += n,
            Err(err @ StoreError::Fenced(_)) => {
                return Err(DirectorError::Conflict(format!(
                    "the scene runs on another instance now ({err}); purge it there"
                )));
            }
            Err(err) => log::warn!(
                "Director: couldn't drop the stored queues of [{scene_id}] in store {}: {err}",
                store.name()
            ),
        }
        if let Some(keys) = store.dedup()
            && let Err(err) = keys.clear(scene_id, node_id).await
        {
            log::warn!(
                "Director: couldn't drop the idempotency keys of [{scene_id}] in store {}: {err}",
                store.name()
            );
        }
    }
    Ok(purged)
}

/// The queues a store keeps under a node's own unit (`<scene>/<node>`) for
/// `scene_id` (or one node of it): (unit, node).
async fn units_of(
    store: &dyn QueueBackend,
    scene_id: &str,
    node_id: Option<&str>,
) -> std::collections::BTreeSet<(String, String)> {
    let stored = match store.stored().await {
        Ok(stored) => stored,
        Err(err) => {
            log::warn!(
                "Director: couldn't list the queues of store {}: {err}",
                store.name()
            );
            return Default::default();
        }
    };
    stored
        .queues
        .into_iter()
        .filter(|q| {
            q.scene
                .split_once('/')
                .is_some_and(|(scene, _)| scene == scene_id)
                && node_id.is_none_or(|n| n == q.node)
        })
        .map(|q| (q.scene, q.node))
        .collect()
}

/// A node has failed for good. A critical one stops the scene (`FAILED`,
/// saying what a person needs to know; after a reload the change stays
/// committed, nothing is rolled back). Any other is taken offline and the
/// scene runs on.
async fn on_node_failed(
    scene_id: &str,
    failure: NodeFailure,
    running: &mut Option<RunningScene>,
    errors: &mut Vec<String>,
) {
    let node_id = failure.node_id.as_str();
    let Some(scene) = running.as_mut() else {
        return;
    };
    // Reported for a node since replaced by another reload: not this one.
    let Some(critical) = scene.failed_critical(node_id) else {
        return;
    };
    if !critical {
        log::warn!(
            "Director: scene [{scene_id}]: node {node_id} failed and is offline; the scene runs on"
        );
        scene.take_offline(node_id).await;
        return;
    }
    let Some(report) = scene.reports().into_iter().find(|n| n.node_id == node_id) else {
        return;
    };
    let last = report
        .status
        .last_error
        .unwrap_or_else(|| "no error reported".into());
    let stderr = crate::modules::node_logs::snapshot(node_id)
        .into_iter()
        .rev()
        .find(|r| r.source == crate::modules::node_logs::Source::Stderr)
        .map(|r| format!("; last stderr: {}", r.message))
        .unwrap_or_default();
    let message = if failure.after_swap {
        format!(
            "critical node {node_id} failed after the switch-over to the new version and never started: {last}{stderr}. \
             The previous process may not have released a device it held. The change is committed and wasn't rolled back: \
             check the device, then disable and enable the scene, or submit a fix"
        )
    } else {
        format!(
            "critical node {node_id} failed: {last}{stderr}. Fix the cause, then disable and enable the scene, or submit a fix"
        )
    };
    log::error!("Director: scene [{scene_id}]: {message}");
    if let Some(scene) = running.take() {
        scene.stop().await;
    }
    *errors = vec![message];
}

/// The pre-flight checks a load of `snapshot` needs: its local nodes that
/// would start and whose plugin declares one.
fn preflight_targets(
    engine: &Engine,
    running: Option<&RunningScene>,
    snapshot: &SceneSnapshot,
) -> Vec<PreflightTarget> {
    let files_dir = &engine.ctx.files_dir;
    // Most scenes have none: no need to plan the graph for them.
    if configurator::preflight_targets(snapshot, files_dir, None).is_empty() {
        return vec![];
    }
    match nodes_to_start(running, snapshot, &engine.ctx) {
        Some(ids) => configurator::preflight_targets(snapshot, files_dir, Some(&ids)),
        None => vec![],
    }
}

fn start_wait(
    engine: &Engine,
    targets: Vec<PreflightTarget>,
    snapshot: SceneSnapshot,
    dones: Vec<Done>,
) -> Waiting {
    let retry = engine
        .ctx
        .preflight_retry
        .for_scene(&snapshot.scene.defaults);
    let cancel = CancellationToken::new();
    let (progress_tx, progress) = watch::channel(WaitProgress {
        issues: vec![],
        retry: PreflightRetryStatus {
            attempt: 1,
            max_attempts: retry.max_attempts,
            next_attempt_time: None,
        },
    });
    let task = tokio::spawn(preflight_loop(
        targets,
        engine.scenes.configure_limits(),
        retry,
        cancel.clone(),
        progress_tx,
        engine.scenes,
        snapshot.clone(),
    ));
    Waiting {
        cancel,
        task,
        progress,
        snapshot,
        dones,
    }
}

/// Acts on a finished wait: applies the load, or reports the failure. A
/// scene that's running keeps its old graph and stays `RUNNING`, with the
/// failed update in its status; one that isn't goes to `FAILED`.
#[allow(clippy::too_many_arguments)]
async fn finish_wait(
    engine: &Engine,
    scene_id: &str,
    end: WaitEnd,
    snapshot: &SceneSnapshot,
    running: &mut Option<RunningScene>,
    errors: &mut Vec<String>,
    issues: &mut Vec<PreflightIssue>,
    failed_update: &mut Option<FailedUpdate>,
) -> Result<(), DirectorError> {
    match end {
        WaitEnd::Passed => {
            let applied = apply(engine, scene_id, snapshot, running, errors, failed_update).await;
            if applied.is_ok() {
                *failed_update = None;
            }
            applied
        }
        WaitEnd::Cancelled => Ok(()),
        WaitEnd::Problems {
            issues: found,
            gave_up,
        } => {
            let mut lines: Vec<String> = found.iter().map(PreflightIssue::line).collect();
            lines.extend(gave_up.map(gave_up_line));
            let shown = lines.join("; ");
            if running.is_some() {
                log::error!(
                    "Director: scene [{scene_id}] keeps its previous graph: the update failed its pre-flight check: {shown}"
                );
                *failed_update = Some(FailedUpdate {
                    errors: lines,
                    problems: found,
                    fail_time: chrono::Utc::now().timestamp_millis(),
                });
            } else {
                log::error!("Director: scene [{scene_id}] failed its pre-flight check: {shown}");
                *errors = lines;
                *issues = found;
            }
            Err(DirectorError::Failed(shown))
        }
    }
}

/// The overview, plus every scene's full status (for telemetry).
async fn gather(
    engine: &Engine,
    workers: Vec<(String, mpsc::UnboundedSender<DirectorCommand>)>,
) -> StatsSnapshot {
    let mut scenes = vec![];
    let mut statuses = vec![];
    for (scene_id, worker) in workers {
        let (reply, wait) = oneshot::channel();
        let command = DirectorCommand::Status {
            scene_id: scene_id.clone(),
            reply,
        };
        if worker.send(command).is_err() {
            continue;
        }
        if let Ok(Some(status)) = wait.await {
            let summary = SceneSummary {
                scene_id: scene_id.clone(),
                state: status.state,
                nodes: status.nodes.len(),
                running_nodes: status
                    .nodes
                    .iter()
                    .filter(|n| n.status.state == NodeState::Running)
                    .count(),
                errors: status.errors.len(),
                emitted: status.nodes.iter().map(|n| n.counters.emitted).sum(),
                received: status.nodes.iter().map(|n| n.counters.received).sum(),
                dropped: status.nodes.iter().map(|n| n.counters.dropped).sum(),
                emitted_bytes: status.nodes.iter().map(|n| n.counters.emitted_bytes).sum(),
                received_bytes: status.nodes.iter().map(|n| n.counters.received_bytes).sum(),
                cpu_cores: status
                    .nodes
                    .iter()
                    .filter_map(|n| n.usage)
                    .map(|u| u.cpu_cores)
                    .sum(),
                memory_bytes: status
                    .nodes
                    .iter()
                    .filter_map(|n| n.usage)
                    .map(|u| u.memory_bytes)
                    .sum(),
                instance_id: None,
                sample_time: None,
                stale: false,
                slots: status.partition.as_ref().map(|p| p.figures.clone()),
                connected_replicas: status
                    .nodes
                    .iter()
                    .filter(|n| n.replicated && n.status.state == NodeState::Running)
                    .map(|n| n.node_id.clone())
                    .collect(),
                backlogs: status
                    .nodes
                    .iter()
                    .filter_map(|n| {
                        let q = n.queue.as_ref().filter(|q| q.shared)?;
                        Some((n.node_id.clone(), q.len as u64))
                    })
                    .collect(),
            };
            scenes.push(summary);
            statuses.push((scene_id, status));
        }
    }
    scenes.sort_by(|a, b| a.scene_id.cmp(&b.scene_id));
    statuses.sort_by(|a, b| a.0.cmp(&b.0));
    let budget = &engine.ctx.budget;
    let (spill_memory_used, spill_memory_limit) = engine.ctx.spill.memory_usage();
    let (spill_disk_used, spill_disk_limit) = engine.ctx.spill.disk_usage();
    let overview = Overview {
        hub_address: engine.ctx.hub.local_addr().to_string(),
        hub_connections: engine.ctx.hub.connections(),
        queued_memory: Usage {
            used_bytes: (budget.total() - budget.available()) as u64,
            limit_bytes: budget.total() as u64,
        },
        spill_memory: Usage {
            used_bytes: spill_memory_used,
            limit_bytes: spill_memory_limit,
        },
        spill_disk: Usage {
            used_bytes: spill_disk_used,
            limit_bytes: spill_disk_limit,
        },
        scenes,
        process: crate::modules::process_usage::server(),
        instances: None,
    };
    StatsSnapshot {
        overview,
        scenes: statuses,
        cluster: crate::modules::cluster::stats(),
    }
}

/// Reads the scene to run. A scene that's disabled, gone, unreadable or (in
/// cluster mode) another instance's is stopped here, and `Err` holds the
/// load's result.
async fn load(
    engine: &Engine,
    scene_id: &str,
    running: &mut Option<RunningScene>,
    errors: &mut Vec<String>,
    inbox: Inbox<'_>,
) -> Result<SceneSnapshot, Result<(), DirectorError>> {
    let loaded = read(engine, scene_id, running, errors, inbox).await;
    if loaded.is_err() && running.is_none() {
        // Cluster mode: its lease may go.
        crate::modules::cluster::scene_stopped(scene_id);
    }
    loaded
}

async fn read(
    engine: &Engine,
    scene_id: &str,
    running: &mut Option<RunningScene>,
    errors: &mut Vec<String>,
    inbox: Inbox<'_>,
) -> Result<SceneSnapshot, Result<(), DirectorError>> {
    errors.clear();
    match engine.scenes.snapshot(scene_id).await {
        Ok(snapshot)
            if snapshot.scene.enabled
                && !crate::modules::cluster::runs(scene_id, snapshot.scene.defaults.is_cool()) =>
        {
            let Some(mut scene) = running.take() else {
                return Err(Ok(()));
            };
            // A move it gave up: it runs on while that's the assignment.
            let move_now = crate::modules::cluster::optional_move(scene_id);
            if scene.abandoned.is_some() && scene.abandoned == move_now {
                *running = Some(scene);
                return files_of(engine, scene_id, snapshot, errors).await;
            }
            log::info!("Director: scene [{scene_id}] isn't this instance's to run; stopping it");
            let outcome = drain_move(engine, scene_id, &mut scene, Some(inbox)).await;
            if outcome == Some(DrainOutcome::TimedOut)
                && let Some(this_move) = crate::modules::cluster::optional_move(scene_id)
                && crate::modules::cluster::abandon_move(scene_id).await
            {
                log::warn!(
                    "Director: scene [{scene_id}] stays here: its move was given up, as its queues didn't empty in time"
                );
                scene.resume_ingest();
                scene.abandoned = Some(this_move);
                *running = Some(scene);
                return files_of(engine, scene_id, snapshot, errors).await;
            }
            if outcome == Some(DrainOutcome::TimedOut) {
                log::warn!("Director: scene [{scene_id}] moves on, losing what didn't drain");
            }
            scene.stop_for_move().await;
            Err(Ok(()))
        }
        Ok(snapshot) if snapshot.scene.enabled => {
            if let Some(scene) = running.as_mut() {
                scene.abandoned = None; // its own again
            }
            files_of(engine, scene_id, snapshot, errors).await
        }
        Ok(_) => {
            log::debug!("Director: scene [{scene_id}] is disabled; not running it");
            if let Some(scene) = running.take() {
                scene.stop().await;
            }
            Err(Ok(()))
        }
        Err(ServiceError::NotFound(_)) => {
            log::debug!("Director: scene [{scene_id}] is gone; not running it");
            if let Some(scene) = running.take() {
                scene.stop().await;
            }
            // Its node folders and queued events go with it.
            let (nodes_dir, id) = (engine.ctx.nodes_dir.clone(), scene_id.to_string());
            match tokio::task::spawn_blocking(move || workdir::remove_scene(&nodes_dir, &id)).await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    log::warn!("Director: couldn't remove the node folders of [{scene_id}]: {err}")
                }
                Err(err) => {
                    log::warn!("Director: couldn't remove the node folders of [{scene_id}]: {err}")
                }
            }
            for store in engine.ctx.spill.stores.all() {
                store.remove_scene(scene_id).await;
            }
            Err(Ok(()))
        }
        Err(err) => {
            let message = format!("couldn't load the scene: {err}");
            log::error!("Director: scene [{scene_id}] {message}");
            if let Some(scene) = running.take() {
                scene.stop().await;
            }
            *errors = vec![message.clone()];
            Err(Err(DirectorError::Failed(message)))
        }
    }
}

/// A scene to run: its nodes' files fetched (from the shared store in a
/// cluster).
async fn files_of(
    engine: &Engine,
    scene_id: &str,
    snapshot: SceneSnapshot,
    errors: &mut Vec<String>,
) -> Result<SceneSnapshot, Result<(), DirectorError>> {
    if let Err(e) =
        crate::modules::shared_files::ensure_snapshot(&engine.ctx.files_dir, &snapshot).await
    {
        let message = format!("couldn't fetch its nodes' files: {e}");
        log::error!("Director: scene [{scene_id}] {message}");
        *errors = vec![message.clone()];
        return Err(Err(DirectorError::Failed(message)));
    }
    Ok(snapshot)
}

/// Brings the scene to `snapshot`: a diff against the running graph (see
/// `running.rs`) or a fresh start.
async fn apply(
    engine: &Engine,
    scene_id: &str,
    snapshot: &SceneSnapshot,
    running: &mut Option<RunningScene>,
    errors: &mut Vec<String>,
    failed_update: &mut Option<FailedUpdate>,
) -> Result<(), DirectorError> {
    // Its local nodes' packages, from the shared store in a cluster.
    let packages = match crate::modules::shared_packages::ensure_snapshot(snapshot).await {
        Ok(pins) => pins,
        Err(e) => {
            let message = format!("couldn't fetch its plugins' packages: {e}");
            log::error!("Director: scene [{scene_id}] {message}");
            *errors = vec![message.clone()];
            return Err(DirectorError::Failed(message));
        }
    };
    // Its nodes' uploads (fetched by `load`), kept here while it runs.
    let uploads = match crate::modules::shared_files::ensure_snapshot(
        &engine.ctx.files_dir,
        snapshot,
    )
    .await
    {
        Ok(pins) => pins,
        Err(e) => {
            let message = format!("couldn't fetch its nodes' files: {e}");
            log::error!("Director: scene [{scene_id}] {message}");
            *errors = vec![message.clone()];
            return Err(DirectorError::Failed(message));
        }
    };
    let result = match running.as_mut() {
        Some(scene) => match scene.reload(snapshot, &engine.ctx).await {
            Ok(_) => Ok(()),
            // Another node holds what the new graph would reserve: the
            // running scene keeps its graph, as after a failed pre-flight.
            Err(ReloadError::Reserved(lines)) => {
                let shown = lines.join("; ");
                log::error!(
                    "Director: scene [{scene_id}] keeps its previous graph: the update needs what other nodes hold: {shown}"
                );
                *failed_update = Some(FailedUpdate {
                    errors: lines,
                    problems: vec![],
                    fail_time: chrono::Utc::now().timestamp_millis(),
                });
                return Err(DirectorError::Failed(shown));
            }
            // The stored graph can't run: stop rather than keep an old one.
            Err(ReloadError::Invalid(problems)) => {
                if let Some(scene) = running.take() {
                    scene.stop().await;
                }
                Err(problems)
            }
        },
        None => {
            // A fresh start: durable queues adopt their files; other
            // leftovers go (RunningScene::start).
            RunningScene::start(snapshot, &engine.ctx)
                .await
                .map(|scene| *running = Some(scene))
        }
    };
    result.map_err(|problems| {
        log::error!(
            "Director: scene [{scene_id}] can't run: {}",
            problems.join("; ")
        );
        *errors = problems;
        DirectorError::Failed(errors.join("; "))
    })?;
    if let Some(scene) = running.as_mut() {
        scene.hold_files(packages, uploads);
    }
    Ok(())
}

#[cfg(test)]
mod garbage_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn gone_nodes_and_spill_queues_nobody_runs_are_garbage() {
        let q = |id: i64, scene: &str, node: &str, durable: bool| StoredQueue {
            id,
            scene: scene.into(),
            node: node.into(),
            durable,
            owner: None,
            empty: false,
        };
        let of = |owner: &str, empty: bool, q: StoredQueue| StoredQueue {
            owner: Some(owner.into()),
            empty,
            ..q
        };
        let stored = Stored {
            queues: vec![
                q(1, "running", "a", true),
                q(2, "running", "b", false),
                q(3, "running", "gone", true),
                q(4, "idle", "a", true),
                q(5, "idle", "b", false),
                q(6, "deleted", "a", true),
                // A spread scene's queues of a gone instance: its spill one,
                // and its durable one once emptied by the slots' next hosts.
                of("gone", false, q(7, "running", "b", false)),
                of("gone", true, q(8, "running", "a", true)),
                of("gone", false, q(9, "running", "a", true)),
                of("here", true, q(10, "running", "a", true)),
            ],
            fences: vec![
                ("running".into(), 0, 3),
                ("idle".into(), 0, 1),
                ("deleted".into(), 0, 2),
                ("deleted".into(), 1, 2),
            ],
        };
        let live: LiveQueues = HashMap::from([
            (
                "running".to_string(),
                HashSet::from(["a".into(), "b".into()]),
            ),
            ("idle".to_string(), HashSet::from(["a".into(), "b".into()])),
        ]);
        let held = HashSet::from(["running".to_string()]);
        let instances = HashSet::from(["here".to_string()]);
        let (queues, fences) = garbage(stored, &live, &held, Some(&instances));
        let ids: Vec<i64> = queues.iter().map(|q| q.id).collect();
        assert_eq!(
            ids,
            [3, 5, 6, 7, 8],
            "a gone node, an idle scene's spill queue, a gone scene, a gone instance's"
        );
        assert_eq!(
            fences,
            [("deleted".to_string(), 0, 2), ("deleted".to_string(), 1, 2)]
        );
    }
}
