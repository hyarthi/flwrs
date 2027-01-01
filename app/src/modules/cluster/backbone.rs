//! The backbone: what the cluster keeps in its database (`[db.cluster]`),
//! behind a backend-neutral trait. Membership (`instances`), leases with
//! epochs, the change counter, and instances' issues. Every time is the
//! database's (`now()`), never an instance's clock; durations go in as
//! milliseconds and ages come back as milliseconds.
//!
//! The rules every backend keeps (checked by the conformance tests below,
//! run on each database the test variables name):
//! - An instance id is held by one incarnation at a time: joining waits
//!   while another incarnation's heartbeat is fresh (`Joined::Held`).
//! - A lease is free, or held by one incarnation of one instance until its
//!   expiry. Taking it from nobody or after expiry raises the epoch; renewing
//!   keeps it. A renewal fails once the lease expired, or once the holder's
//!   instance row belongs to another incarnation (it was replaced).
//! - The change counter goes up with every change others should notice
//!   (joins, leaves, lease owners); it's returned so the change can be
//!   announced.
//! - A location reservation counts while its instance holds its scene's
//!   lease at its epoch; writers take one lock row, drop what no longer
//!   counts and refuse what overlaps another scene's.

pub(crate) mod mysql;
pub(crate) mod postgres;

use crate::modules::slots::SlotRange;
use std::collections::BTreeMap;

use async_trait::async_trait;
use flwrs_core::store::StoreError;
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// An instance as it joins.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    pub id: String,
    pub incarnation: String,
    /// JSON objects.
    pub addresses: serde_json::Value,
    pub labels: serde_json::Value,
    pub capabilities: serde_json::Value,
}

/// How a join went.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Joined {
    /// The id is this incarnation's now; the change counter's new value.
    Joined { version: i64 },
    /// Another incarnation holds the id and its heartbeat is fresh.
    Held {
        incarnation: String,
        heartbeat_age: Duration,
    },
}

/// An instance's row.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub(crate) struct MemberRow {
    pub id: String,
    pub incarnation: String,
    /// `joining`, `active`, `draining` or `left`.
    pub state: String,
    /// Not left, and its heartbeat younger than a lease.
    pub alive: bool,
    #[schema(value_type = Object)]
    pub addresses: serde_json::Value,
    #[schema(value_type = Object)]
    pub labels: serde_json::Value,
    #[schema(value_type = Object)]
    pub capabilities: serde_json::Value,
    /// RFC 3339, UTC.
    pub join_time: String,
    pub heartbeat_time: String,
    /// How long ago its last heartbeat was, on the database's clock.
    pub heartbeat_age_ms: i64,
}

/// A lease granted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Grant {
    pub epoch: i64,
    /// The change counter's new value when the owner changed (a fresh
    /// grant), `None` for a renewal of one already held.
    pub version: Option<i64>,
}

/// Who holds a lease now.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct Holder {
    pub owner: String,
    pub incarnation: String,
    pub epoch: i64,
    pub expire_in_ms: i64,
}

/// Scenes' slot leases: `scene/<id>/<from>-<to>`.
pub(crate) const SCENE_PREFIX: &str = "scene/";

/// The lease of `scene`'s slots `range`.
pub(crate) fn slot_lease(scene: &str, range: SlotRange) -> String {
    format!("{SCENE_PREFIX}{scene}/{range}")
}

/// The prefix of every slot lease of `scene`.
pub(crate) fn scene_leases(scene: &str) -> String {
    format!("{SCENE_PREFIX}{scene}/")
}

/// The row `scene/<id>` writers of the scene's slot leases lock (never
/// held).
pub(crate) fn scene_lock(scene: &str) -> String {
    format!("{SCENE_PREFIX}{scene}")
}

/// A keyed node's partitions are leased as a unit of their own, under its
/// scene's prefix: `<scene>/<node>` (leases `scene/<scene>/<node>/<from>-<to>`,
/// locked by `scene/<scene>/<node>`), taken and handed over as a scene's slots.
pub(crate) fn partition_unit(scene: &str, node: &str) -> String {
    format!("{scene}/{node}")
}

/// A partition unit's scene and node (`None` for a scene's own id).
pub(crate) fn unit_node(unit: &str) -> Option<(&str, &str)> {
    unit.split_once('/')
}

/// The scene and slots a slot lease is for (a partition unit's
/// `<scene>/<node>` for a keyed node's).
pub(crate) fn lease_slots(resource: &str) -> Option<(&str, SlotRange)> {
    let (scene, range) = resource.strip_prefix(SCENE_PREFIX)?.rsplit_once('/')?;
    Some((scene, SlotRange::parse(range)?))
}

/// One of a scene's slot leases as `acquire_slots` reads it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SlotLeaseRow {
    pub resource: String,
    pub owner: Option<String>,
    pub incarnation: Option<String>,
    pub epoch: i64,
    /// Held and not expired.
    pub live: bool,
}

/// What `acquire_slots` writes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SlotsPlan {
    /// Another incarnation holds overlapping slots.
    Refused,
    /// This incarnation holds exactly that range: renewed.
    Renew,
    /// `copies`: (row, new resource) copied as they are (what's left of an
    /// overlapping row, trimmed or split); then `deletes`; then the range's
    /// row written with `epoch`. `fresh`: slots changed hands (a change
    /// others notice); else this incarnation goes on with slots it held.
    Take {
        copies: Vec<(String, String)>,
        deletes: Vec<String>,
        epoch: i64,
        fresh: bool,
    },
}

/// Whether `prune_leases` keeps `resource`: it's in `keep`, or `prefix` +
/// its first segment is.
pub(crate) fn kept(resource: &str, prefix: &str, keep: &std::collections::HashSet<String>) -> bool {
    if keep.contains(resource) {
        return true;
    }
    let Some(rest) = resource.strip_prefix(prefix) else {
        return false;
    };
    let first = rest.split_once('/').map_or(rest, |(f, _)| f);
    keep.contains(&format!("{prefix}{first}"))
}

/// The rule every backend's `acquire_slots` follows. `rows`: the scene's
/// slot leases (rows that aren't one are ignored). The new range's epoch:
/// the overlapping rows' highest, kept when they're all this incarnation's
/// live ones (it goes on holding those slots, so nothing of its own is
/// fenced), else + 1 (above every epoch those slots had).
///
/// A scene that turns cool or hot is fenced by other leases from then on:
/// its nodes' own, or its slots'. Taken above the highest of those, too; a
/// lease still held from before the turn has been overtaken by them, and is
/// taken anew. `floor`: for a node's lease, its scene's ([`unit_floor`]);
/// for a scene's, its nodes' are among `rows`.
pub(crate) fn plan_slots(
    scene: &str,
    rows: &[SlotLeaseRow],
    want: SlotRange,
    id: &str,
    incarnation: &str,
    floor: i64,
) -> SlotsPlan {
    let overlapping: Vec<(&SlotLeaseRow, SlotRange)> = rows
        .iter()
        .filter_map(|r| {
            let (s, range) = lease_slots(&r.resource)?;
            (s == scene && range.overlaps(&want)).then_some((r, range))
        })
        .collect();
    let mine = |r: &SlotLeaseRow| {
        r.live && r.owner.as_deref() == Some(id) && r.incarnation.as_deref() == Some(incarnation)
    };
    if overlapping.iter().any(|(r, _)| r.live && !mine(r)) {
        return SlotsPlan::Refused;
    }
    let nodes = format!("{scene}/");
    let floor = rows
        .iter()
        .filter(|r| lease_slots(&r.resource).is_some_and(|(s, _)| s.starts_with(&nodes)))
        .map(|r| r.epoch)
        .fold(floor, i64::max);
    let top = overlapping.iter().map(|(r, _)| r.epoch).max().unwrap_or(0);
    let overtaken = floor > top;
    if let [(r, range)] = overlapping.as_slice()
        && *range == want
        && mine(r)
        && !overtaken
    {
        return SlotsPlan::Renew;
    }
    let going_on =
        !overtaken && !overlapping.is_empty() && overlapping.iter().all(|(r, _)| mine(r));
    let top = top.max(floor);
    let mut copies = vec![];
    let mut deletes = vec![];
    for (r, range) in &overlapping {
        for left in range.minus(&want) {
            copies.push((r.resource.clone(), slot_lease(scene, left)));
        }
        deletes.push(r.resource.clone());
    }
    SlotsPlan::Take {
        copies,
        deletes,
        epoch: if going_on { top } else { top + 1 },
        fresh: !going_on,
    }
}

/// Where a node's lease (a partition unit's) finds the epochs it goes above
/// ([`plan_slots`]): the scene, and the prefix of its leases.
pub(crate) fn unit_floor(unit: &str) -> Option<(&str, String)> {
    unit_node(unit).map(|(scene, _)| (scene, scene_leases(scene)))
}

/// The highest epoch of `scene`'s own slot leases among `rows` (resource,
/// epoch), leaving its nodes' out.
pub(crate) fn floor_of(scene: &str, rows: &[(String, i64)]) -> i64 {
    rows.iter()
        .filter(|(r, _)| lease_slots(r).is_some_and(|(s, _)| s == scene))
        .map(|(_, epoch)| *epoch)
        .max()
        .unwrap_or(0)
}

/// The scenes in a status report being written: what changed since the
/// incarnation's last one.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SceneReports {
    /// `set` is every scene: whatever is stored goes (an incarnation's
    /// first report, or when it isn't known what's stored).
    pub whole: bool,
    /// Scene id → its summary (a JSON object).
    pub set: Vec<(String, serde_json::Value)>,
    pub remove: Vec<String>,
}

/// [`Backbone::status_reports`]' rows put together: an instance's report
/// (scene id empty) or one of its scenes'.
pub(crate) type ReportRow = (
    String,
    String,
    Option<String>,
    String,
    Option<i64>,
    Option<i64>,
);

/// The reports in `rows` (instance, scene, incarnation, JSON, age, time),
/// each with its scenes in it, by id.
pub(crate) fn assemble_reports(rows: Vec<ReportRow>) -> Vec<StatusReport> {
    let mut reports: BTreeMap<String, StatusReport> = BTreeMap::new();
    let mut scenes: BTreeMap<String, BTreeMap<String, serde_json::Value>> = BTreeMap::new();
    for (instance_id, scene_id, incarnation, json, age_ms, time_ms) in rows {
        let report: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
        if !scene_id.is_empty() {
            scenes
                .entry(instance_id)
                .or_default()
                .insert(scene_id, report);
            continue;
        }
        reports.insert(
            instance_id.clone(),
            StatusReport {
                instance_id,
                incarnation: incarnation.unwrap_or_default(),
                report,
                age_ms: age_ms.unwrap_or_default(),
                time_ms: time_ms.unwrap_or_default(),
            },
        );
    }
    for (id, scenes) in scenes {
        if let Some(report) = reports.get_mut(&id).and_then(|r| r.report.as_object_mut()) {
            report.insert("scenes".into(), scenes.into_values().collect());
        }
    }
    reports.into_values().collect()
}

/// An instance's last status report, its scenes included (`scenes` in
/// `report`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatusReport {
    pub instance_id: String,
    pub incarnation: String,
    pub report: serde_json::Value,
    /// Milliseconds since it was written, on the database's clock.
    pub age_ms: i64,
    /// When it was written (Unix ms, the database's clock): the same each
    /// time the same report is read, so rates go by it.
    pub time_ms: i64,
}

/// A scene's last known load, as the assigner keeps it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SceneLoadRow {
    pub scene_id: String,
    /// A JSON object (`balance::Load`).
    pub figures: serde_json::Value,
    /// Milliseconds since it was written, on the database's clock.
    pub age_ms: i64,
}

/// Where a scene runs, as the assigner decided: `instance_id`, or nowhere
/// (`problem` says why).
#[derive(Debug, Clone, Default, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct Assignment {
    pub scene_id: String,
    pub instance_id: Option<String>,
    pub problem: Option<String>,
    /// When it got this instance (RFC 3339, UTC); `None` in what's written.
    pub assign_time: Option<String>,
    /// Why it was moved there, when not to place it: `rebalance`,
    /// `manual` (an operator's order) or `pin` (back to where it's pinned).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// Its owner may give the move up (a rebalance whose drain runs out
    /// of time, losing events not allowed).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub abandonable: bool,
    /// How long ago it got this instance, on the database's clock (read
    /// only).
    #[serde(skip)]
    pub age_ms: Option<i64>,
    /// The slot map: the instances running it and their slots (one host,
    /// `instance_id`, holding `[0, 1)` for a scene without partitioning).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<crate::modules::slots::HostSlots>,
    /// A cool scene's: where each node's replicas run (its `instance_id`
    /// is then the first replica's, for display; `hosts` stays empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replicas: Vec<crate::modules::cool::NodeReplicas>,
}

impl Assignment {
    /// Its slot map; a row without one (written before slot maps) is
    /// `instance_id` holding `[0, 1)`.
    pub(crate) fn slot_map(&self) -> Vec<crate::modules::slots::HostSlots> {
        if !self.hosts.is_empty() {
            return self.hosts.clone();
        }
        self.instance_id
            .iter()
            .map(|id| crate::modules::slots::HostSlots {
                instance_id: id.clone(),
                slots: vec![SlotRange { from: 0, to: 1 }],
            })
            .collect()
    }

    /// A cool scene's nodes with a replica on `instance`.
    pub(crate) fn replicas_on(&self, instance: &str) -> BTreeSet<String> {
        self.replicas
            .iter()
            .filter(|n| n.instances.iter().any(|i| i == instance))
            .map(|n| n.node_id.clone())
            .collect()
    }

    /// A cool scene's keyed nodes' partitions `instance` holds: the lease
    /// unit ([`partition_unit`]) → its ranges.
    pub(crate) fn partitions_on(&self, instance: &str) -> Vec<(String, Vec<SlotRange>)> {
        self.replicas
            .iter()
            .filter_map(|n| {
                let ranges = n
                    .partitions
                    .iter()
                    .find(|h| h.instance_id == instance)?
                    .slots
                    .clone();
                (!ranges.is_empty()).then(|| (partition_unit(&self.scene_id, &n.node_id), ranges))
            })
            .collect()
    }

    /// Whether it's a cool scene's (placed by node).
    pub(crate) fn is_cool(&self) -> bool {
        !self.replicas.is_empty()
    }

    /// The slots `instance` runs (none when it isn't one of its hosts).
    pub(crate) fn slots_of(&self, instance: &str) -> Vec<SlotRange> {
        self.slot_map()
            .into_iter()
            .find(|h| h.instance_id == instance)
            .map(|h| h.slots)
            .unwrap_or_default()
    }
}

/// A slot map as stored.
pub(crate) fn hosts_json(hosts: &[crate::modules::slots::HostSlots]) -> String {
    serde_json::to_string(hosts).unwrap_or_else(|_| "[]".into())
}

/// A cool scene's replicas as stored.
pub(crate) fn replicas_json(replicas: &[crate::modules::cool::NodeReplicas]) -> String {
    serde_json::to_string(replicas).unwrap_or_else(|_| "[]".into())
}

/// Stored replicas; ones that don't read are none (a newer instance's).
pub(crate) fn replicas_of(text: &str) -> Vec<crate::modules::cool::NodeReplicas> {
    serde_json::from_str(text).unwrap_or_default()
}

/// A stored slot map; one that doesn't read is none (a newer instance's).
pub(crate) fn hosts_of(text: &str) -> Vec<crate::modules::slots::HostSlots> {
    serde_json::from_str(text).unwrap_or_default()
}

/// A move its owner gave up: it keeps running the scene at `epoch`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AbandonRow {
    pub scene_id: String,
    pub instance_id: String,
    pub epoch: i64,
    pub age_ms: i64,
}

/// An operator's order to move a scene (`orders::Target` as JSON).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MoveOrder {
    /// Tells it from a later one for the same scene.
    pub order_id: String,
    pub scene_id: String,
    pub target: serde_json::Value,
}

/// Where a scene is to be kept (`orders::Target` as JSON).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PinRow {
    pub scene_id: String,
    pub target: serde_json::Value,
    /// It stays unplaced while no instance of the target can run it,
    /// rather than running elsewhere.
    pub hold: bool,
}

/// What an order does to the scene's pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pinning {
    /// Dropped.
    None,
    /// Kept there; elsewhere while it can't run there.
    Pinned,
    /// Kept there; nowhere while it can't run there.
    Held,
}

/// An instance's taints as set at run time (a JSON array of `Taint`s).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TaintRow {
    pub instance_id: String,
    pub taints: serde_json::Value,
}

/// A location held cluster-wide by a node.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct LocationRow {
    pub scene_id: String,
    pub node_id: String,
    /// The canonical URL.
    pub location: String,
    /// Asked for by the running plugin (else declared by its settings).
    pub requested: bool,
    /// The instance running the scene.
    pub instance_id: String,
}

/// Who takes locations: an instance for a scene whose lease it holds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocationHolder<'a> {
    pub scene_id: &'a str,
    pub instance_id: &'a str,
    pub incarnation: &'a str,
    /// The scene lease's.
    pub epoch: i64,
}

/// A location wanted by a node, and another scene's that overlaps it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LocationClash {
    pub node_id: String,
    pub location: String,
    pub held: LocationRow,
}

/// The rows of `others` each wanted (node, location) overlaps.
fn clashes(wanted: &[(String, String)], others: &[LocationRow]) -> Vec<LocationClash> {
    let mut out = vec![];
    for (node_id, location) in wanted {
        for held in others {
            if crate::modules::reservations::locations_overlap(location, &held.location) {
                out.push(LocationClash {
                    node_id: node_id.clone(),
                    location: location.clone(),
                    held: held.clone(),
                });
            }
        }
    }
    out
}

/// Not the scene's holder at that epoch: what `reserve_locations` answers.
fn not_holder(h: &LocationHolder) -> StoreError {
    StoreError::Fenced(format!(
        "{} doesn't hold scene {} at epoch {}",
        h.instance_id, h.scene_id, h.epoch
    ))
}

/// An issue an instance reported.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub(crate) struct IssueRow {
    /// The issue's id (`POST /api/cluster/issues/by-id/{id}/close`).
    pub id: i64,
    pub instance_id: String,
    pub incarnation: String,
    pub kind: String,
    pub message: String,
    pub first_time: String,
    pub last_time: String,
    pub count: i64,
    /// Null while open.
    pub resolve_time: Option<String>,
}

/// A `LIKE` pattern for the keys starting with `prefix` (`!` the escape):
/// a range of the primary key (Postgres: of its pattern index), so only
/// those rows are read and locked.
pub(crate) fn like_prefix(prefix: &str) -> String {
    let mut pattern = String::with_capacity(prefix.len() + 1);
    for c in prefix.chars() {
        if matches!(c, '!' | '%' | '_') {
            pattern.push('!');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

/// What a counted change is about, for the change log: a topic and the
/// item (a scene, an instance, a lease's resource), `None` for anything in
/// the topic. Topics: `scenes`, `plugins`, `probes` (the main database's,
/// see `feed_bump`), [`topic::MEMBER`], [`topic::LEASE`],
/// [`topic::ASSIGNMENT`], [`topic::ORDER`].
pub(crate) type Logged<'a> = (&'a str, Option<&'a str>);

/// The change log's topics written by the backbone.
pub(crate) mod topic {
    /// An instance's row (joined, left, capabilities, draining, taints, or
    /// its liveness as the assigner saw it flip).
    pub(crate) const MEMBER: &str = "member";
    /// A lease taken or released.
    pub(crate) const LEASE: &str = "lease";
    /// A scene's assignment written or removed.
    pub(crate) const ASSIGNMENT: &str = "assignment";
    /// Operators' orders, pins and moves given up.
    pub(crate) const ORDER: &str = "order";
}

/// The log's columns for `logged` (one row at least: a version without
/// rows would look like a gap).
pub(crate) fn log_columns(logged: &[Logged<'_>]) -> (Vec<String>, Vec<Option<String>>) {
    if logged.is_empty() {
        return (vec![topic::ORDER.to_string()], vec![None]);
    }
    logged
        .iter()
        .map(|(t, i)| (t.to_string(), i.map(str::to_string)))
        .unzip()
}

/// One row of the change log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangeRow {
    pub version: i64,
    pub topic: String,
    pub item: Option<String>,
}

/// The change log after a version: its rows in order, the lowest version
/// still kept (`None`: empty), and the counter now.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChangeTail {
    pub rows: Vec<ChangeRow>,
    pub floor: Option<i64>,
    pub version: i64,
}

impl ChangeTail {
    /// Changes after `after` were pruned before they were read: whoever is
    /// that far behind reads everything again.
    pub(crate) fn has_gap(&self, after: i64) -> bool {
        match self.floor {
            Some(floor) => floor > after + 1 && self.version > after,
            None => self.version > after,
        }
    }
}

#[async_trait]
pub(crate) trait Backbone: Send + Sync {
    /// The change log's rows of the versions after `after`, at most `limit`
    /// versions (every version logs a row at least), with the lowest
    /// version kept and the counter.
    async fn changes_since(&self, after: i64, limit: u32) -> Result<ChangeTail, StoreError>;

    /// Counts a change that only says something happened (the assigner
    /// noting members it saw die or come back, a new assigner telling
    /// everyone to read members again): the counter's new value.
    async fn note(&self, logged: &[Logged<'_>]) -> Result<i64, StoreError>;

    /// Drops change log rows older than `age` (the newest version is always
    /// kept); how many went.
    async fn prune_changes(&self, age: Duration) -> Result<u64, StoreError>;

    /// The instances with these ids, as [`Backbone::members`] has them.
    async fn members_of(&self, ids: &[String], ttl: Duration)
    -> Result<Vec<MemberRow>, StoreError>;

    /// The assignments of these scenes (missing ones have none).
    async fn assignments_of(&self, scene_ids: &[String]) -> Result<Vec<Assignment>, StoreError>;

    /// Takes the instance id for `member.incarnation` (marked active,
    /// heartbeat now), unless another incarnation's heartbeat is younger
    /// than `ttl`.
    async fn join(&self, member: &Member, ttl: Duration) -> Result<Joined, StoreError>;

    /// Refreshes the heartbeat and moves the instance row's expiry to `ttl`
    /// from now, which keeps every lease of this incarnation (leases ride on
    /// it): `false` when the id belongs to another incarnation now, left, or
    /// its expiry passed already (its leases may be someone else's by now:
    /// the instance joins again as a new incarnation).
    async fn heartbeat(
        &self,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<bool, StoreError>;

    /// Replaces what this incarnation's row says it can do: the counter's new
    /// value, or `None` when the row isn't this incarnation's (any more).
    async fn set_capabilities(
        &self,
        id: &str,
        incarnation: &str,
        capabilities: &serde_json::Value,
    ) -> Result<Option<i64>, StoreError>;

    /// Marks the instance draining (no scenes placed on it; those it runs
    /// move) or active again: the counter's new value, or `None` when no
    /// joined instance has that id (unknown or left). A rejoin makes it
    /// active.
    async fn set_draining(&self, id: &str, draining: bool) -> Result<Option<i64>, StoreError>;

    /// Marks the instance left, frees its leases and drops its status
    /// report; the counter's new value.
    async fn leave(&self, id: &str, incarnation: &str) -> Result<i64, StoreError>;

    /// Every instance (left ones too, until pruned), by id.
    async fn members(&self, ttl: Duration) -> Result<Vec<MemberRow>, StoreError>;

    /// The change counter.
    async fn version(&self) -> Result<i64, StoreError>;

    /// The change feed: each topic's counter (bumped by the main database's
    /// write transactions; see `feed_bump`).
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "the change log tells what changed; kept for tests"
        )
    )]
    async fn feed(&self) -> Result<std::collections::BTreeMap<String, i64>, StoreError>;

    /// Takes `resource` (kept by the instance's heartbeat; `ttl` only fills
    /// in the row's informational expiry): the same epoch if this
    /// incarnation holds it already, `None` while someone else does, or when
    /// the instance's row isn't this incarnation's or has expired. A lease
    /// is held while
    /// its owner's instance row is that incarnation's, not left, and not
    /// past its expiry.
    async fn acquire(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<Option<Grant>, StoreError>;

    /// Frees a held lease: the counter's new value, `None` if it wasn't held.
    // For leases given up while running (scenes handed over); leaving frees
    // every lease at once, so nothing calls it yet but the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn release(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
    ) -> Result<Option<i64>, StoreError>;

    /// The lease's holder, if it's held and not expired.
    async fn holder(&self, resource: &str) -> Result<Option<Holder>, StoreError>;

    /// Gives a lease this incarnation holds at `epoch` to the instance `to`,
    /// if that's live and active: it holds it from then on, at the next
    /// epoch, and finds out when it acquires it. `None`: nothing changed.
    async fn hand_over(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
        to: &str,
    ) -> Result<Option<i64>, StoreError>;

    /// Every held, unexpired lease whose resource starts with `prefix`, by
    /// resource.
    async fn holders(&self, prefix: &str) -> Result<Vec<(String, Holder)>, StoreError>;

    /// The lease's epoch, held or not (`None`: never taken). Lease rows
    /// stay when freed, so it's the highest epoch ever granted for it.
    // Scenes' leases are slot ranges now (`last_epoch_under`); kept for the
    // conformance tests of plain leases.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn last_epoch(&self, resource: &str) -> Result<Option<i64>, StoreError>;

    /// Takes slots `range` of `scene` (lease `scene/<id>/<from>-<to>`) for
    /// `ttl`, trimming or splitting the scene's other slot leases that
    /// overlap it (`plan_slots`): `None` while another incarnation holds one
    /// of them, or when the instance's row isn't this incarnation's. Writers
    /// of one scene's slot leases take turns on the row `scene/<id>`.
    async fn acquire_slots(
        &self,
        scene: &str,
        range: SlotRange,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<Option<Grant>, StoreError>;

    /// The highest epoch of any lease whose resource starts with `prefix`,
    /// held or not (`None`: none).
    async fn last_epoch_under(&self, prefix: &str) -> Result<Option<i64>, StoreError>;

    /// Who holds `scene`'s slot `slot` now (its range's lease).
    async fn slot_holder(&self, scene: &str, slot: u32) -> Result<Option<Holder>, StoreError> {
        Ok(self
            .holders(&scene_leases(scene))
            .await?
            .into_iter()
            // The prefix is also the scene's nodes' with leases of their own.
            .find(|(r, _)| {
                lease_slots(r).is_some_and(|(of, range)| of == scene && range.contains(slot))
            })
            .map(|(_, h)| h))
    }

    /// Deletes the leases whose resource starts with `prefix`, isn't in
    /// `keep` (nor is `prefix` + its first segment, so `scene/<id>` keeps
    /// every lease of the scene), and expired more than `age` ago; how many
    /// went. (Their epochs
    /// start over if the resource is ever taken again: only for resources
    /// that are gone for good, such as deleted scenes.)
    async fn prune_leases(
        &self,
        prefix: &str,
        keep: &std::collections::HashSet<String>,
        age: Duration,
    ) -> Result<u64, StoreError>;

    /// Every assignment, by scene id.
    async fn assignments(&self) -> Result<Vec<Assignment>, StoreError>;

    /// Writes the assigner's decisions in one transaction: `set` upserted (a
    /// row's `assign_time` moves only when its instance or slot map
    /// changes), `remove`
    /// deleted. Only while `id` / `incarnation` holds lease `lease` as
    /// `epoch`, unexpired (`None` otherwise: another instance assigns now).
    /// The counter's new value.
    async fn assign(
        &self,
        lease: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
        set: &[Assignment],
        remove: &[String],
    ) -> Result<Option<i64>, StoreError>;

    /// Takes locations for the holder's scene, all or none, refused
    /// (`Ok(Err)`) with the overlapping locations of other scenes, or
    /// `Err(Fenced)` unless the holder has the scene's lease at its epoch,
    /// unexpired. `declare: Some(kept)`: the scene's declared locations
    /// become `wanted` (node, location), and of what nodes asked for only
    /// the `kept` nodes' stays; `None`: `wanted` added as asked for.
    async fn reserve_locations(
        &self,
        holder: &LocationHolder<'_>,
        wanted: &[(String, String)],
        declare: Option<&[String]>,
    ) -> Result<Result<(), Vec<LocationClash>>, StoreError>;

    /// Deletes the scene's rows `instance_id` wrote: with a node, what it
    /// asked for (`locations`; empty: all of it); without, all of them.
    async fn release_locations(
        &self,
        scene_id: &str,
        instance_id: &str,
        node_id: Option<&str>,
        locations: &[String],
    ) -> Result<(), StoreError>;

    /// The locations held now (rows that count), by scene, node, location.
    async fn locations(&self) -> Result<Vec<LocationRow>, StoreError>;

    /// Writes this incarnation's status report: `report` (a JSON object,
    /// without its scenes) replaces its last one, `scenes` says what changed
    /// of them. `false`: nothing written, as what's stored isn't this
    /// incarnation's (or is gone): it reports whole next. Not a change: the
    /// counter doesn't move.
    async fn report_status(
        &self,
        id: &str,
        incarnation: &str,
        report: &serde_json::Value,
        scenes: &SceneReports,
    ) -> Result<bool, StoreError>;

    /// Every instance's last status report, by id, with its age: read in
    /// one statement, so its scenes are as of its time.
    async fn status_reports(&self) -> Result<Vec<StatusReport>, StoreError>;

    /// Records that `id` gave up a move of `scene_id` and keeps running it
    /// (it must hold the scene's lease at `epoch`: `false` otherwise); a
    /// change, so the assigner hears of it.
    async fn abandon_move(
        &self,
        scene_id: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
    ) -> Result<bool, StoreError>;

    /// The moves given up and not handled yet.
    async fn move_abandons(&self) -> Result<Vec<AbandonRow>, StoreError>;

    /// Forgets handled ones.
    async fn clear_abandons(&self, scene_ids: &[String]) -> Result<(), StoreError>;

    /// Writes the rebalancer's state (a JSON object). Not a change.
    async fn put_rebalance(&self, state: &serde_json::Value) -> Result<(), StoreError>;

    /// The rebalancer's state as last written, with its age.
    async fn rebalance_state(&self) -> Result<Option<(serde_json::Value, i64)>, StoreError>;

    /// Records an operator's move, replacing the scene's earlier order, and
    /// with it the scene's pin: the order's target, or none. A change (its
    /// counter's new value), so the assigner hears of it.
    async fn order_move(&self, order: &MoveOrder, pin: Pinning) -> Result<i64, StoreError>;

    /// The orders not carried out yet, by scene.
    async fn move_orders(&self) -> Result<Vec<MoveOrder>, StoreError>;

    /// Forgets handled orders, by order id (a newer one for the scene stays).
    async fn clear_orders(&self, order_ids: &[String]) -> Result<(), StoreError>;

    /// The scenes' pins, by scene.
    async fn pins(&self) -> Result<Vec<PinRow>, StoreError>;

    /// Drops a scene's pin (a change): `None` when it had none.
    async fn unpin(&self, scene_id: &str) -> Result<Option<i64>, StoreError>;

    /// Deletes pins older than `age` of scenes not in `keep` (gone); how
    /// many.
    async fn prune_pins(
        &self,
        keep: &std::collections::HashSet<String>,
        age: Duration,
    ) -> Result<u64, StoreError>;

    /// Sets an instance's taints (a JSON array), replacing its config's;
    /// `None` clears them, so its config's apply again. A change.
    async fn set_taints(
        &self,
        instance_id: &str,
        taints: Option<&serde_json::Value>,
    ) -> Result<i64, StoreError>;

    /// The taints set at run time, by instance.
    async fn taints(&self) -> Result<Vec<TaintRow>, StoreError>;

    /// Asks for a rebalancing pass (a change); a pending one is replaced.
    async fn order_rebalance(&self, order_id: &str) -> Result<i64, StoreError>;

    /// The rebalancing pass asked for, if any (its order id).
    async fn rebalance_order(&self) -> Result<Option<String>, StoreError>;

    /// Forgets it, unless another was asked for since.
    async fn clear_rebalance_order(&self, order_id: &str) -> Result<(), StoreError>;

    /// Writes scenes' loads (scene id, a JSON object), replacing what each
    /// had. Not a change: the counter doesn't move.
    async fn put_loads(&self, loads: &[(String, serde_json::Value)]) -> Result<(), StoreError>;

    /// Every scene's last known load, with its age.
    async fn scene_loads(&self) -> Result<Vec<SceneLoadRow>, StoreError>;

    /// Deletes the loads not written for `age` (scenes gone, or long
    /// stopped); how many.
    async fn prune_loads(&self, age: Duration) -> Result<u64, StoreError>;

    /// Records an issue: the instance's open one of `kind` counted again
    /// (with this message), else a new one.
    async fn report(
        &self,
        id: &str,
        incarnation: &str,
        kind: &str,
        message: &str,
    ) -> Result<(), StoreError>;

    /// Closes the instance's open issue of `kind`, if any.
    async fn resolve(&self, id: &str, kind: &str) -> Result<(), StoreError>;

    /// Closes an open issue by its id, whatever its instance (someone
    /// dealt with it): `false` when no open issue has that id.
    async fn close_issue(&self, issue_id: i64) -> Result<bool, StoreError>;

    /// The latest issues (open only, or all), newest first.
    async fn issues(&self, open_only: bool, limit: u32) -> Result<Vec<IssueRow>, StoreError>;

    /// Deletes instances not heard of for `keep` (left or dead), their
    /// status reports, and issues resolved longer ago.
    async fn prune(&self, keep: Duration) -> Result<(), StoreError>;
}

/// The backbone over the cluster database.
pub(crate) fn of(db: &flwrs_core::db::Database) -> Result<Arc<dyn Backbone>, StoreError> {
    match db {
        flwrs_core::db::Database::Postgres(db) => Ok(Arc::new(postgres::PostgresBackbone::new(
            db.pool.clone().reserved(),
        ))),
        flwrs_core::db::Database::Mysql(db) => Ok(Arc::new(mysql::MysqlBackbone::new(
            db.pool.clone().reserved(),
        ))),
        flwrs_core::db::Database::SQLite(_) => Err(StoreError::Refused(
            "the cluster database can't be SQLite".into(),
        )),
    }
}

/// Milliseconds, for the database.
fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// A JSON column's text as a value (`{}` if it doesn't parse).
fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|_| serde_json::json!({}))
}

#[cfg(test)]
pub(crate) mod tests {
    //! The conformance suite: every backbone keeps the rules above.

    use super::*;
    use serde_json::json;

    /// Leases and heartbeats short enough for tests (the database's clock).
    pub(crate) const TTL: Duration = Duration::from_millis(600);

    /// The backbones a test runs on; their databases go when the loop over
    /// them ends.
    pub(crate) struct Backbones {
        list: Vec<(&'static str, Arc<dyn Backbone>)>,
        cleanup: flwrs_core::testing::Cleanup,
    }

    pub(crate) struct BackbonesIter {
        list: std::vec::IntoIter<(&'static str, Arc<dyn Backbone>)>,
        _cleanup: flwrs_core::testing::Cleanup,
    }

    impl Iterator for BackbonesIter {
        type Item = (&'static str, Arc<dyn Backbone>);
        fn next(&mut self) -> Option<Self::Item> {
            self.list.next()
        }
    }

    impl IntoIterator for Backbones {
        type Item = (&'static str, Arc<dyn Backbone>);
        type IntoIter = BackbonesIter;
        fn into_iter(self) -> BackbonesIter {
            BackbonesIter {
                list: self.list.into_iter(),
                _cleanup: self.cleanup,
            }
        }
    }

    /// A fresh cluster database on each server the test variables name.
    pub(crate) async fn backbones() -> Backbones {
        let mut out: Vec<(&'static str, Arc<dyn Backbone>)> = vec![];
        let mut cleanup = flwrs_core::testing::Cleanup::none();
        if let Some(store) = flwrs_core::postgres::test_store() {
            let (name, drop) = flwrs_core::postgres::test_schema(&store);
            cleanup = cleanup.and(drop);
            let db = flwrs_core::db::build_db_in_postgres(
                "cluster",
                &store,
                &name,
                crate::db::cluster_migrations().unwrap(),
                None,
            )
            .await
            .unwrap();
            out.push(("postgres", of(&db).unwrap()));
        }
        for (label, var) in [
            ("mysql", "FLWRS_TEST_MYSQL"),
            ("mariadb", "FLWRS_TEST_MARIADB"),
        ] {
            if let Some(store) = flwrs_core::mysql::test_store_from(var) {
                let (name, drop) = flwrs_core::mysql::test_database(&store);
                cleanup = cleanup.and(drop);
                let db = flwrs_core::db::build_db_in_mysql(
                    "cluster",
                    &store,
                    &name,
                    crate::db::cluster_migrations().unwrap(),
                    None,
                )
                .await
                .unwrap();
                out.push((label, of(&db).unwrap()));
            }
        }
        if out.is_empty() {
            eprintln!("skipped: none of FLWRS_TEST_POSTGRES / _MYSQL / _MARIADB is set");
        }
        Backbones { list: out, cleanup }
    }

    pub(crate) fn member(id: &str, incarnation: &str) -> Member {
        Member {
            id: id.into(),
            incarnation: incarnation.into(),
            addresses: json!({"internal": "127.0.0.1:1"}),
            labels: json!({"zone": "a"}),
            capabilities: json!({"os": "test"}),
        }
    }

    /// Polls `f` until it's true, within a few leases.
    async fn eventually<F, Fut>(what: &str, mut f: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + TTL * 10;
        while !f().await {
            assert!(tokio::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(TTL / 10).await;
        }
    }

    #[tokio::test]
    async fn membership() {
        for (label, b) in backbones().await {
            let v0 = b.version().await.unwrap();
            let Joined::Joined { version } = b.join(&member("a", "a1"), TTL).await.unwrap() else {
                panic!("{label}: first join");
            };
            assert!(version > v0, "{label}: a join is a change");
            // Another incarnation waits while a1 is alive.
            match b.join(&member("a", "a2"), TTL).await.unwrap() {
                Joined::Held { incarnation, .. } => assert_eq!(incarnation, "a1", "{label}"),
                other => panic!("{label}: {other:?}"),
            }
            assert!(b.heartbeat("a", "a1", TTL * 20).await.unwrap(), "{label}");
            assert!(
                !b.heartbeat("a", "a2", TTL * 20).await.unwrap(),
                "{label}: not a2's"
            );
            // Capabilities change: a change others notice; only a1's row.
            let before = b.version().await.unwrap();
            let caps = json!({"os": "test", "labels": {"gpu": "yes"}});
            let changed = b.set_capabilities("a", "a1", &caps).await.unwrap();
            assert!(changed.is_some_and(|v| v > before), "{label}");
            assert_eq!(
                b.set_capabilities("a", "a2", &json!({})).await.unwrap(),
                None,
                "{label}"
            );
            assert_eq!(
                b.members(TTL).await.unwrap()[0].capabilities,
                caps,
                "{label}"
            );
            let members = b.members(TTL).await.unwrap();
            assert_eq!(members.len(), 1, "{label}");
            assert!(members[0].alive, "{label}");
            assert_eq!(members[0].labels, json!({"zone": "a"}), "{label}");
            assert_eq!(members[0].state, "active", "{label}");
            // Draining and back; an unknown id is no change.
            let before = b.version().await.unwrap();
            let drained = b.set_draining("a", true).await.unwrap();
            assert!(drained.is_some_and(|v| v > before), "{label}");
            assert_eq!(
                b.members(TTL).await.unwrap()[0].state,
                "draining",
                "{label}"
            );
            assert!(
                b.heartbeat("a", "a1", TTL * 20).await.unwrap(),
                "{label}: still joined"
            );
            assert!(
                b.set_draining("a", false).await.unwrap().is_some(),
                "{label}"
            );
            assert_eq!(b.members(TTL).await.unwrap()[0].state, "active", "{label}");
            assert_eq!(
                b.set_draining("nobody", true).await.unwrap(),
                None,
                "{label}"
            );
            b.set_draining("a", true).await.unwrap();
            // a1 goes silent: a2 gets the id once its heartbeat is stale,
            // and a1's heartbeats then fail.
            eventually("a2 joins", || async {
                matches!(
                    b.join(&member("a", "a2"), TTL).await.unwrap(),
                    Joined::Joined { .. }
                )
            })
            .await;
            assert!(
                !b.heartbeat("a", "a1", TTL * 20).await.unwrap(),
                "{label}: replaced"
            );
            assert_eq!(
                b.members(TTL).await.unwrap()[0].state,
                "active",
                "{label}: rejoined"
            );
            // Leaving.
            let before = b.version().await.unwrap();
            assert!(b.leave("a", "a2").await.unwrap() > before, "{label}");
            let members = b.members(TTL).await.unwrap();
            assert_eq!(members[0].state, "left", "{label}");
            assert!(!members[0].alive, "{label}");
            assert!(
                !b.heartbeat("a", "a2", TTL * 20).await.unwrap(),
                "{label}: left"
            );
            assert_eq!(
                b.set_draining("a", true).await.unwrap(),
                None,
                "{label}: left"
            );
            // A left id is free at once.
            assert!(
                matches!(
                    b.join(&member("a", "a3"), TTL).await.unwrap(),
                    Joined::Joined { .. }
                ),
                "{label}"
            );
        }
    }

    /// Leases ride on their instance's heartbeat: kept while it beats,
    /// however many, free for others once it stops; a late heartbeat is
    /// refused (its leases may be others' by then).
    #[tokio::test]
    async fn leases_ride_on_the_heartbeat() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            // a's leases last 3 TTLs between beats.
            let beat = TTL * 3;
            b.join(&member("a", "a1"), beat).await.unwrap();
            b.join(&member("b", "b1"), long).await.unwrap();
            let g = b.acquire("r", "a", "a1", beat).await.unwrap().unwrap();
            for i in 0..50 {
                // Beating as it goes, as a running instance does: the
                // acquisitions may take a while on a busy machine.
                if i % 10 == 0 {
                    assert!(b.heartbeat("a", "a1", beat).await.unwrap(), "{label}");
                }
                b.acquire(&format!("m/{i}"), "a", "a1", beat)
                    .await
                    .unwrap()
                    .unwrap();
            }
            for _ in 0..4 {
                assert!(b.heartbeat("a", "a1", beat).await.unwrap(), "{label}");
                tokio::time::sleep(beat / 3).await;
                assert_eq!(
                    b.acquire("r", "b", "b1", long).await.unwrap(),
                    None,
                    "{label}: kept by the heartbeat"
                );
            }
            assert!(b.heartbeat("a", "a1", beat).await.unwrap(), "{label}");
            assert_eq!(b.holders("m/").await.unwrap().len(), 50, "{label}");
            let holder = b.holder("r").await.unwrap().unwrap();
            assert!(holder.expire_in_ms > 0, "{label}: {holder:?}");
            // a stops: b takes r at the next epoch.
            eventually("b takes r", || async {
                b.acquire("r", "b", "b1", long).await.unwrap().is_some()
            })
            .await;
            assert_eq!(
                b.holder("r").await.unwrap().unwrap().epoch,
                g.epoch + 1,
                "{label}"
            );
            assert!(b.holders("m/").await.unwrap().is_empty(), "{label}");
            // a's late heartbeat and acquisitions are refused.
            assert!(
                !b.heartbeat("a", "a1", beat).await.unwrap(),
                "{label}: lapsed"
            );
            assert_eq!(
                b.acquire("m/0", "a", "a1", beat).await.unwrap(),
                None,
                "{label}"
            );
            // b's leases outlive a's, beating or not, while its row lasts.
            assert!(b.heartbeat("b", "b1", long).await.unwrap(), "{label}");
        }
    }

    #[tokio::test]
    async fn leases_have_epochs() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            // Long enough for what a does until its heartbeat stops, on a
            // slow machine too.
            let short = TTL * 4;
            b.join(&member("a", "a1"), short).await.unwrap();
            b.join(&member("b", "b1"), long).await.unwrap();
            let g = b.acquire("r", "a", "a1", short).await.unwrap().unwrap();
            assert_eq!(g.epoch, 1, "{label}");
            assert!(g.version.is_some(), "{label}: a new owner is a change");
            assert_eq!(
                b.acquire("r", "b", "b1", long).await.unwrap(),
                None,
                "{label}"
            );
            let again = b.acquire("r", "a", "a1", short).await.unwrap().unwrap();
            assert_eq!((again.epoch, again.version), (1, None), "{label}: kept");
            let holder = b.holder("r").await.unwrap().unwrap();
            assert_eq!((holder.owner.as_str(), holder.epoch), ("a", 1), "{label}");
            // a's heartbeat stops: b takes it after expiry, with a new epoch,
            // and a can't release it any more.
            eventually("b takes r", || async {
                b.acquire("r", "b", "b1", long).await.unwrap().is_some()
            })
            .await;
            assert_eq!(b.holder("r").await.unwrap().unwrap().epoch, 2, "{label}");
            // Release frees it at once.
            assert_eq!(b.release("r", "a", "a1", 1).await.unwrap(), None, "{label}");
            assert!(
                b.release("r", "b", "b1", 2).await.unwrap().is_some(),
                "{label}"
            );
            assert_eq!(b.holder("r").await.unwrap(), None, "{label}");
            // a joins again (a1's heartbeat is older than TTL).
            assert!(matches!(
                b.join(&member("a", "a2"), TTL).await.unwrap(),
                Joined::Joined { .. }
            ));
            assert!(b.heartbeat("a", "a2", long).await.unwrap(), "{label}");
            let g = b.acquire("r", "a", "a2", long).await.unwrap().unwrap();
            assert_eq!(g.epoch, 3, "{label}");
            // Leaving frees every lease of the incarnation.
            b.leave("a", "a2").await.unwrap();
            assert_eq!(b.holder("r").await.unwrap(), None, "{label}");
            assert_eq!(
                b.acquire("r", "a", "a2", long).await.unwrap(),
                None,
                "{label}: a left instance can't take leases"
            );
            // A freed lease keeps its epoch.
            assert_eq!(b.last_epoch("r").await.unwrap(), Some(3), "{label}");
            assert_eq!(b.last_epoch("never").await.unwrap(), None, "{label}");
        }
    }

    /// A lease handed over is the other's at once, and nobody can take it in
    /// between.
    #[tokio::test]
    async fn leases_are_handed_over() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            for id in ["a", "b", "c"] {
                b.join(&member(id, &format!("{id}1")), long).await.unwrap();
            }
            b.acquire("r", "a", "a1", long).await.unwrap().unwrap();
            // Only by its holder, at its epoch, to a live, active instance.
            for (id, inc, epoch, to) in [
                ("b", "b1", 1, "c"),
                ("a", "a0", 1, "b"),
                ("a", "a1", 2, "b"),
                ("a", "a1", 1, "nobody"),
            ] {
                let given = b.hand_over("r", id, inc, epoch, to).await.unwrap();
                assert_eq!(given, None, "{label}: {id}/{inc}@{epoch} to {to}");
            }
            b.set_draining("c", true).await.unwrap();
            let given = b.hand_over("r", "a", "a1", 1, "c").await.unwrap();
            assert_eq!(given, None, "{label}: draining");
            let given = b.hand_over("r", "a", "a1", 1, "b").await.unwrap();
            assert!(given.is_some(), "{label}");
            let holder = b.holder("r").await.unwrap().unwrap();
            let holds = (
                holder.owner.as_str(),
                holder.incarnation.as_str(),
                holder.epoch,
            );
            assert_eq!(holds, ("b", "b1", 2), "{label}");
            assert_eq!(
                b.acquire("r", "a", "a1", long).await.unwrap(),
                None,
                "{label}"
            );
            let got = b.acquire("r", "b", "b1", long).await.unwrap().unwrap();
            assert_eq!((got.epoch, got.version), (2, None), "{label}");
        }
    }

    /// Only expired leases of gone resources are pruned.
    #[tokio::test]
    async fn leases_of_gone_resources_are_pruned() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            b.join(&member("a", "a1"), long).await.unwrap();
            for r in ["p/gone", "p/kept", "p/held", "q/other"] {
                b.acquire(r, "a", "a1", long).await.unwrap().unwrap();
            }
            for r in ["p/gone", "p/kept", "q/other"] {
                b.release(r, "a", "a1", 1).await.unwrap().unwrap();
            }
            let keep = std::collections::HashSet::from(["p/kept".to_string()]);
            assert_eq!(
                b.prune_leases("p/", &keep, long).await.unwrap(),
                0,
                "{label}: not expired long enough"
            );
            eventually("p/gone pruned", || async {
                b.prune_leases("p/", &keep, Duration::ZERO).await.unwrap() == 1
            })
            .await;
            assert_eq!(b.last_epoch("p/gone").await.unwrap(), None, "{label}");
            for r in ["p/kept", "p/held", "q/other"] {
                assert_eq!(b.last_epoch(r).await.unwrap(), Some(1), "{label}: {r}");
            }
        }
    }

    fn slots(from: u32, to: u32) -> SlotRange {
        SlotRange::new(from, to).unwrap()
    }

    fn lease_row(range: &str, owner: Option<(&str, &str)>, epoch: i64, live: bool) -> SlotLeaseRow {
        SlotLeaseRow {
            resource: format!("scene/s/{range}"),
            owner: owner.map(|o| o.0.to_string()),
            incarnation: owner.map(|o| o.1.to_string()),
            epoch,
            live,
        }
    }

    /// The rule `acquire_slots` follows, without a database.
    #[test]
    fn slot_lease_plans() {
        let a = Some(("a", "a1"));
        let b = Some(("b", "b1"));
        // Nothing there: a fresh range at epoch 1.
        assert_eq!(
            plan_slots("s", &[], slots(0, 4), "a", "a1", 0),
            SlotsPlan::Take {
                copies: vec![],
                deletes: vec![],
                epoch: 1,
                fresh: true
            }
        );
        // Held by another, live: refused; expired: taken above its epoch,
        // what's left of it kept as it was.
        let theirs = [lease_row("0-8", b, 5, true)];
        assert_eq!(
            plan_slots("s", &theirs, slots(4, 8), "a", "a1", 0),
            SlotsPlan::Refused
        );
        let expired = [lease_row("0-8", b, 5, false)];
        assert_eq!(
            plan_slots("s", &expired, slots(4, 8), "a", "a1", 0),
            SlotsPlan::Take {
                copies: vec![("scene/s/0-8".into(), "scene/s/0-4".into())],
                deletes: vec!["scene/s/0-8".into()],
                epoch: 6,
                fresh: true
            }
        );
        // Its own exact range: renewed. Part of its own: it goes on at the
        // same epoch, the rest split off.
        let own = [lease_row("0-8", a, 3, true)];
        assert_eq!(
            plan_slots("s", &own, slots(0, 8), "a", "a1", 0),
            SlotsPlan::Renew
        );
        assert_eq!(
            plan_slots("s", &own, slots(2, 4), "a", "a1", 0),
            SlotsPlan::Take {
                copies: vec![
                    ("scene/s/0-8".into(), "scene/s/0-2".into()),
                    ("scene/s/0-8".into(), "scene/s/4-8".into())
                ],
                deletes: vec!["scene/s/0-8".into()],
                epoch: 3,
                fresh: false
            }
        );
        // Another incarnation of the same instance doesn't count as its own.
        assert_eq!(
            plan_slots("s", &own, slots(0, 8), "a", "a2", 0),
            SlotsPlan::Refused
        );
        // Its own and free slots together: above both.
        let mixed = [
            lease_row("0-4", a, 3, true),
            lease_row("4-8", None, 7, false),
        ];
        assert_eq!(
            plan_slots("s", &mixed, slots(0, 8), "a", "a1", 0),
            SlotsPlan::Take {
                copies: vec![],
                deletes: vec!["scene/s/0-4".into(), "scene/s/4-8".into()],
                epoch: 8,
                fresh: true
            }
        );
        // Other scenes' rows and the lock row aren't looked at.
        let other = [
            SlotLeaseRow {
                resource: "scene/t/0-8".into(),
                ..lease_row("0-8", b, 9, true)
            },
            SlotLeaseRow {
                resource: "scene/s".into(),
                ..lease_row("0-8", None, 0, false)
            },
        ];
        assert!(matches!(
            plan_slots("s", &other, slots(0, 8), "a", "a1", 0),
            SlotsPlan::Take { epoch: 1, .. }
        ));
        // Its nodes' own leases don't overlap its slots, but it goes on
        // above their epochs (it was cool before).
        let nodes = [SlotLeaseRow {
            resource: "scene/s/n1/0-1".into(),
            ..lease_row("0-1", b, 9, true)
        }];
        assert!(matches!(
            plan_slots("s", &nodes, slots(0, 8), "a", "a1", 0),
            SlotsPlan::Take { epoch: 10, .. }
        ));
        // Still held from before they were taken: taken anew above them.
        let both = [lease_row("0-8", a, 4, true), nodes[0].clone()];
        assert!(matches!(
            plan_slots("s", &both, slots(0, 8), "a", "a1", 0),
            SlotsPlan::Take {
                epoch: 10,
                fresh: true,
                ..
            }
        ));
        // A node's likewise above its scene's; not one taken since.
        let own = [lease_row("0-8", a, 4, true)];
        assert!(matches!(
            plan_slots("s", &own, slots(0, 8), "a", "a1", 5),
            SlotsPlan::Take {
                epoch: 6,
                fresh: true,
                ..
            }
        ));
        assert_eq!(
            plan_slots("s", &own, slots(0, 8), "a", "a1", 3),
            SlotsPlan::Renew
        );
        let rows = [
            ("scene/s/0-1".to_string(), 3),
            ("scene/s/n/0-1".to_string(), 9),
        ];
        assert_eq!(floor_of("s", &rows), 3);
        assert!(kept(
            "scene/s/0-1",
            "scene/",
            &["scene/s".to_string()].into()
        ));
        assert!(!kept(
            "scene/t/0-1",
            "scene/",
            &["scene/s".to_string()].into()
        ));
        assert_eq!(lease_slots("scene/s/0-1"), Some(("s", slots(0, 1))));
        assert_eq!(lease_slots("scene/s"), None);
    }

    /// Slot leases on each database: taken, split as their holder goes on
    /// with part of them, refused while another holds overlapping slots,
    /// taken over above every epoch those slots had once released; the slot
    /// map stored with the assignment.
    #[tokio::test]
    async fn slot_leases_split_and_move() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            for (id, inc) in [("a", "a1"), ("b", "b1")] {
                b.join(&member(id, inc), long).await.unwrap();
            }
            let g = b
                .acquire_slots("s", slots(0, 8), "a", "a1", long)
                .await
                .unwrap()
                .unwrap();
            assert!(g.version.is_some(), "{label}: a change");
            // b can't take any of them.
            assert_eq!(
                b.acquire_slots("s", slots(6, 10), "b", "b1", long)
                    .await
                    .unwrap(),
                None,
                "{label}"
            );
            // a goes on with 0-4, same epoch, no change; 4-8 still its own.
            let kept = b
                .acquire_slots("s", slots(0, 4), "a", "a1", long)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((kept.epoch, kept.version), (g.epoch, None), "{label}");
            let held: Vec<(String, String)> = b
                .holders("scene/s/")
                .await
                .unwrap()
                .into_iter()
                .map(|(r, h)| (r, h.owner))
                .collect();
            assert_eq!(
                held,
                [
                    ("scene/s/0-4".to_string(), "a".to_string()),
                    ("scene/s/4-8".to_string(), "a".to_string())
                ],
                "{label}"
            );
            assert_eq!(
                b.slot_holder("s", 5).await.unwrap().map(|h| h.owner),
                Some("a".into()),
                "{label}"
            );
            // Released, 4-8 goes to b above its epoch.
            b.release("scene/s/4-8", "a", "a1", g.epoch)
                .await
                .unwrap()
                .unwrap();
            let gb = b
                .acquire_slots("s", slots(4, 8), "b", "b1", long)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(gb.epoch, g.epoch + 1, "{label}");
            assert_eq!(
                b.last_epoch_under("scene/s/").await.unwrap(),
                Some(g.epoch + 1),
                "{label}"
            );
            assert_eq!(b.last_epoch_under("scene/none/").await.unwrap(), None);
            // A node's own lease goes above its scene's epochs, and isn't
            // taken for one of the scene's slots.
            let top = b.last_epoch_under("scene/s/").await.unwrap().unwrap();
            let node = b
                .acquire_slots("s/n1", slots(0, 1), "b", "b1", long)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(node.epoch, top + 1, "{label}");
            let holder = b.slot_holder("s/n1", 0).await.unwrap().map(|h| h.owner);
            assert_eq!(holder, Some("b".into()), "{label}");
            let holder = b.slot_holder("s", 0).await.unwrap().map(|h| h.owner);
            assert_ne!(holder, Some("b".into()), "{label}");
            // The slot map goes with the assignment.
            let ga = b
                .acquire("cluster/assigner", "a", "a1", long)
                .await
                .unwrap()
                .unwrap();
            let hosts = vec![
                crate::modules::slots::HostSlots {
                    instance_id: "a".into(),
                    slots: vec![slots(0, 4)],
                },
                crate::modules::slots::HostSlots {
                    instance_id: "b".into(),
                    slots: vec![slots(4, 8)],
                },
            ];
            let set = [Assignment {
                scene_id: "s".into(),
                instance_id: Some("a".into()),
                hosts: hosts.clone(),
                ..Default::default()
            }];
            b.assign("cluster/assigner", "a", "a1", ga.epoch, &set, &[])
                .await
                .unwrap()
                .unwrap();
            let rows = b.assignments().await.unwrap();
            assert_eq!(rows[0].hosts, hosts, "{label}");
            assert_eq!(rows[0].slots_of("b"), [slots(4, 8)], "{label}");
            assert!(rows[0].slots_of("c").is_empty(), "{label}");
        }
    }

    /// Assignments are written only by the assigner lease's holder, at its
    /// current epoch; a row's time stays while its instance does.
    #[tokio::test]
    async fn assignments_are_fenced_by_the_assigner_lease() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            for (id, inc) in [("a", "a1"), ("b", "b1")] {
                b.join(&member(id, inc), long).await.unwrap();
            }
            let row = |scene: &str, to: Option<&str>, problem: Option<&str>| Assignment {
                scene_id: scene.into(),
                instance_id: to.map(str::to_string),
                problem: problem.map(str::to_string),
                assign_time: None,
                ..Default::default()
            };
            let set = [row("s1", Some("a"), None), row("s2", None, Some("nowhere"))];
            // Without the lease: refused.
            assert_eq!(
                b.assign("cluster/assigner", "a", "a1", 1, &set, &[])
                    .await
                    .unwrap(),
                None,
                "{label}"
            );
            let g = b
                .acquire("cluster/assigner", "a", "a1", long)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                b.assign("cluster/assigner", "a", "a1", g.epoch + 1, &set, &[])
                    .await
                    .unwrap(),
                None,
                "{label}: a stale or wrong epoch"
            );
            assert_eq!(
                b.assign("cluster/assigner", "b", "b1", g.epoch, &set, &[])
                    .await
                    .unwrap(),
                None,
                "{label}: not b's"
            );
            let before = b.version().await.unwrap();
            let v = b
                .assign("cluster/assigner", "a", "a1", g.epoch, &set, &[])
                .await
                .unwrap();
            assert!(v.is_some_and(|v| v > before), "{label}: a change");
            let rows = b.assignments().await.unwrap();
            let ids: Vec<_> = rows
                .iter()
                .map(|r| {
                    (
                        r.scene_id.as_str(),
                        r.instance_id.as_deref(),
                        r.problem.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                ids,
                [("s1", Some("a"), None), ("s2", None, Some("nowhere"))],
                "{label}"
            );
            let time = rows[0].assign_time.clone();
            assert!(time.is_some(), "{label}");
            // Same instance, new problem text: the time stays; a move, a new one.
            tokio::time::sleep(Duration::from_millis(20)).await;
            b.assign(
                "cluster/assigner",
                "a",
                "a1",
                g.epoch,
                &[row("s1", Some("a"), Some("x"))],
                &[],
            )
            .await
            .unwrap();
            assert_eq!(
                b.assignments().await.unwrap()[0].assign_time,
                time,
                "{label}"
            );
            // Same instance, another slot map (slots moving): a new time.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let r = |a, b| crate::modules::slots::SlotRange::new(a, b).unwrap();
            b.assign(
                "cluster/assigner",
                "a",
                "a1",
                g.epoch,
                &[Assignment {
                    hosts: vec![
                        crate::modules::slots::HostSlots {
                            instance_id: "a".into(),
                            slots: vec![r(0, 1)],
                        },
                        crate::modules::slots::HostSlots {
                            instance_id: "b".into(),
                            slots: vec![r(1, 2)],
                        },
                    ],
                    ..row("s1", Some("a"), Some("x"))
                }],
                &[],
            )
            .await
            .unwrap();
            assert_ne!(
                b.assignments().await.unwrap()[0].assign_time,
                time,
                "{label}: slots moved"
            );
            b.assign(
                "cluster/assigner",
                "a",
                "a1",
                g.epoch,
                &[Assignment {
                    cause: Some("rebalance".into()),
                    abandonable: true,
                    ..row("s1", Some("b"), None)
                }],
                &["s2".into()],
            )
            .await
            .unwrap();
            let rows = b.assignments().await.unwrap();
            assert_eq!(rows.len(), 1, "{label}: s2 removed");
            assert_eq!(rows[0].instance_id.as_deref(), Some("b"), "{label}");
            assert_ne!(rows[0].assign_time, time, "{label}: moved");
            assert_eq!(
                (rows[0].cause.as_deref(), rows[0].abandonable),
                (Some("rebalance"), true),
                "{label}"
            );
            assert!(
                rows[0].age_ms.is_some_and(|a| (0..60_000).contains(&a)),
                "{label}: {rows:?}"
            );
            // Holders by prefix.
            b.acquire("scene/s1/0-1", "b", "b1", long)
                .await
                .unwrap()
                .unwrap();
            b.acquire("scenes-not", "b", "b1", long)
                .await
                .unwrap()
                .unwrap();
            let held = b.holders("scene/").await.unwrap();
            assert_eq!(held.len(), 1, "{label}: {held:?}");
            assert_eq!(
                (held[0].0.as_str(), held[0].1.owner.as_str()),
                ("scene/s1/0-1", "b"),
                "{label}"
            );
        }
    }

    /// A move given up: only by the scene lease's holder at its epoch,
    /// counted as a change, listed, cleared. The rebalancer's state: one
    /// row, replaced, no change.
    #[tokio::test]
    async fn abandons_and_the_rebalance_state() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            b.join(&member("a", "a1"), long).await.unwrap();
            let g = b
                .acquire("scene/s1/0-1", "a", "a1", long)
                .await
                .unwrap()
                .unwrap();
            assert!(
                !b.abandon_move("s1", "a", "a1", g.epoch + 1).await.unwrap(),
                "{label}: another epoch"
            );
            assert!(
                !b.abandon_move("s2", "a", "a1", g.epoch).await.unwrap(),
                "{label}: no lease"
            );
            assert!(b.move_abandons().await.unwrap().is_empty(), "{label}");
            let before = b.version().await.unwrap();
            assert!(
                b.abandon_move("s1", "a", "a1", g.epoch).await.unwrap(),
                "{label}"
            );
            assert!(b.version().await.unwrap() > before, "{label}: a change");
            let rows = b.move_abandons().await.unwrap();
            assert_eq!(rows.len(), 1, "{label}");
            assert_eq!(
                (
                    rows[0].scene_id.as_str(),
                    rows[0].instance_id.as_str(),
                    rows[0].epoch
                ),
                ("s1", "a", g.epoch),
                "{label}"
            );
            assert!((0..60_000).contains(&rows[0].age_ms), "{label}");
            b.clear_abandons(&["s1".into()]).await.unwrap();
            b.clear_abandons(&[]).await.unwrap();
            assert!(b.move_abandons().await.unwrap().is_empty(), "{label}");

            assert_eq!(b.rebalance_state().await.unwrap(), None, "{label}");
            let version = b.version().await.unwrap();
            b.put_rebalance(&serde_json::json!({"n": 1})).await.unwrap();
            b.put_rebalance(&serde_json::json!({"n": 2})).await.unwrap();
            let (state, age) = b.rebalance_state().await.unwrap().unwrap();
            assert_eq!(state["n"], 2, "{label}");
            assert!((0..60_000).contains(&age), "{label}");
            assert_eq!(b.version().await.unwrap(), version, "{label}: no change");
        }
    }

    /// Operators' orders: one per scene, the latest, cleared by order id
    /// (a newer one stays); the pin goes with the order. Rebalancing
    /// passes likewise.
    #[tokio::test]
    async fn orders_and_pins() {
        for (label, b) in backbones().await {
            let order = |id: &str, scene: &str, to: &str| MoveOrder {
                order_id: id.into(),
                scene_id: scene.into(),
                target: json!({"instance": to}),
            };
            let before = b.version().await.unwrap();
            let v = b
                .order_move(&order("o1", "s1", "a"), Pinning::Pinned)
                .await
                .unwrap();
            assert!(v > before, "{label}: a change");
            b.order_move(&order("o2", "s2", "a"), Pinning::None)
                .await
                .unwrap();
            let pin = |scene: &str, to: &str| PinRow {
                scene_id: scene.into(),
                target: json!({"instance": to}),
                hold: false,
            };
            assert_eq!(b.pins().await.unwrap(), [pin("s1", "a")], "{label}");
            // Replaced, pin too; clearing the old order leaves the new one.
            b.order_move(&order("o3", "s1", "b"), Pinning::Held)
                .await
                .unwrap();
            b.clear_orders(&["o1".into(), "o2".into()]).await.unwrap();
            b.clear_orders(&[]).await.unwrap();
            assert_eq!(
                b.move_orders().await.unwrap(),
                [order("o3", "s1", "b")],
                "{label}"
            );
            let held = PinRow {
                hold: true,
                ..pin("s1", "b")
            };
            assert_eq!(b.pins().await.unwrap(), [held], "{label}");
            // A move without a pin drops the pin.
            b.order_move(&order("o4", "s1", "a"), Pinning::None)
                .await
                .unwrap();
            assert!(b.pins().await.unwrap().is_empty(), "{label}");
            assert_eq!(b.unpin("s1").await.unwrap(), None, "{label}");
            b.order_move(&order("o5", "s1", "a"), Pinning::Pinned)
                .await
                .unwrap();
            b.order_move(&order("o6", "s2", "a"), Pinning::Pinned)
                .await
                .unwrap();
            assert!(b.unpin("s1").await.unwrap().is_some(), "{label}");
            // Gone scenes' pins go, once old enough.
            let none = std::collections::HashSet::new();
            let kept = ["s2".to_string()].into();
            assert_eq!(b.prune_pins(&none, TTL * 100).await.unwrap(), 0, "{label}");
            assert_eq!(b.prune_pins(&kept, Duration::ZERO).await.unwrap(), 0);
            assert_eq!(b.prune_pins(&none, Duration::ZERO).await.unwrap(), 1);
            assert!(b.pins().await.unwrap().is_empty(), "{label}");

            assert_eq!(b.rebalance_order().await.unwrap(), None, "{label}");
            let before = b.version().await.unwrap();
            assert!(b.order_rebalance("r1").await.unwrap() > before, "{label}");
            b.order_rebalance("r2").await.unwrap();
            b.clear_rebalance_order("r1").await.unwrap();
            assert_eq!(
                b.rebalance_order().await.unwrap().as_deref(),
                Some("r2"),
                "{label}"
            );
            b.clear_rebalance_order("r2").await.unwrap();
            assert_eq!(b.rebalance_order().await.unwrap(), None, "{label}");

            // Taints set at run time: a change; cleared, gone.
            assert!(b.taints().await.unwrap().is_empty(), "{label}");
            let taints = json!([{"key": "gpu", "effect": "no_schedule"}]);
            let before = b.version().await.unwrap();
            assert!(b.set_taints("a", Some(&taints)).await.unwrap() > before);
            b.set_taints("b", Some(&json!([]))).await.unwrap();
            b.set_taints("a", Some(&taints)).await.unwrap();
            let rows = b.taints().await.unwrap();
            assert_eq!(
                rows,
                [
                    TaintRow {
                        instance_id: "a".into(),
                        taints: taints.clone()
                    },
                    TaintRow {
                        instance_id: "b".into(),
                        taints: json!([])
                    }
                ],
                "{label}"
            );
            b.set_taints("a", None).await.unwrap();
            b.set_taints("b", None).await.unwrap();
            assert!(b.taints().await.unwrap().is_empty(), "{label}");
        }
    }

    /// Scenes' loads: one row each, replaced by the next write, no change
    /// counted; pruned by age.
    #[tokio::test]
    async fn scene_loads_are_kept_and_pruned() {
        for (label, b) in backbones().await {
            let version = b.version().await.unwrap();
            let load = |n: i64| serde_json::json!({"nodes": n, "events_per_second": 1.5});
            b.put_loads(&[]).await.unwrap();
            b.put_loads(&[("s1".into(), load(1)), ("s2".into(), load(2))])
                .await
                .unwrap();
            b.put_loads(&[("s1".into(), load(3))]).await.unwrap();
            assert_eq!(b.version().await.unwrap(), version, "{label}: no change");
            let rows = b.scene_loads().await.unwrap();
            let got: Vec<(&str, i64)> = rows
                .iter()
                .map(|r| (r.scene_id.as_str(), r.figures["nodes"].as_i64().unwrap()))
                .collect();
            assert_eq!(got, [("s1", 3), ("s2", 2)], "{label}");
            assert_eq!(rows[0].figures["events_per_second"], 1.5, "{label}");
            assert!(
                rows.iter().all(|r| (0..60_000).contains(&r.age_ms)),
                "{label}: {rows:?}"
            );
            // A thousand at once (MySQL's statements are cut in parts).
            let many: Vec<(String, serde_json::Value)> =
                (0..1_000).map(|i| (format!("m{i:04}"), load(i))).collect();
            b.put_loads(&many).await.unwrap();
            assert_eq!(b.scene_loads().await.unwrap().len(), 1_002, "{label}");
            assert_eq!(b.prune_loads(TTL * 100).await.unwrap(), 0, "{label}");
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(
                b.prune_loads(Duration::from_millis(1)).await.unwrap(),
                1_002,
                "{label}"
            );
            assert!(b.scene_loads().await.unwrap().is_empty(), "{label}");
        }
    }

    /// Status reports: one per instance, replaced by the next, kept apart
    /// from the change counter, gone when the instance leaves.
    #[tokio::test]
    async fn status_reports_are_one_per_instance() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            for (id, inc) in [("a", "a1"), ("b", "b1")] {
                b.join(&member(id, inc), long).await.unwrap();
            }
            let version = b.version().await.unwrap();
            let whole = SceneReports {
                whole: true,
                ..Default::default()
            };
            for (id, inc, n) in [("a", "a1", 1), ("b", "b1", 2), ("a", "a1", 3)] {
                let report = serde_json::json!({"n": n});
                assert!(b.report_status(id, inc, &report, &whole).await.unwrap());
            }
            assert_eq!(b.version().await.unwrap(), version, "{label}: no change");
            let reports = b.status_reports().await.unwrap();
            let got: Vec<(&str, &str, i64)> = reports
                .iter()
                .map(|r| {
                    (
                        r.instance_id.as_str(),
                        r.incarnation.as_str(),
                        r.report["n"].as_i64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(got, [("a", "a1", 3), ("b", "b1", 2)], "{label}");
            // The same report has the same time however late it's read.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let again = b.status_reports().await.unwrap();
            assert_eq!(again[0].time_ms, reports[0].time_ms, "{label}");
            let off = chrono::Utc::now().timestamp_millis() - again[0].time_ms;
            assert!(off.abs() < 600_000, "{label}: Unix ms ({off} ms off)");
            assert!(
                reports.iter().all(|r| (0..60_000).contains(&r.age_ms)),
                "{label}: {reports:?}"
            );
            b.leave("a", "a1").await.unwrap();
            let left: Vec<String> = b
                .status_reports()
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.instance_id)
                .collect();
            assert_eq!(left, ["b"], "{label}");
        }
    }

    /// A report's scenes: only what's named is written, the rest stays;
    /// another incarnation's are never added to.
    #[tokio::test]
    async fn status_reports_keep_scenes_that_did_not_change() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            b.join(&member("a", "a1"), long).await.unwrap();
            b.join(&member("b", "b1"), long).await.unwrap();
            let some = |whole: bool, set: &[(&str, i64)], remove: &[&str]| SceneReports {
                whole,
                set: set
                    .iter()
                    .map(|(id, n)| {
                        (
                            id.to_string(),
                            serde_json::json!({"scene_id": id, "emitted": n}),
                        )
                    })
                    .collect(),
                remove: remove.iter().map(|id| id.to_string()).collect(),
            };
            let scenes = async || -> Vec<(String, String, i64)> {
                let reports = b.status_reports().await.unwrap();
                reports
                    .iter()
                    .flat_map(|r| {
                        let scenes = r.report["scenes"].as_array().cloned().unwrap_or_default();
                        scenes.into_iter().map(|s| {
                            (
                                r.instance_id.clone(),
                                s["scene_id"].as_str().unwrap().to_string(),
                                s["emitted"].as_i64().unwrap(),
                            )
                        })
                    })
                    .collect()
            };
            let is = |got: Vec<(String, String, i64)>, want: &[(&str, &str, i64)]| {
                let got: Vec<_> = got
                    .iter()
                    .map(|(i, s, n)| (i.as_str(), s.as_str(), *n))
                    .collect();
                assert_eq!(got, want, "{label}");
            };
            let r = serde_json::json!({});
            // Nothing of it stored: a partial report isn't taken.
            let partial = some(false, &[("s1", 1)], &[]);
            assert!(!b.report_status("a", "a1", &r, &partial).await.unwrap());
            is(scenes().await, &[]);
            let first = some(true, &[("s1", 1), ("s2", 1), ("s3", 1)], &[]);
            assert!(b.report_status("a", "a1", &r, &first).await.unwrap());
            let other = some(true, &[("s1", 7)], &[]);
            assert!(b.report_status("b", "b1", &r, &other).await.unwrap());
            // One changed, one gone, one new.
            let next = some(false, &[("s2", 2), ("s4", 1)], &["s3"]);
            assert!(b.report_status("a", "a1", &r, &next).await.unwrap());
            is(
                scenes().await,
                &[
                    ("a", "s1", 1),
                    ("a", "s2", 2),
                    ("a", "s4", 1),
                    ("b", "s1", 7),
                ],
            );
            // Another incarnation: refused until it reports whole.
            assert!(!b.report_status("a", "a2", &r, &next).await.unwrap());
            let whole = some(true, &[("s2", 5)], &[]);
            assert!(b.report_status("a", "a2", &r, &whole).await.unwrap());
            is(scenes().await, &[("a", "s2", 5), ("b", "s1", 7)]);
            // Leaving takes its scenes along.
            b.leave("b", "b1").await.unwrap();
            is(scenes().await, &[("a", "s2", 5)]);
            b.prune(std::time::Duration::ZERO).await.unwrap();
            is(scenes().await, &[]);
            let again = some(true, &[], &[]);
            assert!(b.report_status("a", "a2", &r, &again).await.unwrap());
            is(scenes().await, &[]);
        }
    }

    /// The change log: each counted change logs its rows at its version,
    /// read in order; members and assignments read by id; pruning keeps the
    /// newest version, and a reader older than what's kept sees a gap.
    #[tokio::test]
    async fn changes_are_logged_and_read_by_version() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            let start = b.version().await.unwrap();
            b.join(&member("a", "a1"), long).await.unwrap();
            b.join(&member("b", "b1"), long).await.unwrap();
            let noted = b
                .note(&[(topic::MEMBER, Some("a")), (topic::ORDER, None)])
                .await
                .unwrap();
            let tail = b.changes_since(start, 100).await.unwrap();
            assert!(!tail.has_gap(start), "{label}");
            assert_eq!(tail.version, noted, "{label}");
            let rows: Vec<(String, Option<String>)> = tail
                .rows
                .iter()
                .map(|r| (r.topic.clone(), r.item.clone()))
                .collect();
            assert!(
                rows.ends_with(&[("member".into(), Some("a".into())), ("order".into(), None)]),
                "{label}: {rows:?}"
            );
            assert!(
                tail.rows.windows(2).all(|w| w[0].version <= w[1].version),
                "{label}: in order"
            );
            // Every version from the start has a row: no holes.
            let versions: std::collections::BTreeSet<i64> =
                tail.rows.iter().map(|r| r.version).collect();
            assert_eq!(versions, ((start + 1)..=noted).collect(), "{label}");
            // A limit reads that many versions.
            let first = b.changes_since(start, 1).await.unwrap();
            assert!(first.rows.iter().all(|r| r.version == start + 1), "{label}");
            // By id.
            let some = b
                .members_of(&["b".into(), "nobody".into()], long)
                .await
                .unwrap();
            assert_eq!(
                some.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
                ["b"],
                "{label}"
            );
            assert!(b.members_of(&[], long).await.unwrap().is_empty(), "{label}");
            assert!(
                b.assignments_of(&["s1".into()]).await.unwrap().is_empty(),
                "{label}"
            );
            // Pruning everything older than now keeps the newest version.
            let pruned = b.prune_changes(Duration::ZERO).await.unwrap();
            assert!(pruned > 0, "{label}");
            let after = b.changes_since(start, 100).await.unwrap();
            assert!(
                after.has_gap(start),
                "{label}: an old reader reads everything"
            );
            assert_eq!(after.floor, Some(noted), "{label}");
            assert!(!after.has_gap(noted - 1), "{label}");
            assert!(
                !b.changes_since(noted, 100).await.unwrap().has_gap(noted),
                "{label}"
            );
        }
    }

    /// Locations: all or none, refused when another scene's overlaps,
    /// counted only while their scene's lease is held at their epoch.
    #[tokio::test]
    async fn locations_follow_their_scene_lease() {
        for (label, b) in backbones().await {
            let long = TTL * 20;
            for (id, inc) in [("a", "a1"), ("b", "b1")] {
                b.join(&member(id, inc), long).await.unwrap();
            }
            let ga = b
                .acquire("scene/s1/0-1", "a", "a1", long)
                .await
                .unwrap()
                .unwrap();
            let gb = b
                .acquire("scene/s2/0-1", "b", "b1", long)
                .await
                .unwrap()
                .unwrap();
            let ha = LocationHolder {
                scene_id: "s1",
                instance_id: "a",
                incarnation: "a1",
                epoch: ga.epoch,
            };
            let hb = LocationHolder {
                scene_id: "s2",
                instance_id: "b",
                incarnation: "b1",
                epoch: gb.epoch,
            };
            let w = |n: &str, l: &str| (n.to_string(), l.to_string());
            let stale = LocationHolder {
                epoch: ga.epoch + 1,
                ..ha
            };
            assert!(
                matches!(
                    b.reserve_locations(&stale, &[w("n1", "s3://b/in")], Some(&[]))
                        .await,
                    Err(StoreError::Fenced(_))
                ),
                "{label}: not the holder"
            );
            b.reserve_locations(&ha, &[w("n1", "s3://b/in")], Some(&[]))
                .await
                .unwrap()
                .unwrap();
            let refused = b
                .reserve_locations(
                    &hb,
                    &[w("m", "s3://b/in/x"), w("m", "s3://b/out")],
                    Some(&[]),
                )
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(refused.len(), 1, "{label}: {refused:?}");
            assert_eq!(
                (
                    refused[0].location.as_str(),
                    refused[0].held.scene_id.as_str()
                ),
                ("s3://b/in/x", "s1"),
                "{label}"
            );
            // Nothing of the refused call taken; asked for at run time instead.
            b.reserve_locations(&hb, &[w("m", "s3://b/out")], None)
                .await
                .unwrap()
                .unwrap();
            b.reserve_locations(&hb, &[w("m", "s3://b/out")], None)
                .await
                .unwrap()
                .unwrap();
            // A scene never clashes with itself.
            b.reserve_locations(&ha, &[w("n2", "s3://b/in/y")], None)
                .await
                .unwrap()
                .unwrap();
            let rows = |rows: Vec<LocationRow>| {
                rows.into_iter()
                    .map(|r| {
                        format!(
                            "{}/{} {} {}",
                            r.scene_id, r.node_id, r.location, r.requested
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                rows(b.locations().await.unwrap()),
                [
                    "s1/n1 s3://b/in false",
                    "s1/n2 s3://b/in/y true",
                    "s2/m s3://b/out true"
                ],
                "{label}"
            );
            // A reload keeping only n1: n2's request goes with it.
            b.reserve_locations(&ha, &[w("n1", "s3://b/in")], Some(&["n1".into()]))
                .await
                .unwrap()
                .unwrap();
            b.release_locations("s2", "b", Some("m"), &["s3://b/out".into()])
                .await
                .unwrap();
            assert_eq!(
                rows(b.locations().await.unwrap()),
                ["s1/n1 s3://b/in false"],
                "{label}"
            );
            // s1's lease goes: its rows don't count, and s2 may take them.
            b.release("scene/s1/0-1", "a", "a1", ga.epoch)
                .await
                .unwrap();
            assert!(b.locations().await.unwrap().is_empty(), "{label}");
            b.reserve_locations(&hb, &[w("m", "s3://b/in/x")], Some(&[]))
                .await
                .unwrap()
                .unwrap();
            b.release_locations("s2", "b", None, &[]).await.unwrap();
            assert!(b.locations().await.unwrap().is_empty(), "{label}");
        }
    }

    /// A replaced incarnation's leases go with it.
    #[tokio::test]
    async fn a_replaced_incarnation_loses_its_leases() {
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL).await.unwrap();
            let g = b.acquire("r", "a", "a1", TTL * 50).await.unwrap().unwrap();
            eventually("a2 replaces a1", || async {
                matches!(
                    b.join(&member("a", "a2"), TTL).await.unwrap(),
                    Joined::Joined { .. }
                )
            })
            .await;
            assert_eq!(b.holder("r").await.unwrap(), None, "{label}");
            assert_eq!(
                b.release("r", "a", "a1", g.epoch).await.unwrap(),
                None,
                "{label}"
            );
        }
    }

    /// Contenders racing for a free lease: exactly one wins.
    #[tokio::test]
    async fn one_contender_wins() {
        for (label, b) in backbones().await {
            let ids: Vec<String> = (0..6).map(|i| format!("i{i}")).collect();
            for id in &ids {
                b.join(&member(id, &format!("{id}-1")), TTL * 50)
                    .await
                    .unwrap();
            }
            let tries = ids.iter().map(|id| {
                let b = b.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    b.acquire("race", &id, &format!("{id}-1"), TTL * 50)
                        .await
                        .unwrap()
                })
            });
            let wins = futures_util::future::join_all(tries)
                .await
                .into_iter()
                .filter(|g| g.as_ref().unwrap().is_some())
                .count();
            assert_eq!(wins, 1, "{label}");
        }
    }

    #[tokio::test]
    async fn issues_are_counted_and_resolved() {
        for (label, b) in backbones().await {
            b.report("a", "a1", "duplicate_id", "waiting")
                .await
                .unwrap();
            b.report("a", "a1", "duplicate_id", "still waiting")
                .await
                .unwrap();
            b.report("b", "b1", "database_unreachable", "down")
                .await
                .unwrap();
            let open = b.issues(true, 10).await.unwrap();
            assert_eq!(open.len(), 2, "{label}");
            let a = open.iter().find(|i| i.instance_id == "a").unwrap();
            assert_eq!(
                (a.count, a.message.as_str()),
                (2, "still waiting"),
                "{label}"
            );
            assert_eq!(a.resolve_time, None, "{label}");
            b.resolve("a", "duplicate_id").await.unwrap();
            assert_eq!(b.issues(true, 10).await.unwrap().len(), 1, "{label}");
            let all = b.issues(false, 10).await.unwrap();
            assert_eq!(all.len(), 2, "{label}");
            assert!(
                all.iter()
                    .any(|i| i.instance_id == "a" && i.resolve_time.is_some())
            );
            // A new occurrence after resolving opens a new issue.
            b.report("a", "a1", "duplicate_id", "again").await.unwrap();
            assert_eq!(b.issues(false, 10).await.unwrap().len(), 3, "{label}");
            // Closed by hand, by id: once.
            let again = b.issues(true, 10).await.unwrap();
            let again = again.iter().find(|i| i.instance_id == "a").unwrap();
            assert!(b.close_issue(again.id).await.unwrap(), "{label}");
            assert!(!b.close_issue(again.id).await.unwrap(), "{label}");
            assert!(!b.close_issue(-1).await.unwrap(), "{label}");
            let open = b.issues(true, 10).await.unwrap();
            assert_eq!(open.len(), 1, "{label}");
            assert_eq!(open[0].instance_id, "b", "{label}");
            // The next occurrence opens a new one.
            b.report("a", "a1", "duplicate_id", "once more")
                .await
                .unwrap();
            assert_eq!(b.issues(true, 10).await.unwrap().len(), 2, "{label}");
            b.resolve("a", "duplicate_id").await.unwrap();
            assert_eq!(b.issues(false, 10).await.unwrap().len(), 4, "{label}");
            // Pruning keeps what's recent.
            b.prune(Duration::from_secs(3600)).await.unwrap();
            assert_eq!(b.issues(false, 10).await.unwrap().len(), 4, "{label}");
            b.join(&member("gone", "g1"), TTL).await.unwrap();
            b.leave("gone", "g1").await.unwrap();
            tokio::time::sleep(TTL).await;
            b.prune(TTL / 2).await.unwrap();
            assert!(
                b.members(TTL).await.unwrap().iter().all(|m| m.id != "gone"),
                "{label}"
            );
            // Only b's open one is left: a's three were resolved or closed.
            let left = b.issues(false, 10).await.unwrap();
            assert_eq!(left.len(), 1, "{label}: resolved pruned");
            assert_eq!(left[0].instance_id, "b", "{label}");
        }
    }
}
