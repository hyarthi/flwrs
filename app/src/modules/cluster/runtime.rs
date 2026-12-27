//! An instance's part in the cluster: joining (waiting while another live
//! incarnation holds its id), heartbeats, leases kept by a local deadline,
//! the assigner role, the scenes assigned to it (a lease each), watching
//! membership, change notices, and issues.
//!
//! **Scenes.** The assigner writes where each scene runs (`assignments`);
//! the instance named takes the scene's lease (`scene/<id>`) and only then
//! runs it ([`Runtime::owned`]). A scene assigned elsewhere is given up in
//! order: dropped from `owned`, so the director stops it, and its lease
//! released once the director says it stopped ([`Runtime::stopped`]); the
//! next owner can't take it before. A lease lost (not renewed in time,
//! the instance replaced) leaves `owned` at once.
//!
//! One task runs it all, so the order of things is simple; every backbone
//! call in it is bounded in time, so a hanging database can't keep it from
//! dropping a lease when that lease's local deadline passes.
//!
//! **Leases and the local deadline.** A lease granted or renewed by a call
//! sent at `t` is taken as valid until `t + ttl - margin` by this instance's
//! monotonic clock: the database counts its expiry from a moment after `t`,
//! so the instance always stops first, by at least the margin. A failed
//! renewal (an error, no answer) keeps the lease until that deadline and is
//! retried; a refused one (no longer held as that epoch) loses it at once.

use super::backbone::{Assignment, Backbone, Joined, Member, MemberRow, lease_slots, slot_lease};
use super::config::ClusterSettings;
use super::gossip::{Gossip, Received};
use crate::modules::rate_limit::RateLimit;
use crate::modules::slots::{OwnedSlots, SlotRange};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The lease of the instance that computes assignments (K3); held by one
/// instance at a time.
pub(crate) const ASSIGNER: &str = "cluster/assigner";
/// How often the assigner prunes old rows, and how old they must be.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
const KEEP: Duration = Duration::from_secs(86_400);
/// How long leaving may take at shutdown.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(5);

/// What the director reports once it has stopped every scene (scene ids
/// are never empty).
pub(crate) const ALL_STOPPED: &str = "";
pub(crate) use super::backbone::SCENE_PREFIX;

/// The scene a slot lease is for.
fn scene_of(resource: &str) -> Option<&str> {
    super::backbone::lease_slots(resource).map(|(scene, _)| scene)
}

/// Issue kinds (the `issues` table's `kind`).
pub(crate) mod kind {
    pub(crate) const DUPLICATE_ID: &str = "duplicate_id";
    pub(crate) const REPLACED: &str = "replaced";
    pub(crate) const DATABASE_UNREACHABLE: &str = "database_unreachable";
    pub(crate) const LEASE_LOST: &str = "lease_lost";
    pub(crate) const GOSSIP_REFUSED: &str = "gossip_refused";
    /// Installed plugins this instance can't run (no target fits it).
    pub(crate) const PLUGIN_UNRUNNABLE: &str = "plugin_unrunnable";
    /// A database schema moved past this build's compatibility floor (a
    /// newer version's breaking migration): it drains itself.
    pub(crate) const SCHEMA_INCOMPATIBLE: &str = "schema_incompatible";
    /// Issues the rest of the server reports as conditions (open while
    /// present in `run`'s `conditions`, resolved when gone).
    pub(crate) const CONDITIONS: [&str; 2] = [PLUGIN_UNRUNNABLE, SCHEMA_INCOMPATIBLE];
}

/// What this instance last read of the cluster: the live members'
/// capabilities (for checks that ask where a scene could run, without a
/// database call).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct View {
    /// Live members: (id, capabilities as their rows hold them).
    pub members: Vec<(String, serde_json::Value)>,
    /// Those taking scenes (`active`; not joining or draining).
    pub active: BTreeSet<String>,
    /// Live members' addresses (`internal`, `api`, `hub`, `hub_tls`), by id.
    pub addresses: BTreeMap<String, serde_json::Value>,
}

/// How much earlier than the database an instance takes a lease as gone.
pub(crate) fn margin(ttl: Duration) -> Duration {
    (ttl / 5).min(Duration::from_secs(2))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemberState {
    /// Not joined yet.
    Starting,
    /// Another live incarnation holds this instance's id.
    Waiting,
    Active,
    /// Joined, taking no scenes: those it ran move to others.
    Draining,
    Leaving,
    Left,
}

/// This instance as the cluster sees it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub(crate) struct Status {
    pub instance_id: String,
    pub incarnation: String,
    pub state: MemberState,
    /// The last call to the cluster database worked.
    pub backbone_ok: bool,
    /// This instance holds the assigner lease.
    pub assigner: bool,
    /// Its epoch, while held (assignments are written fenced by it).
    pub assigner_epoch: Option<i64>,
    /// Scenes this instance runs (holds the lease of, and is assigned).
    pub scenes: usize,
    /// Live members it last saw (itself included).
    pub members_alive: usize,
    /// While waiting: the incarnation holding this instance's id.
    pub waiting_on: Option<String>,
}

/// Counters for telemetry (they only go up).
#[derive(Default, Debug)]
pub(crate) struct Counters {
    pub membership_changes: AtomicU64,
    pub assigner_changes: AtomicU64,
    pub renewal_failures: AtomicU64,
    pub leases_lost: AtomicU64,
    pub backbone_errors: AtomicU64,
    pub gossip_refused: AtomicU64,
    /// Scene leases taken (scenes that came to run here).
    pub scenes_taken: AtomicU64,
    /// Scene leases let go after the scene stopped here.
    pub scenes_released: AtomicU64,
    /// Milliseconds from a scene's assignment here being seen to its lease
    /// being taken (the previous owner stopping it), summed over takes.
    pub handover_ms: AtomicU64,
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// What the director reports to the run loop.
pub(crate) enum Stopped {
    /// It stopped running the scene.
    Scene(String),
    /// It handed these slots of the scene over.
    Slots(String, SlotRange),
}

/// How long past the drain timeout a slot range assigned elsewhere is held
/// for the director to hand it over, before it's released anyway.
const SURPLUS_MARGIN: Duration = Duration::from_secs(30);

pub(crate) struct Runtime {
    settings: ClusterSettings,
    backbone: Arc<dyn Backbone>,
    gossip: Gossip,
    status: watch::Sender<Status>,
    view: watch::Sender<View>,
    /// The change feed's counters, as last read (topic → version).
    feed: watch::Sender<BTreeMap<String, i64>>,
    /// Woken when this instance commits to the main database.
    committed: tokio::sync::Notify,
    /// The assignments, as last read.
    assignments: watch::Sender<Vec<Assignment>>,
    /// The scenes this instance runs: id → its lease's epoch.
    owned: watch::Sender<BTreeMap<String, i64>>,
    /// Every scene whose lease it holds (those it's stopping too): id →
    /// the lease's epoch.
    held: watch::Sender<BTreeMap<String, i64>>,
    /// The slots of each scene it runs (`owned`): the ranges assigned here,
    /// every one of whose leases it holds.
    slots: watch::Sender<Arc<OwnedSlots>>,
    /// The cool scenes it runs replicas of (in `owned` too) and their
    /// nodes with a replica here.
    replicas: watch::Sender<BTreeMap<String, BTreeSet<String>>>,
    /// Keyed nodes' partitions it holds: unit (`<scene>/<node>`) → the
    /// assigned ranges whose leases it holds, with their epochs.
    partitions: watch::Sender<Arc<OwnedSlots>>,
    /// Scenes the director stopped, for the run loop.
    stopped_tx: tokio::sync::mpsc::UnboundedSender<Stopped>,
    stopped_rx: parking_lot::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Stopped>>>,
    /// Why this build can't go on with the cluster's databases (a schema
    /// past its compatibility floor): it drains itself, gives up the
    /// assigner role and isn't ready. `None` while it can.
    incompatible: watch::Sender<Option<String>>,
    pub(crate) counters: Counters,
}

impl Runtime {
    pub(crate) fn new(
        settings: ClusterSettings,
        backbone: Arc<dyn Backbone>,
        gossip: Gossip,
    ) -> Self {
        let (stopped_tx, stopped_rx) = tokio::sync::mpsc::unbounded_channel();
        let status = Status {
            instance_id: settings.instance_id.clone(),
            incarnation: String::new(),
            state: MemberState::Starting,
            backbone_ok: true,
            assigner: false,
            assigner_epoch: None,
            scenes: 0,
            members_alive: 0,
            waiting_on: None,
        };
        Self {
            settings,
            backbone,
            gossip,
            status: watch::channel(status).0,
            view: watch::channel(View::default()).0,
            feed: watch::channel(BTreeMap::new()).0,
            committed: tokio::sync::Notify::new(),
            assignments: watch::channel(vec![]).0,
            owned: watch::channel(BTreeMap::new()).0,
            held: watch::channel(Default::default()).0,
            slots: watch::channel(Default::default()).0,
            replicas: watch::channel(Default::default()).0,
            partitions: watch::channel(Default::default()).0,
            stopped_tx,
            stopped_rx: parking_lot::Mutex::new(Some(stopped_rx)),
            incompatible: watch::channel(None).0,
            counters: Counters::default(),
        }
    }

    /// The scenes this instance runs (id → its lease's epoch), as they
    /// change.
    pub(crate) fn owned(&self) -> watch::Receiver<BTreeMap<String, i64>> {
        self.owned.subscribe()
    }

    /// The slots of the scenes it runs, as they change.
    pub(crate) fn slots(&self) -> watch::Receiver<Arc<OwnedSlots>> {
        self.slots.subscribe()
    }

    /// The cool scenes it runs replicas of, and their nodes here, as they
    /// change.
    pub(crate) fn replicas(&self) -> watch::Receiver<BTreeMap<String, BTreeSet<String>>> {
        self.replicas.subscribe()
    }

    /// The keyed nodes' partitions it holds, as they change.
    pub(crate) fn partitions(&self) -> watch::Receiver<Arc<OwnedSlots>> {
        self.partitions.subscribe()
    }

    /// Whether it holds `scene_id`'s lease now (running the scene, or
    /// stopping it): nobody else can have taken the scene over.
    pub(crate) fn holds(&self, scene_id: &str) -> bool {
        self.held.borrow().contains_key(scene_id)
    }

    /// The scenes whose lease this instance holds, running or stopping them.
    pub(crate) fn held_scenes(&self) -> Vec<String> {
        self.held.borrow().keys().cloned().collect()
    }

    /// The epoch of `scene_id`'s lease, while it holds it.
    pub(crate) fn held_epoch(&self, scene_id: &str) -> Option<i64> {
        self.held.borrow().get(scene_id).copied()
    }

    /// The director stopped `scene_id` here: its lease can go, if the scene
    /// is assigned elsewhere now.
    pub(crate) fn stopped(&self, scene_id: &str) {
        let _ = self.stopped_tx.send(Stopped::Scene(scene_id.to_string()));
    }

    /// The director handed `range` of `scene_id` over (it runs none of
    /// those slots now): their leases can go.
    pub(crate) fn slots_released(&self, scene_id: &str, range: SlotRange) {
        let _ = self
            .stopped_tx
            .send(Stopped::Slots(scene_id.to_string(), range));
    }

    /// Every assignment, as last read.
    pub(crate) fn assignments(&self) -> Vec<Assignment> {
        self.assignments.borrow().clone()
    }

    /// The assignments as they're read.
    pub(crate) fn assignments_watch(&self) -> watch::Receiver<Vec<Assignment>> {
        self.assignments.subscribe()
    }

    pub(crate) fn backbone(&self) -> &Arc<dyn Backbone> {
        &self.backbone
    }

    pub(crate) fn settings(&self) -> &ClusterSettings {
        &self.settings
    }

    pub(crate) fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// The live members, as last read.
    pub(crate) fn view(&self) -> View {
        self.view.borrow().clone()
    }

    /// The live members, as they're read.
    pub(crate) fn view_watch(&self) -> watch::Receiver<View> {
        self.view.subscribe()
    }

    /// This instance's status, as it changes.
    pub(crate) fn status_watch(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    /// The change feed's counters, as they're read: from the database every
    /// `check_every` and on a notice from another instance.
    pub(crate) fn feed(&self) -> watch::Receiver<BTreeMap<String, i64>> {
        self.feed.subscribe()
    }

    /// This instance committed a change to the main database (and with it,
    /// its feed counter): the others are told.
    pub(crate) fn committed(&self) {
        self.committed.notify_one();
    }

    /// Joined, the cluster database answers, and this build may still work
    /// on the databases' schemas.
    pub(crate) fn ready(&self) -> bool {
        let s = self.status.borrow();
        matches!(s.state, MemberState::Active | MemberState::Draining)
            && s.backbone_ok
            && self.incompatible.borrow().is_none()
    }

    /// Sets why this build can't go on with the cluster's databases (`None`:
    /// it can again). While set, the run loop keeps it drained and off the
    /// assigner role.
    pub(crate) fn set_incompatible(&self, why: Option<String>) {
        self.incompatible.send_if_modified(|had| {
            let changed = *had != why;
            *had = why;
            changed
        });
    }

    /// The internal channel's address (where notices arrive).
    pub(crate) fn internal_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.gossip.local_addr()
    }

    /// Runs until `shutdown`, then leaves the cluster. `addresses`: how
    /// others reach this instance (a JSON object), `capabilities`: what it
    /// is (a JSON object), kept up to date in its row as it changes;
    /// `conditions`: issues of the kinds in `kind::CONDITIONS` that are open
    /// now (kind → message), reported and resolved as they come and go.
    pub(crate) async fn run(
        &self,
        addresses: serde_json::Value,
        mut capabilities: tokio::sync::watch::Receiver<serde_json::Value>,
        mut conditions: tokio::sync::watch::Receiver<BTreeMap<String, String>>,
        shutdown: CancellationToken,
    ) {
        let current = capabilities.borrow_and_update().clone();
        let mut work = Work::new(self, addresses, current);
        work.conditions = conditions.borrow_and_update().clone();
        let mut caps_open = true;
        let mut conditions_open = true;
        let mut stopped = self
            .stopped_rx
            .lock()
            .take()
            .expect("the runtime runs once");
        let mut tick = tokio::time::interval(self.settings.renew_every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut check = tokio::time::interval(self.settings.check_every);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        check.tick().await; // the first tick joins and refreshes anyway
        loop {
            let next_deadline = work.earliest_deadline();
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => work.tick().await,
                changed = capabilities.changed(), if caps_open => match changed {
                    Ok(()) => {
                        work.capabilities = capabilities.borrow_and_update().clone();
                        work.caps_pending = true;
                        work.push_capabilities().await;
                    }
                    Err(_) => caps_open = false,
                },
                changed = conditions.changed(), if conditions_open => match changed {
                    Ok(()) => {
                        work.conditions = conditions.borrow_and_update().clone();
                        work.sync_conditions().await;
                    }
                    Err(_) => conditions_open = false,
                },
                _ = check.tick() => work.refresh().await,
                _ = self.committed.notified(), if work.joined => work.committed().await,
                received = self.gossip.recv() => match received {
                    Ok(Received::Notice { sender, version }) => {
                        log::trace!("Cluster: notice from {sender}: change {version}");
                        if version > work.seen && work.joined {
                            work.refresh().await;
                        }
                    }
                    Ok(Received::Changed) => {
                        if work.joined {
                            work.refresh().await;
                        }
                    }
                    Ok(Received::Refused(from)) => work.refused(from).await,
                    Err(e) => log::debug!("Cluster: internal channel: {e}"),
                },
                _ = sleep_until(next_deadline) => work.expire_leases().await,
                Some(stop) = stopped.recv() => {
                    // A stop at shutdown (the director is cancelled with
                    // this loop): its lease goes now, else `stop_scenes`
                    // would wait for a report already taken.
                    if shutdown.is_cancelled() {
                        work.stopping = true;
                    }
                    work.stopped(stop).await;
                }
            }
        }
        work.drain().await;
        work.stop_scenes(&mut stopped).await;
        work.leave().await;
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// A lease held, valid by this instance's clock until `deadline`.
#[derive(Clone, Copy)]
struct Held {
    epoch: i64,
    deadline: Instant,
}

/// The database was unreachable since `since`.
struct Outage {
    since: SystemTime,
    first_error: String,
}

/// The run loop's state.
struct Work<'a> {
    rt: &'a Runtime,
    addresses: serde_json::Value,
    capabilities: serde_json::Value,
    /// Changed since the row last took them.
    caps_pending: bool,
    /// The conditions open now, and what the database has of them since
    /// this incarnation joined (`None`: not synced yet, so stale ones from
    /// an earlier run are resolved).
    conditions: BTreeMap<String, String>,
    synced: Option<BTreeMap<String, String>>,
    incarnation: String,
    joined: bool,
    leases: BTreeMap<String, Held>,
    members: Vec<MemberRow>,
    alive: Option<BTreeSet<String>>,
    assigner_holder: Option<Option<String>>,
    /// The scenes assigned to this instance and the slots it runs of
    /// each, as last read.
    assigned: BTreeMap<String, Vec<SlotRange>>,
    /// The cool scenes with replicas here and their nodes, as last read
    /// (no leases: the assignment is the ownership).
    cool: BTreeMap<String, BTreeSet<String>>,
    /// Scenes assigned here whose lease it doesn't hold yet, since when.
    waiting: BTreeMap<String, Instant>,
    /// Slot leases of scenes still assigned here whose ranges went
    /// elsewhere: held until the director has handed them over
    /// (`slots_released`), since when.
    surplus: BTreeMap<String, Instant>,
    /// Shutting down: no scene is taken any more.
    stopping: bool,
    /// The highest change counter seen.
    seen: i64,
    outage: Option<Outage>,
    last_prune: Option<Instant>,
    warn_backbone: RateLimit,
    warn_waiting: RateLimit,
    warn_refused: RateLimit,
}

impl<'a> Work<'a> {
    fn new(rt: &'a Runtime, addresses: serde_json::Value, capabilities: serde_json::Value) -> Self {
        let minute = Duration::from_secs(60);
        let mut work = Self {
            rt,
            addresses,
            capabilities,
            caps_pending: false,
            conditions: BTreeMap::new(),
            synced: None,
            incarnation: String::new(),
            joined: false,
            leases: BTreeMap::new(),
            members: vec![],
            alive: None,
            assigner_holder: None,
            assigned: BTreeMap::new(),
            cool: BTreeMap::new(),
            waiting: BTreeMap::new(),
            surplus: BTreeMap::new(),
            stopping: false,
            seen: 0,
            outage: None,
            last_prune: None,
            warn_backbone: RateLimit::new(minute),
            warn_waiting: RateLimit::new(minute),
            warn_refused: RateLimit::new(minute),
        };
        work.new_incarnation();
        work
    }

    fn id(&self) -> &str {
        &self.rt.settings.instance_id
    }

    fn ttl(&self) -> Duration {
        self.rt.settings.lease_ttl
    }

    fn new_incarnation(&mut self) {
        self.incarnation = ulid::Ulid::generate().to_string();
        let incarnation = self.incarnation.clone();
        self.rt.status.send_modify(|s| s.incarnation = incarnation);
    }

    fn earliest_deadline(&self) -> Option<Instant> {
        self.leases.values().map(|h| h.deadline).min()
    }

    /// How long a backbone call may take: a renewal interval, and never
    /// past the earliest lease deadline (so the loop gets to drop it).
    fn call_limit(&self) -> Duration {
        let base = self.rt.settings.renew_every;
        match self.earliest_deadline() {
            Some(d) => base
                .min(d.saturating_duration_since(Instant::now()))
                .max(Duration::from_millis(10)),
            None => base,
        }
    }

    /// A backbone call, bounded in time; failures recorded as an outage.
    async fn call<T>(
        &mut self,
        what: &str,
        f: impl Future<Output = Result<T, flwrs_core::store::StoreError>>,
    ) -> Option<T> {
        match tokio::time::timeout(self.call_limit(), f).await {
            Ok(Ok(v)) => {
                self.contact_ok().await;
                Some(v)
            }
            Ok(Err(e)) => {
                self.contact_failed(what, e.to_string());
                None
            }
            Err(_) => {
                self.contact_failed(what, "no answer in time".into());
                None
            }
        }
    }

    fn contact_failed(&mut self, what: &str, error: String) {
        bump(&self.rt.counters.backbone_errors);
        self.rt
            .status
            .send_if_modified(|s| std::mem::replace(&mut s.backbone_ok, false));
        if self.warn_backbone.allow() {
            log::warn!("Cluster: the cluster database didn't answer ({what}): {error}");
        } else {
            log::debug!("Cluster: the cluster database didn't answer ({what}): {error}");
        }
        self.outage.get_or_insert(Outage {
            since: SystemTime::now(),
            first_error: format!("{what}: {error}"),
        });
    }

    /// The database answered: records the outage that ended, if any (it
    /// couldn't be written while it lasted).
    async fn contact_ok(&mut self) {
        self.rt
            .status
            .send_if_modified(|s| !std::mem::replace(&mut s.backbone_ok, true));
        let Some(outage) = self.outage.take() else {
            return;
        };
        let lasted = outage.since.elapsed().unwrap_or_default();
        let since = chrono::DateTime::<chrono::Utc>::from(outage.since)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let message = format!(
            "the cluster database was unreachable from {since} for {}s ({})",
            lasted.as_secs(),
            outage.first_error
        );
        log::info!("Cluster: {message}; it answers again");
        let b = self.rt.backbone.clone();
        let (id, inc) = (self.id().to_string(), self.incarnation.clone());
        let limit = self.call_limit();
        let _ = tokio::time::timeout(limit, async {
            b.report(&id, &inc, kind::DATABASE_UNREACHABLE, &message)
                .await?;
            b.resolve(&id, kind::DATABASE_UNREACHABLE).await
        })
        .await;
    }

    async fn report(&mut self, kind: &str, message: &str) {
        let b = self.rt.backbone.clone();
        let (id, inc) = (self.id().to_string(), self.incarnation.clone());
        self.call("report", b.report(&id, &inc, kind, message))
            .await;
    }

    async fn resolve(&mut self, kind: &str) {
        let b = self.rt.backbone.clone();
        let id = self.id().to_string();
        self.call("resolve", b.resolve(&id, kind)).await;
    }

    async fn tick(&mut self) {
        if !self.joined {
            self.join().await;
            return;
        }
        let b = self.rt.backbone.clone();
        let (id, inc) = (self.id().to_string(), self.incarnation.clone());
        match self.call("heartbeat", b.heartbeat(&id, &inc)).await {
            Some(true) | None => {}
            Some(false) => {
                self.replaced().await;
                return;
            }
        }
        if self.caps_pending {
            self.push_capabilities().await;
        }
        if self.synced.as_ref() != Some(&self.conditions) {
            self.sync_conditions().await;
        }
        self.renew_leases().await;
        if self.rt.incompatible.borrow().is_some() {
            self.stand_aside().await;
        } else {
            self.take_assigner().await;
        }
        self.take_scenes().await;
        self.prune().await;
    }

    /// This build can't go on with the databases' schemas: drained (again,
    /// if someone undrained it), so its scenes move to newer instances, and
    /// off the assigner role, which a newer instance takes.
    async fn stand_aside(&mut self) {
        if self.rt.status.borrow().state == MemberState::Active {
            log::error!(
                "Cluster: {}; draining this instance",
                self.rt.incompatible.borrow().as_deref().unwrap_or_default()
            );
            self.drain().await;
        }
        if let Some(held) = self.leases.remove(ASSIGNER) {
            self.rt.status.send_modify(|s| {
                s.assigner = false;
                s.assigner_epoch = None;
            });
            let b = self.rt.backbone.clone();
            let (id, inc) = (self.id().to_string(), self.incarnation.clone());
            if let Some(Some(version)) = self
                .call("release", b.release(ASSIGNER, &id, &inc, held.epoch))
                .await
            {
                self.announce(version).await;
            }
        }
    }

    /// Writes changed capabilities into this incarnation's row (a join
    /// carries them anyway); a failure is tried again at the next tick.
    async fn push_capabilities(&mut self) {
        if !self.joined {
            return;
        }
        let b = self.rt.backbone.clone();
        let (id, inc, caps) = (
            self.id().to_string(),
            self.incarnation.clone(),
            self.capabilities.clone(),
        );
        match self
            .call("capabilities", b.set_capabilities(&id, &inc, &caps))
            .await
        {
            None => {}
            // The row isn't this incarnation's: the heartbeat finds out, and
            // joining again carries them.
            Some(None) => self.caps_pending = false,
            Some(Some(version)) => {
                self.caps_pending = false;
                self.announce(version).await;
            }
        }
    }

    /// Reports the conditions that are new or changed, resolves those gone;
    /// what fails is tried again at the next tick.
    async fn sync_conditions(&mut self) {
        if !self.joined {
            return;
        }
        let mut synced = self.synced.clone().unwrap_or_default();
        let fresh = self.synced.is_none();
        let mut ok = true;
        for kind in kind::CONDITIONS {
            let b = self.rt.backbone.clone();
            let id = self.id().to_string();
            match (self.conditions.get(kind), synced.get(kind)) {
                (Some(want), had) if had != Some(want) => {
                    let inc = self.incarnation.clone();
                    let message = want.clone();
                    if self
                        .call("report", b.report(&id, &inc, kind, &message))
                        .await
                        .is_some()
                    {
                        synced.insert(kind.to_string(), message);
                    } else {
                        ok = false;
                    }
                }
                (None, had) if fresh || had.is_some() => {
                    if self.call("resolve", b.resolve(&id, kind)).await.is_some() {
                        synced.remove(kind);
                    } else {
                        ok = false;
                    }
                }
                _ => {}
            }
        }
        if ok || !fresh {
            self.synced = Some(synced);
        }
    }

    async fn join(&mut self) {
        let member = Member {
            id: self.id().to_string(),
            incarnation: self.incarnation.clone(),
            addresses: self.addresses.clone(),
            labels: serde_json::to_value(&self.rt.settings.labels).unwrap_or_default(),
            capabilities: self.capabilities.clone(),
        };
        let b = self.rt.backbone.clone();
        let ttl = self.ttl();
        match self.call("join", b.join(&member, ttl)).await {
            None => {}
            Some(Joined::Joined { version }) => {
                self.joined = true;
                self.caps_pending = false;
                self.synced = None;
                self.rt.status.send_modify(|s| {
                    s.state = MemberState::Active;
                    s.waiting_on = None;
                });
                log::info!(
                    "Cluster: joined as \"{}\" (incarnation {})",
                    self.id(),
                    self.incarnation
                );
                self.resolve(kind::DUPLICATE_ID).await;
                self.refresh().await;
                self.announce(version).await;
                self.take_assigner().await;
            }
            Some(Joined::Held {
                incarnation,
                heartbeat_age,
            }) => {
                let message = format!(
                    "instance id \"{}\" is held by a live incarnation ({incarnation}, heartbeat {} ms ago): waiting until it stops. If it keeps running, two instances share this id",
                    self.id(),
                    heartbeat_age.as_millis()
                );
                if self.warn_waiting.allow() {
                    log::error!("Cluster: {message}");
                }
                self.rt.status.send_modify(|s| {
                    s.state = MemberState::Waiting;
                    s.waiting_on = Some(incarnation);
                });
                self.report(kind::DUPLICATE_ID, &message).await;
            }
        }
    }

    /// Another incarnation took this instance's id: everything held is gone;
    /// join again as a new incarnation (waiting while the other is alive).
    async fn replaced(&mut self) {
        let message = format!(
            "instance id \"{}\" was taken by another incarnation while this one ({}) ran (its heartbeat was late): joining again",
            self.id(),
            self.incarnation
        );
        log::error!("Cluster: {message}");
        for resource in self.leases.keys().cloned().collect::<Vec<_>>() {
            self.lose(&resource, "the instance was replaced").await;
        }
        self.joined = false;
        self.rt
            .status
            .send_modify(|s| s.state = MemberState::Starting);
        self.report(kind::REPLACED, &message).await;
        self.new_incarnation();
    }

    async fn renew_leases(&mut self) {
        let ttl = self.ttl();
        let resources: Vec<(String, i64)> = self
            .leases
            .iter()
            .map(|(r, h)| (r.clone(), h.epoch))
            .collect();
        for (resource, epoch) in resources {
            let Some(deadline) = self.leases.get(&resource).map(|h| h.deadline) else {
                continue;
            };
            let sent = Instant::now();
            if sent >= deadline {
                self.lose(&resource, "its deadline passed").await;
                continue;
            }
            let b = self.rt.backbone.clone();
            let (id, inc) = (self.id().to_string(), self.incarnation.clone());
            let renewed =
                tokio::time::timeout(deadline - sent, b.renew(&resource, &id, &inc, epoch, ttl))
                    .await;
            match renewed {
                Ok(Ok(true)) => {
                    self.contact_ok().await;
                    if let Some(h) = self.leases.get_mut(&resource) {
                        h.deadline = sent + ttl - margin(ttl);
                    }
                }
                Ok(Ok(false)) => {
                    self.contact_ok().await;
                    self.lose(&resource, "the renewal was refused (no longer held)")
                        .await;
                }
                Ok(Err(e)) => {
                    bump(&self.rt.counters.renewal_failures);
                    self.contact_failed("renew", e.to_string());
                }
                Err(_) => {
                    bump(&self.rt.counters.renewal_failures);
                    self.contact_failed("renew", "no answer before the lease's deadline".into());
                }
            }
        }
        self.expire_leases().await;
    }

    async fn expire_leases(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .leases
            .iter()
            .filter(|(_, h)| h.deadline <= now)
            .map(|(r, _)| r.clone())
            .collect();
        for resource in expired {
            self.lose(&resource, "not renewed before its deadline")
                .await;
        }
    }

    async fn lose(&mut self, resource: &str, why: &str) {
        if self.leases.remove(resource).is_none() {
            return;
        }
        bump(&self.rt.counters.leases_lost);
        if resource == ASSIGNER {
            self.rt.status.send_modify(|s| {
                s.assigner = false;
                s.assigner_epoch = None;
            });
        }
        if scene_of(resource).is_some() {
            self.publish_owned();
        }
        let message = format!("lost lease {resource}: {why}");
        log::warn!("Cluster: {message}");
        if self.rt.status.borrow().backbone_ok {
            self.report(kind::LEASE_LOST, &message).await;
        }
    }

    async fn take_assigner(&mut self) {
        if !self.joined || self.leases.contains_key(ASSIGNER) {
            return;
        }
        let b = self.rt.backbone.clone();
        let (id, inc, ttl) = (self.id().to_string(), self.incarnation.clone(), self.ttl());
        let sent = Instant::now();
        let Some(Some(grant)) = self
            .call("acquire", b.acquire(ASSIGNER, &id, &inc, ttl))
            .await
        else {
            return;
        };
        self.leases.insert(
            ASSIGNER.to_string(),
            Held {
                epoch: grant.epoch,
                deadline: sent + ttl - margin(ttl),
            },
        );
        self.rt.status.send_modify(|s| {
            s.assigner = true;
            s.assigner_epoch = Some(grant.epoch);
        });
        log::info!(
            "Cluster: this instance is the assigner (epoch {})",
            grant.epoch
        );
        if let Some(version) = grant.version {
            self.refresh().await;
            self.announce(version).await;
        }
    }

    async fn prune(&mut self) {
        if !self.leases.contains_key(ASSIGNER)
            || self.last_prune.is_some_and(|t| t.elapsed() < PRUNE_EVERY)
        {
            return;
        }
        self.last_prune = Some(Instant::now());
        let b = self.rt.backbone.clone();
        self.call("prune", b.prune(KEEP)).await;
    }

    /// Re-reads the members and the assigner.
    async fn refresh(&mut self) {
        let b = self.rt.backbone.clone();
        let ttl = self.ttl();
        let Some(version) = self.call("version", b.version()).await else {
            return;
        };
        let Some(members) = self.call("members", b.members(ttl)).await else {
            return;
        };
        let Some(holder) = self.call("holder", b.holder(ASSIGNER)).await else {
            return;
        };
        let Some(feed) = self.call("feed", b.feed()).await else {
            return;
        };
        let Some(assignments) = self.call("assignments", b.assignments()).await else {
            return;
        };
        let me = self.id().to_string();
        let mut assigned: BTreeMap<String, Vec<SlotRange>> = assignments
            .iter()
            .filter(|a| !a.is_cool())
            .map(|a| (a.scene_id.clone(), a.slots_of(&me)))
            .filter(|(_, slots)| !slots.is_empty())
            .collect();
        // Keyed nodes' partitions here: leased like a scene's slots.
        assigned.extend(assignments.iter().flat_map(|a| a.partitions_on(&me)));
        let cool: BTreeMap<String, BTreeSet<String>> = assignments
            .iter()
            .map(|a| (a.scene_id.clone(), a.replicas_on(&me)))
            .filter(|(_, nodes)| !nodes.is_empty())
            .collect();
        if cool != self.cool {
            self.cool = cool;
            self.publish_owned();
        }
        self.rt.assignments.send_if_modified(|had| {
            let moved = *had != assignments;
            *had = assignments;
            moved
        });
        if assigned != self.assigned {
            self.assigned = assigned;
            self.publish_owned();
        }
        self.rt.feed.send_if_modified(|had| {
            let moved = *had != feed;
            *had = feed;
            moved
        });
        self.seen = self.seen.max(version);
        let alive: BTreeSet<String> = members
            .iter()
            .filter(|m| m.alive)
            .map(|m| m.id.clone())
            .collect();
        if self.alive.as_ref() != Some(&alive) {
            if self.alive.is_some() {
                bump(&self.rt.counters.membership_changes);
            }
            log::info!(
                "Cluster: {} live member(s): {}",
                alive.len(),
                alive.iter().cloned().collect::<Vec<_>>().join(", ")
            );
            self.alive = Some(alive.clone());
        }
        let holder = holder.map(|h| h.owner);
        if self.assigner_holder.as_ref() != Some(&holder) {
            if self.assigner_holder.is_some() {
                bump(&self.rt.counters.assigner_changes);
            }
            log::info!(
                "Cluster: the assigner is {}",
                holder.as_deref().unwrap_or("nobody (yet)")
            );
            self.assigner_holder = Some(holder);
        }
        let view = View {
            members: members
                .iter()
                .filter(|m| m.alive)
                .map(|m| (m.id.clone(), m.capabilities.clone()))
                .collect(),
            active: members
                .iter()
                .filter(|m| m.alive && m.state == "active")
                .map(|m| m.id.clone())
                .collect(),
            addresses: members
                .iter()
                .filter(|m| m.alive)
                .map(|m| (m.id.clone(), m.addresses.clone()))
                .collect(),
        };
        self.rt.view.send_if_modified(|had| {
            let moved = *had != view;
            *had = view;
            moved
        });
        // Its own row: drained (from any instance's API, or at shutdown)
        // or active again.
        let draining = members
            .iter()
            .find(|m| m.id == me && m.incarnation == self.incarnation)
            .map(|m| m.state == "draining");
        self.members = members;
        self.rt.status.send_modify(|s| {
            s.members_alive = alive.len();
            match (draining, s.state) {
                (Some(true), MemberState::Active) => {
                    log::info!("Cluster: draining: no scenes run here until it's undrained");
                    s.state = MemberState::Draining;
                }
                (Some(false), MemberState::Draining) => {
                    log::info!("Cluster: active again: scenes may be placed here");
                    s.state = MemberState::Active;
                }
                _ => {}
            }
        });
        self.take_scenes().await;
    }

    /// Takes the slot leases of the scenes assigned here that it doesn't
    /// hold (one held by the previous owner is tried again at the next
    /// tick), and gives up the slots of a scene still assigned here that it
    /// no longer runs.
    async fn take_scenes(&mut self) {
        if !self.joined || self.stopping {
            return;
        }
        let missing: Vec<(String, SlotRange)> = self
            .assigned
            .iter()
            .flat_map(|(id, ranges)| ranges.iter().map(move |r| (id.clone(), *r)))
            .filter(|(id, r)| !self.leases.contains_key(&slot_lease(id, *r)))
            .collect();
        let now = Instant::now();
        self.waiting
            .retain(|id, _| missing.iter().any(|(m, _)| m == id));
        for (scene, _) in &missing {
            self.waiting.entry(scene.clone()).or_insert(now);
        }
        let mut announce = None;
        for (scene, range) in missing {
            let b = self.rt.backbone.clone();
            let (id, inc, ttl) = (self.id().to_string(), self.incarnation.clone(), self.ttl());
            let sent = Instant::now();
            let Some(Some(grant)) = self
                .call(
                    "acquire_slots",
                    b.acquire_slots(&scene, range, &id, &inc, ttl),
                )
                .await
            else {
                continue;
            };
            // What it held of those slots is this range's lease now; what it
            // held beside them stays as it was (as the backbone did).
            let overlapping: Vec<(String, SlotRange, Held)> = self
                .leases
                .iter()
                .filter_map(|(r, h)| {
                    let (s, held) = lease_slots(r)?;
                    (s == scene && held.overlaps(&range)).then(|| (r.clone(), held, *h))
                })
                .collect();
            for (resource, held, h) in overlapping {
                self.leases.remove(&resource);
                for left in held.minus(&range) {
                    self.leases.insert(slot_lease(&scene, left), h);
                }
            }
            self.leases.insert(
                slot_lease(&scene, range),
                Held {
                    epoch: grant.epoch,
                    deadline: sent + ttl - margin(ttl),
                },
            );
            if grant.version.is_some() {
                log::info!(
                    "Cluster: running scene [{scene}] slots {range} here (epoch {})",
                    grant.epoch
                );
                bump(&self.rt.counters.scenes_taken);
            }
            let complete = self.assigned.get(&scene).is_some_and(|want| {
                want.iter()
                    .all(|w| self.leases.contains_key(&slot_lease(&scene, *w)))
            });
            if complete && let Some(since) = self.waiting.remove(&scene) {
                let waited = since.elapsed().as_millis() as u64;
                self.rt
                    .counters
                    .handover_ms
                    .fetch_add(waited, Ordering::Relaxed);
            }
            announce = announce.max(grant.version);
        }
        // Slots of a scene still assigned here that went elsewhere: held
        // (and renewed) until the director has handed them over, so their
        // next host takes them only then; given up anyway past the drain
        // timeout and a margin (a director that never answers).
        // A keyed node's partitions not assigned here at all likewise (its
        // director may have nothing running to report them for).
        let surplus: Vec<String> = self
            .leases
            .keys()
            .filter(|r| {
                lease_slots(r).is_some_and(|(scene, range)| match self.assigned.get(scene) {
                    Some(want) => !want.contains(&range),
                    None => super::backbone::unit_node(scene).is_some(),
                })
            })
            .cloned()
            .collect();
        self.surplus.retain(|r, _| surplus.contains(r));
        let give_up = self.rt.settings.drain_timeout + SURPLUS_MARGIN;
        let mut overdue = vec![];
        for resource in surplus {
            let since = *self.surplus.entry(resource.clone()).or_insert(now);
            if since.elapsed() > give_up {
                log::warn!(
                    "Cluster: {resource} wasn't handed over within {give_up:?}; releasing it anyway"
                );
                overdue.push(resource);
            }
        }
        for resource in overdue {
            announce = announce.max(self.release_lease(&resource).await);
        }
        self.publish_owned();
        if let Some(version) = announce {
            self.announce(version).await;
        }
    }

    /// Releases one held lease; the change's version.
    async fn release_lease(&mut self, resource: &str) -> Option<i64> {
        let held = self.leases.remove(resource)?;
        self.surplus.remove(resource);
        let b = self.rt.backbone.clone();
        let (id, inc) = (self.id().to_string(), self.incarnation.clone());
        self.call("release", b.release(resource, &id, &inc, held.epoch))
            .await
            .flatten()
    }

    /// What the director reported: a scene stopped, or slots handed over.
    async fn stopped(&mut self, stop: Stopped) {
        match stop {
            Stopped::Scene(scene) => self.scene_stopped(&scene).await,
            Stopped::Slots(scene, range) => self.slots_released(&scene, range).await,
        }
    }

    /// The director handed `range` of `scene` over: its leases not assigned
    /// here go (one assigned here again meanwhile stays).
    async fn slots_released(&mut self, scene: &str, range: SlotRange) {
        let wanted = self.assigned.get(scene).cloned().unwrap_or_default();
        let going: Vec<String> = self
            .leases
            .keys()
            .filter(|r| {
                lease_slots(r).is_some_and(|(s, held)| {
                    s == scene && held.overlaps(&range) && !wanted.contains(&held)
                })
            })
            .cloned()
            .collect();
        let mut announce = None;
        for resource in going {
            log::info!("Cluster: {resource} handed over; releasing it");
            announce = announce.max(self.release_lease(&resource).await);
        }
        if let Some(version) = announce {
            self.announce(version).await;
        }
        self.publish_owned();
    }

    /// What it holds of `want` (a scene's or a keyed node's assigned
    /// ranges), with the epochs of the leases holding it. By overlap, not
    /// by exact range: a new assignment is published before its leases are
    /// taken, and a range cut out of a lease held here is still held (the
    /// lease is split when it's taken), so a scene keeping part of its
    /// slots never looks given up meanwhile.
    fn held_of(&self, unit: &str, want: &[SlotRange]) -> Vec<(SlotRange, i64)> {
        let mut out: Vec<(SlotRange, i64)> = self
            .leases
            .iter()
            .filter_map(|(r, h)| {
                let (s, held) = lease_slots(r)?;
                (s == unit).then_some((held, h.epoch))
            })
            .flat_map(|(held, epoch)| {
                want.iter()
                    .filter_map(move |w| w.intersect(&held).map(|r| (r, epoch)))
            })
            .collect();
        out.sort();
        out
    }

    /// `owned`: the scenes assigned here of which it holds an assigned slot
    /// range (the rest may still be with their previous host), with their
    /// leases' highest epoch; `held`: every scene it holds a slot lease of,
    /// running or stopping it; `slots`: per owned scene, the assigned ranges
    /// it holds, with their epochs.
    fn publish_owned(&mut self) {
        // Keyed nodes' partitions: on their own watch.
        let partitions: OwnedSlots = if self.stopping {
            BTreeMap::new()
        } else {
            self.assigned
                .iter()
                .filter(|(unit, _)| super::backbone::unit_node(unit).is_some())
                .map(|(unit, want)| (unit.clone(), self.held_of(unit, want)))
                .filter(|(_, ranges)| !ranges.is_empty())
                .collect()
        };
        self.rt.partitions.send_if_modified(|had| {
            let moved = **had != partitions;
            if moved {
                *had = Arc::new(partitions);
            }
            moved
        });
        let mut held: BTreeMap<String, i64> = BTreeMap::new();
        for (r, h) in &self.leases {
            if let Some(scene) = scene_of(r)
                && super::backbone::unit_node(scene).is_none()
            {
                let e = held.entry(scene.to_string()).or_insert(h.epoch);
                *e = (*e).max(h.epoch);
            }
        }
        let mut owned: BTreeMap<String, i64> = held
            .iter()
            .filter(|_| !self.stopping)
            .filter(|(id, _)| {
                self.assigned
                    .get(*id)
                    .is_some_and(|want| !self.held_of(id, want).is_empty())
            })
            .map(|(id, e)| (id.clone(), *e))
            .collect();
        // Cool scenes: owned by their assignment alone (epoch 0: their
        // shared queues aren't fenced; what each replica holds of them is,
        // by its rows' lease tokens).
        let replicas: BTreeMap<String, BTreeSet<String>> = if self.stopping {
            BTreeMap::new()
        } else {
            self.cool.clone()
        };
        for id in replicas.keys() {
            owned.entry(id.clone()).or_insert(0);
        }
        self.rt.replicas.send_if_modified(|had| {
            let moved = *had != replicas;
            *had = replicas;
            moved
        });
        let slots: OwnedSlots = owned
            .keys()
            .map(|id| {
                let want = self.assigned.get(id).map(Vec::as_slice).unwrap_or_default();
                (id.clone(), self.held_of(id, want))
            })
            .collect();
        self.rt.slots.send_if_modified(|had| {
            let moved = **had != slots;
            if moved {
                *had = Arc::new(slots);
            }
            moved
        });
        self.rt.held.send_if_modified(|had| {
            let moved = *had != held;
            *had = held;
            moved
        });
        let count = owned.len();
        self.rt.owned.send_if_modified(|had| {
            let moved = *had != owned;
            *had = owned;
            moved
        });
        self.rt
            .status
            .send_if_modified(|s| std::mem::replace(&mut s.scenes, count) != count);
    }

    /// The director stopped a scene: its lease is released unless the
    /// scene is (again) this instance's to run.
    async fn scene_stopped(&mut self, scene: &str) {
        if scene == ALL_STOPPED {
            // The director has stopped: every scene lease goes.
            self.stopping = true;
            let scenes: Vec<String> = self
                .leases
                .keys()
                .filter_map(|r| scene_of(r).map(str::to_string))
                .collect();
            for scene in scenes {
                Box::pin(self.scene_stopped(&scene)).await;
            }
            return;
        }
        if !self.stopping && self.assigned.contains_key(scene) {
            return;
        }
        // The scene's leases, and its keyed nodes' partitions
        // (`<scene>/<node>`).
        let units = format!("{scene}/");
        let held: Vec<String> = self
            .leases
            .keys()
            .filter(|r| scene_of(r).is_some_and(|s| s == scene || s.starts_with(&units)))
            .cloned()
            .collect();
        if held.is_empty() {
            return;
        }
        log::info!("Cluster: scene [{scene}] stopped here; releasing it");
        bump(&self.rt.counters.scenes_released);
        let mut announce = None;
        for resource in held {
            announce = announce.max(self.release_lease(&resource).await);
        }
        if let Some(version) = announce {
            self.announce(version).await;
        }
        self.publish_owned();
    }

    /// At shutdown (and when this build can't go on with the schemas):
    /// marked draining, so the assigner places its scenes
    /// elsewhere while they stop here, and their next owners take them as
    /// each lease goes, not once this instance has left.
    async fn drain(&mut self) {
        if !self.joined {
            return;
        }
        let b = self.rt.backbone.clone();
        let id = self.id().to_string();
        if let Some(Some(version)) = self.call("set_draining", b.set_draining(&id, true)).await {
            self.rt
                .status
                .send_modify(|s| s.state = MemberState::Draining);
            self.announce(version).await;
        }
    }

    /// At shutdown: the director stops this instance's scenes; each lease
    /// is released as its scene stops (leaving frees what's left).
    async fn stop_scenes(&mut self, stopped: &mut tokio::sync::mpsc::UnboundedReceiver<Stopped>) {
        self.stopping = true;
        self.publish_owned();
        let deadline = Instant::now() + self.rt.settings.drain_timeout;
        while self.leases.keys().any(|r| scene_of(r).is_some()) {
            let renew = Instant::now() + self.rt.settings.renew_every;
            let next = self
                .earliest_deadline()
                .map_or(renew, |d| d.min(renew))
                .min(deadline);
            tokio::select! {
                stop = stopped.recv() => match stop {
                    Some(stop) => self.stopped(stop).await,
                    None => break,
                },
                _ = tokio::time::sleep_until(next) => {
                    if Instant::now() >= deadline {
                        log::warn!("Cluster: scenes still stopping at shutdown; leaving anyway");
                        break;
                    }
                    self.renew_leases().await;
                }
            }
        }
    }

    /// After a commit of this instance's: the others are told the counter.
    /// Read with the rest first, so a counter that also moved for others'
    /// changes isn't taken as seen before they are.
    async fn committed(&mut self) {
        let before = self.seen;
        self.refresh().await;
        if self.seen > before {
            self.announce(self.seen).await;
        }
    }

    /// Tells the other live members that the counter is `version` now.
    async fn announce(&mut self, version: i64) {
        self.seen = self.seen.max(version);
        let targets: Vec<String> = self
            .members
            .iter()
            .filter(|m| m.alive && m.id != self.rt.settings.instance_id)
            .filter_map(|m| m.addresses.get("internal")?.as_str().map(str::to_string))
            .collect();
        for failure in self.rt.gossip.announce(version, &targets).await {
            log::debug!("Cluster: notice not sent to {failure}");
        }
    }

    async fn refused(&mut self, from: std::net::SocketAddr) {
        bump(&self.rt.counters.gossip_refused);
        if self.warn_refused.allow() {
            let message = format!(
                "datagrams from {from} on the internal channel aren't signed with this cluster's secret: refused"
            );
            log::warn!("Cluster: {message}");
            self.report(kind::GOSSIP_REFUSED, &message).await;
        }
    }

    /// Frees what's held and marks the instance left, so others needn't wait
    /// for its leases to expire.
    async fn leave(&mut self) {
        if !self.joined {
            self.rt.status.send_modify(|s| s.state = MemberState::Left);
            return;
        }
        self.rt
            .status
            .send_modify(|s| s.state = MemberState::Leaving);
        let b = self.rt.backbone.clone();
        let (id, inc) = (self.id().to_string(), self.incarnation.clone());
        // `leave` frees every lease of the incarnation too.
        match tokio::time::timeout(LEAVE_TIMEOUT, b.leave(&id, &inc)).await {
            Ok(Ok(version)) => {
                log::info!("Cluster: left");
                self.announce(version).await;
            }
            Ok(Err(e)) => log::warn!("Cluster: couldn't leave cleanly: {e}"),
            Err(_) => log::warn!("Cluster: couldn't leave cleanly: no answer in time"),
        }
        self.leases.clear();
        self.joined = false;
        self.publish_owned();
        self.rt.status.send_modify(|s| {
            s.state = MemberState::Left;
            s.assigner = false;
            s.assigner_epoch = None;
        });
    }
}

#[cfg(test)]
mod tests;
