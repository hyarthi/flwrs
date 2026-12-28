//! REST for the cluster: its instances (with their open issues), where each
//! scene is placed and runs, the issues instances reported, the locations
//! held cluster-wide, draining an instance, closing issues, and operators'
//! orders: moving a scene (and pinning it), a rebalancing pass. Every list
//! a page at a time (`offset`, `limit`, `q`; `modules/paging.rs`): the
//! cluster database's tables are read whole (they're small: instances, a
//! row per enabled scene, issues pruned after a day) and cut here. In builds with the
//! `cluster` feature; 409 while cluster mode is off.

use super::api_instance::InstanceView;
use super::assign::{Candidate, Move, Rebalance, RebalanceState, plan};
use super::backbone::lease_slots;
use super::backbone::{
    Assignment, Backbone, Holder, IssueRow, MemberRow, MoveOrder, Pinning, TaintRow,
};
use super::balance::{InstanceLoad, Load, instance_load, shares};
use super::capacity::Capacity;
use super::orchestration::Orchestration;
use super::orders::{Orders, Target};
use super::runtime::{ASSIGNER, SCENE_PREFIX, Status};
use crate::modules::api_error::{ApiError, ErrorBody, api_error};
use crate::modules::paging::{PageOf, PageParams, cut, matches};
use crate::modules::scene::mobility::{Mobility, SceneMobility};
use crate::modules::scene::placement::Needs;
use crate::modules::scene::service::SceneLabel;
use crate::storage::PageQuery;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use flwrs_types::groups::Taint;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use utoipa::OpenApi;

/// The cluster's backbone and this instance's status, or nothing (off).
#[derive(Clone)]
pub(crate) struct ClusterState {
    pub backbone: Option<Arc<dyn Backbone>>,
    pub status: fn() -> Option<Status>,
    pub lease_ttl: std::time::Duration,
    /// Called after a change here, so the others hear of it at once.
    pub changed: fn(),
    /// Cancelled when the server stops: streams end.
    pub stopping: tokio_util::sync::CancellationToken,
    /// How often the stream sends the instances.
    pub interval: std::time::Duration,
    /// Scene names and mobility by id (the scene service's), for the
    /// placements.
    pub names: fn(Vec<String>) -> BoxFuture<'static, HashMap<String, SceneLabel>>,
    /// What each enabled scene needs (the scene service's), to work out
    /// moves as the assigner would.
    pub needs: fn() -> BoxFuture<'static, Result<Vec<Needs>, String>>,
    /// Every live instance's overview (`status::reports`).
    pub reports: fn() -> BoxFuture<'static, Vec<super::backbone::StatusReport>>,
    /// `[cluster.rebalance]` `threshold` and `sustain`.
    pub threshold: f64,
    pub sustain: std::time::Duration,
}

fn scene_needs() -> BoxFuture<'static, Result<Vec<Needs>, String>> {
    Box::pin(async {
        crate::modules::scene::service()
            .placement_needs()
            .await
            .map_err(|e| e.to_string())
    })
}

fn live_reports() -> BoxFuture<'static, Vec<super::backbone::StatusReport>> {
    Box::pin(async {
        match super::runtime() {
            Some(rt) => super::status::reports(rt).await,
            None => vec![],
        }
    })
}

/// None (tests).
#[cfg(test)]
pub(crate) fn no_reports() -> BoxFuture<'static, Vec<super::backbone::StatusReport>> {
    Box::pin(async { vec![] })
}

/// No scenes (tests).
#[cfg(test)]
pub(crate) fn no_needs() -> BoxFuture<'static, Result<Vec<Needs>, String>> {
    Box::pin(async { Ok(vec![]) })
}

/// The scene service's names (none where it can't say).
fn scene_names(ids: Vec<String>) -> BoxFuture<'static, HashMap<String, SceneLabel>> {
    Box::pin(async move {
        crate::modules::scene::service()
            .scene_names(&ids)
            .await
            .unwrap_or_default()
    })
}

/// No names (tests).
#[cfg(test)]
pub(crate) fn no_names(_: Vec<String>) -> BoxFuture<'static, HashMap<String, SceneLabel>> {
    Box::pin(async { HashMap::new() })
}

impl ClusterState {
    /// The running server's; its streams end with `stopping`, sending every
    /// `interval`.
    pub(crate) fn of_server(
        stopping: tokio_util::sync::CancellationToken,
        interval: std::time::Duration,
    ) -> Self {
        match super::runtime() {
            Some(rt) => Self {
                backbone: Some(rt.backbone().clone()),
                status: || super::runtime().map(|rt| rt.status()),
                lease_ttl: rt.settings().lease_ttl,
                changed: || {
                    if let Some(rt) = super::runtime() {
                        rt.committed();
                    }
                },
                stopping,
                interval,
                names: scene_names,
                needs: scene_needs,
                reports: live_reports,
                threshold: rt.settings().rebalance.threshold,
                sustain: rt.settings().rebalance.sustain,
            },
            None => Self {
                backbone: None,
                status: || None,
                lease_ttl: std::time::Duration::ZERO,
                changed: || {},
                stopping,
                interval,
                names: scene_names,
                needs: scene_needs,
                reports: live_reports,
                threshold: 0.0,
                sustain: std::time::Duration::ZERO,
            },
        }
    }

    pub(super) fn backbone(&self) -> Result<&Arc<dyn Backbone>, ApiError> {
        self.backbone.as_ref().ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "cluster mode is off ([cluster] enabled)",
                vec![],
            )
        })
    }
}

/// An instance with its open issues and its scenes.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Instance {
    #[serde(flatten)]
    pub member: MemberRow,
    /// It holds the assigner lease.
    pub assigner: bool,
    pub issues: Vec<IssueRow>,
    /// Scenes the assigner placed on it.
    pub scenes_assigned: usize,
    /// Scenes whose lease it holds (it runs them).
    pub scenes_running: usize,
    /// How loaded it is: the scenes it runs (their loads as the assigner
    /// last measured them) against the capacity it advertises; `None`
    /// while it advertises none (an older version).
    pub load: Option<InstanceLoad>,
    /// Its taints in effect: set at run time, else its config's.
    #[schema(value_type = Vec<Object>)]
    pub taints: Vec<Taint>,
    /// How old its last status report is (ms): its figures and scenes'
    /// states, written every 10 s. Absent while it hasn't written one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_age_ms: Option<i64>,
    /// `set` (through the API) or `config`.
    pub taints_from: String,
}

/// A page of the instances, and the cluster as this instance sees it.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Instances {
    /// This instance as it sees itself.
    #[serde(rename = "self")]
    pub this: Status,
    /// The cluster's change counter.
    pub version: i64,
    /// Who holds the assigner lease, if anyone.
    pub assigner: Option<Holder>,
    /// The page: live ones first, then by id (left ones and dead ones too,
    /// until pruned a day after their last heartbeat).
    pub instances: Vec<Instance>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// Where a scene is placed and where it runs.
#[derive(Serialize, utoipa::ToSchema, Debug, Clone)]
pub(crate) struct Placement {
    pub scene_id: String,
    /// Its name (absent when the scene service doesn't know it).
    pub scene_name: Option<String>,
    /// The assigner has a row for it (it's enabled); false: only a lease
    /// is left, held while its owner stops it.
    pub assigned: bool,
    /// Where the assigner placed it (none: nowhere, `problem` says why).
    pub instance_id: Option<String>,
    pub problem: Option<String>,
    pub assign_time: Option<String>,
    /// Who holds its lease: runs it now (during a move, the previous owner
    /// until it has stopped it).
    pub running_on: Option<String>,
    /// Where an operator pinned it: it's kept there while it can run there.
    pub pin: Option<Target>,
    /// The pin holds it: while its target can't run it, it runs nowhere.
    pub pin_held: bool,
    /// What it costs, as the assigner last measured it, and that as shares of
    /// the capacity of the instance running it (else of the one it's placed
    /// on; none without either). Absent until it's measured.
    pub load: Option<InstanceLoad>,
    /// What moving it would lose, and whether automatic rebalancing may,
    /// as its last check found (absent until it's checked).
    pub mobility: Option<SceneMobility>,
    /// How it runs (`hot`; absent when the scene service doesn't know it).
    pub mode: Option<crate::modules::slots::SceneMode>,
    /// The slot map: the instances running it and their slots.
    pub hosts: Vec<crate::modules::slots::HostSlots>,
    /// A cool scene: where each node's replicas run (and a keyed node's
    /// partitions).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replicas: Vec<crate::modules::cool::NodeReplicas>,
}

/// A page of the placements.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Placements {
    /// The page: scenes placed nowhere first, then by id.
    pub placements: Vec<Placement>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// A page of issues.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Issues {
    pub issues: Vec<IssueRow>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// A page of the locations held cluster-wide.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Locations {
    pub locations: Vec<super::backbone::LocationRow>,
    #[serde(flatten)]
    pub page: PageOf,
}

/// A list's paging (its own fields: urlencoded queries don't parse numbers
/// in flattened ones).
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct ListParams {
    /// Rows to skip; default 0.
    pub offset: Option<i64>,
    /// Rows in the page: 1–200; default 50.
    pub limit: Option<i64>,
    /// Words that must each be in one of the list's searched fields.
    pub q: Option<String>,
}

impl ListParams {
    pub(super) fn query(&self) -> PageQuery {
        PageParams {
            offset: self.offset,
            limit: self.limit,
            q: self.q.clone(),
        }
        .query()
    }
}

/// `GET /instances`' parameters.
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct InstancesParams {
    pub offset: Option<i64>,
    pub limit: Option<i64>,
    /// Searched: id, state, `alive` / `dead`, `assigner`, `issue`, labels as
    /// `key=value`.
    pub q: Option<String>,
    /// Only live instances (the server page's picker).
    pub alive: Option<bool>,
}

pub(super) fn unavailable(e: flwrs_core::store::StoreError) -> ApiError {
    api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("the cluster database: {e}"),
        vec![],
    )
}

/// How many open issues are read for the instances list.
const OPEN_ISSUES: u32 = 1000;

/// What the cluster database says, read at once.
pub(super) struct Snapshot {
    pub this: Status,
    pub version: i64,
    pub members: Vec<MemberRow>,
    pub assigner: Option<Holder>,
    pub issues: Vec<IssueRow>,
    pub assignments: Vec<Assignment>,
    /// Scene id → its lease's holder.
    pub leases: HashMap<String, Holder>,
    /// Scene id → its last known load.
    pub loads: HashMap<String, Load>,
    /// (scene id, instance id) → its part of a partitioned scene's load
    /// there, as measured.
    pub host_loads: HashMap<(String, String), Load>,
    /// Scene id → where it's pinned.
    pub pins: HashMap<String, Target>,
    /// Pinned scenes the pin holds (no failover).
    pub held: std::collections::HashSet<String>,
    /// Taints set at run time, by instance.
    pub taints: Vec<TaintRow>,
    /// Instance id → how old its status report is (ms).
    pub report_ages: HashMap<String, i64>,
    /// What the assigner's own work costs its instance.
    pub orchestration: Option<Orchestration>,
}

pub(super) async fn snapshot(state: &ClusterState) -> Result<Snapshot, ApiError> {
    let b = state.backbone()?;
    let (version, members, assigner, issues, assignments, leases, loads, pins, taints, rebalance) =
        tokio::try_join!(
            b.version(),
            b.members(state.lease_ttl),
            b.holder(ASSIGNER),
            b.issues(true, OPEN_ISSUES),
            b.assignments(),
            b.holders(SCENE_PREFIX),
            b.scene_loads(),
            b.pins(),
            b.taints(),
            b.rebalance_state(),
        )
        .map_err(unavailable)?;
    let this = (state.status)()
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "cluster mode is off", vec![]))?;
    let report_ages = (state.reports)()
        .await
        .into_iter()
        .map(|r| (r.instance_id, r.age_ms.max(0)))
        .collect();
    let figures: Vec<(String, super::balance::Figures)> = loads
        .into_iter()
        .filter_map(|row| {
            let f: super::balance::Figures = serde_json::from_value(row.figures).ok()?;
            f.load.sane().then_some((row.scene_id, f))
        })
        .collect();
    let host_loads = figures
        .iter()
        .flat_map(|(scene, f)| {
            f.hosts
                .iter()
                .filter(|(_, h)| h.load.sane())
                .map(move |(host, h)| ((scene.clone(), host.clone()), h.load))
        })
        .collect();
    Ok(Snapshot {
        orchestration: rebalance.and_then(|(state, _)| Orchestration::read(&state)),
        report_ages,
        this,
        version,
        members,
        assigner,
        issues,
        assignments,
        leases: leases
            .into_iter()
            .filter_map(|(resource, holder)| Some((lease_slots(&resource)?.0.to_string(), holder)))
            .collect(),
        loads: figures.into_iter().map(|(id, f)| (id, f.load)).collect(),
        host_loads,
        held: pins
            .iter()
            .filter(|p| p.hold)
            .map(|p| p.scene_id.clone())
            .collect(),
        pins: Orders::read(&[], &pins, state.sustain)
            .pins
            .into_iter()
            .collect(),
        taints,
    })
}

/// Nothing known: no shares.
const NO_CAPACITY: Capacity = Capacity {
    cores: 0.0,
    memory_bytes: 0,
    events_per_second: 0.0,
    bytes_per_second: 0.0,
    max_scenes: None,
    max_nodes: None,
    basis: super::config::CapacityBasis::Request,
    sources: BTreeMap::new(),
};

/// The capacity an instance advertises (none: an older version).
fn capacity_of(member: &MemberRow) -> Option<Capacity> {
    serde_json::from_value(member.capabilities.get("capacity")?.clone()).ok()
}

/// A page of `snap`'s instances: live first, then by id.
pub(super) fn instances_page(snap: &Snapshot, query: &PageQuery, alive_only: bool) -> Instances {
    let mut assigned: HashMap<&str, usize> = HashMap::new();
    for a in &snap.assignments {
        if let Some(i) = &a.instance_id {
            *assigned.entry(i.as_str()).or_default() += 1;
        }
    }
    let mut running: HashMap<&str, usize> = HashMap::new();
    let mut runs: HashMap<&str, Vec<&str>> = HashMap::new();
    for (scene, h) in &snap.leases {
        *running.entry(h.owner.as_str()).or_default() += 1;
        runs.entry(h.owner.as_str()).or_default().push(scene);
    }
    // A scene on several hosts: each runs its share of the slots, and
    // carries its part of the load as measured there (else that share).
    let mut shares_of: HashMap<(&str, &str), f64> = HashMap::new();
    for a in &snap.assignments {
        let map = a.slot_map();
        if map.len() < 2 {
            continue;
        }
        let total: u32 = map
            .iter()
            .map(|h| crate::modules::slots::count(&h.slots))
            .sum();
        for h in &a.hosts {
            let share = f64::from(crate::modules::slots::count(&h.slots)) / f64::from(total.max(1));
            shares_of.insert((h.instance_id.as_str(), a.scene_id.as_str()), share);
            let list = runs.entry(h.instance_id.as_str()).or_default();
            if !list.contains(&a.scene_id.as_str()) {
                list.push(a.scene_id.as_str());
            }
        }
    }
    let load_of = |member: &MemberRow| {
        let capacity = capacity_of(member)?;
        let scenes = runs.get(member.id.as_str()).into_iter().flatten();
        let loads: Vec<Option<Load>> = scenes
            .map(|s| {
                let load = snap.loads.get(*s)?;
                let measured = snap.host_loads.get(&(s.to_string(), member.id.clone()));
                Some(match (measured, shares_of.get(&(member.id.as_str(), *s))) {
                    (Some(here), Some(_)) => *here,
                    (_, Some(share)) => load.scaled(*share),
                    _ => *load,
                })
            })
            .collect();
        let base = Orchestration::on(snap.orchestration.as_ref(), &member.id);
        Some(instance_load(
            base,
            loads.iter().map(Option::as_ref),
            &capacity,
        ))
    };
    let mut rows: Vec<Instance> = snap
        .members
        .iter()
        .filter(|m| !alive_only || m.alive)
        .map(|member| Instance {
            assigner: snap
                .assigner
                .as_ref()
                .is_some_and(|h| h.owner == member.id && h.incarnation == member.incarnation),
            issues: snap
                .issues
                .iter()
                .filter(|i| i.instance_id == member.id)
                .cloned()
                .collect(),
            scenes_assigned: assigned.get(member.id.as_str()).copied().unwrap_or(0),
            scenes_running: running.get(member.id.as_str()).copied().unwrap_or(0),
            load: if member.alive { load_of(member) } else { None },
            report_age_ms: snap.report_ages.get(&member.id).copied(),
            taints: super::taints_of(&member.id, &member.capabilities, &snap.taints),
            taints_from: if snap.taints.iter().any(|t| t.instance_id == member.id) {
                "set"
            } else {
                "config"
            }
            .into(),
            member: {
                // Its labels now (they may change while it runs: a labels
                // file), as its capabilities advertise them.
                let mut member = member.clone();
                if let Some(labels) = member.capabilities.get("labels").filter(|l| l.is_object()) {
                    member.labels = labels.clone();
                }
                member
            },
        })
        .filter(|i| {
            let labels: Vec<String> = i
                .member
                .labels
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| {
                    format!(
                        "{k}={}",
                        v.as_str().map_or_else(|| v.to_string(), String::from)
                    )
                })
                .collect();
            let mut fields = vec![
                i.member.id.as_str(),
                i.member.state.as_str(),
                if i.member.alive { "alive" } else { "dead" },
            ];
            if i.assigner {
                fields.push("assigner");
            }
            if !i.issues.is_empty() {
                fields.push("issue");
            }
            matches(
                query,
                fields.into_iter().chain(labels.iter().map(String::as_str)),
            )
        })
        .collect();
    rows.sort_by(|a, b| {
        b.member
            .alive
            .cmp(&a.member.alive)
            .then_with(|| a.member.id.cmp(&b.member.id))
    });
    let (instances, page) = cut(rows, query);
    Instances {
        this: snap.this.clone(),
        version: snap.version,
        assigner: snap.assigner.clone(),
        instances,
        page,
    }
}

/// A page of `snap`'s placements: every assigned scene and every scene
/// still leased; nowhere first, then by id. With `on`, only those placed on
/// that instance or running there. Names come for the page (and for every
/// scene when searching: the search reads them).
pub(super) async fn placements_page(
    state: &ClusterState,
    snap: &Snapshot,
    query: &PageQuery,
    on: Option<&str>,
) -> Placements {
    let mut rows: Vec<Placement> = snap
        .assignments
        .iter()
        .map(|a| Placement {
            scene_id: a.scene_id.clone(),
            scene_name: None,
            assigned: true,
            instance_id: a.instance_id.clone(),
            problem: a.problem.clone(),
            assign_time: a.assign_time.clone(),
            pin: snap.pins.get(&a.scene_id).cloned(),
            pin_held: snap.held.contains(&a.scene_id),
            running_on: snap.leases.get(&a.scene_id).map(|h| h.owner.clone()),
            load: None,
            mobility: None,
            mode: None,
            hosts: if a.is_cool() { vec![] } else { a.slot_map() },
            replicas: a.replicas.clone(),
        })
        .collect();
    let assigned: std::collections::HashSet<&str> = snap
        .assignments
        .iter()
        .map(|a| a.scene_id.as_str())
        .collect();
    for (scene, holder) in &snap.leases {
        if !assigned.contains(scene.as_str()) {
            rows.push(Placement {
                scene_id: scene.clone(),
                scene_name: None,
                assigned: false,
                instance_id: None,
                problem: None,
                assign_time: None,
                pin: snap.pins.get(scene).cloned(),
                pin_held: snap.held.contains(scene),
                running_on: Some(holder.owner.clone()),
                load: None,
                mobility: None,
                mode: None,
                hosts: vec![],
                replicas: vec![],
            });
        }
    }
    if let Some(on) = on {
        // Placed there, running there, one of its hosts (a spread scene)
        // or running one of its replicas (a cool scene).
        rows.retain(|r| {
            r.instance_id.as_deref() == Some(on)
                || r.running_on.as_deref() == Some(on)
                || r.hosts.iter().any(|h| h.instance_id == on)
                || r.replicas
                    .iter()
                    .any(|n| n.instances.iter().any(|i| i == on))
        });
    }
    let name = |rows: &mut [Placement], names: &HashMap<String, SceneLabel>| {
        for r in rows {
            if let Some(label) = names.get(&r.scene_id) {
                r.scene_name = Some(label.name.clone());
                r.mobility = label.mobility.clone();
                r.mode = Some(label.mode);
            }
        }
    };
    if !query.search.is_empty() {
        let names = (state.names)(rows.iter().map(|r| r.scene_id.clone()).collect()).await;
        name(&mut rows, &names);
        rows.retain(|r| {
            let mut fields = vec![r.scene_id.as_str()];
            fields.extend(r.scene_name.as_deref());
            fields.extend(r.instance_id.as_deref());
            fields.extend(r.running_on.as_deref());
            fields.extend(r.problem.as_deref());
            if r.assigned && r.instance_id.is_none() {
                fields.push("nowhere");
            }
            if !r.assigned {
                fields.push("stopping");
            }
            if r.running_on.is_some() && r.instance_id.is_some() && r.running_on != r.instance_id {
                fields.push("moving");
            }
            if let Some(m) = &r.mobility {
                fields.push(match m.mobility {
                    Mobility::Lossless => "lossless",
                    Mobility::Drainable => "drainable",
                    Mobility::Lossy => "lossy",
                });
                if !m.may_rebalance {
                    fields.push("not rebalanced");
                }
            }
            if r.pin.is_some() {
                fields.push("pinned");
            }
            matches(query, fields)
        });
    }
    let nowhere = |r: &Placement| r.assigned && r.instance_id.is_none();
    rows.sort_by(|a, b| {
        nowhere(b)
            .cmp(&nowhere(a))
            .then_with(|| a.scene_id.cmp(&b.scene_id))
    });
    let (mut placements, page) = cut(rows, query);
    if query.search.is_empty() {
        let names = (state.names)(placements.iter().map(|r| r.scene_id.clone()).collect()).await;
        name(&mut placements, &names);
    }
    for r in &mut placements {
        r.load = snap.loads.get(&r.scene_id).map(|load| {
            let on = r.running_on.as_ref().or(r.instance_id.as_ref());
            let capacity = on
                .and_then(|id| snap.members.iter().find(|m| m.id == *id))
                .and_then(capacity_of);
            shares(1, *load, &capacity.unwrap_or(NO_CAPACITY))
        });
    }
    Placements { placements, page }
}

/// A page of issues (newest first; searched: instance, kind, message).
fn issues_page(issues: Vec<IssueRow>, query: &PageQuery) -> Issues {
    let rows = issues
        .into_iter()
        .filter(|i| {
            matches(
                query,
                [i.instance_id.as_str(), i.kind.as_str(), i.message.as_str()],
            )
        })
        .collect();
    let (issues, page) = cut(rows, query);
    Issues { issues, page }
}

#[utoipa::path(
    get,
    path = "/instances",
    operation_id = "cluster-instances",
    summary = "The cluster's instances, a page at a time",
    description = "A page of the instances the cluster database knows (live ones first, then by id; dead and left ones too, until pruned a day after their last heartbeat), each with its open issues and how many scenes it's assigned and runs; who holds the assigner lease; this instance's own view of itself. `q` searches the id, the state, `alive` / `dead`, `assigner`, `issue` and labels as `key=value`; `alive=true`: live ones only.",
    params(InstancesParams),
    responses(
        (status = 200, description = "Instances", body = Instances),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn instances(
    State(state): State<ClusterState>,
    Query(params): Query<InstancesParams>,
) -> Result<Json<Instances>, ApiError> {
    let query = ListParams {
        offset: params.offset,
        limit: params.limit,
        q: params.q,
    }
    .query();
    let snap = snapshot(&state).await?;
    Ok(Json(instances_page(
        &snap,
        &query,
        params.alive.unwrap_or(false),
    )))
}

#[utoipa::path(
    get,
    path = "/placements",
    operation_id = "cluster-placements",
    summary = "Where each scene is placed and runs, a page at a time",
    description = "Every enabled scene (where the assigner placed it, or why it can't run anywhere) and every scene whose lease is still held (`assigned: false`: being stopped), with who runs it now; placed nowhere first, then by id. `q` searches the scene's id and name, the instances, the problem, and `nowhere`, `moving`, `stopping`.",
    params(ListParams),
    responses(
        (status = 200, description = "Placements", body = Placements),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn placements(
    State(state): State<ClusterState>,
    Query(params): Query<ListParams>,
) -> Result<Json<Placements>, ApiError> {
    let snap = snapshot(&state).await?;
    Ok(Json(
        placements_page(&state, &snap, &params.query(), None).await,
    ))
}

#[utoipa::path(
    get,
    path = "/locations",
    operation_id = "cluster-locations",
    summary = "Locations held cluster-wide, a page at a time",
    description = "The remote locations nodes hold while their scenes run (reservations), by scene. `q` searches the scene, the node, the location and the instance.",
    params(ListParams),
    responses(
        (status = 200, description = "Locations", body = Locations),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn locations(
    State(state): State<ClusterState>,
    Query(params): Query<ListParams>,
) -> Result<Json<Locations>, ApiError> {
    let query = params.query();
    let mut rows = state.backbone()?.locations().await.map_err(unavailable)?;
    rows.retain(|l| {
        matches(
            &query,
            [
                l.scene_id.as_str(),
                l.node_id.as_str(),
                l.location.as_str(),
                l.instance_id.as_str(),
            ],
        )
    });
    rows.sort_by(|a, b| {
        (&a.scene_id, &a.node_id, &a.location).cmp(&(&b.scene_id, &b.node_id, &b.location))
    });
    let (locations, page) = cut(rows, &query);
    Ok(Json(Locations { locations, page }))
}

/// The rebalancer's state, as the assigner last wrote it.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct RebalanceView {
    /// `None` until an assigner wrote it.
    pub state: Option<RebalanceState>,
    /// How long ago it was written (ms, on the database's clock).
    pub age_ms: Option<i64>,
    /// The names of the scenes in its moves, by id (gone ones left out).
    pub scene_names: BTreeMap<String, String>,
}

/// The scenes `moves` are about.
pub(super) fn scenes_of<'a>(moves: impl Iterator<Item = &'a Move>) -> BTreeSet<String> {
    moves.flat_map(|m| m.scenes.iter().cloned()).collect()
}

/// The names of the scenes `ids`.
pub(super) async fn names_of(
    state: &ClusterState,
    ids: BTreeSet<String>,
) -> BTreeMap<String, String> {
    if ids.is_empty() {
        return BTreeMap::new();
    }
    (state.names)(ids.into_iter().collect())
        .await
        .into_iter()
        .map(|(id, label)| (id, label.name))
        .collect()
}

#[utoipa::path(
    get,
    path = "/rebalance",
    operation_id = "cluster-rebalance",
    summary = "Rebalancing: the imbalance, planned and recent moves",
    description = "How far apart the instances' loads are (`imbalance`: the most and least loaded instance and the spread of their dominant shares), since when the spread is over `threshold` and whether that lasted `sustain`, the moves worked out and not made (`planned`: in `suggest` mode, or while the imbalance hasn't lasted), and the latest moves made (`recent`). Written by the assigner every few seconds.",
    responses(
        (status = 200, description = "The rebalancer's state", body = RebalanceView),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn rebalance(State(state): State<ClusterState>) -> Result<Json<RebalanceView>, ApiError> {
    let row = state
        .backbone()?
        .rebalance_state()
        .await
        .map_err(unavailable)?;
    let (json, age_ms) = row.unzip();
    let rebalance: Option<RebalanceState> = json.and_then(|j| serde_json::from_value(j).ok());
    let moved = scenes_of(
        rebalance
            .iter()
            .flat_map(|r| r.planned.iter().chain(&r.recent)),
    );
    Ok(Json(RebalanceView {
        scene_names: names_of(&state, moved).await,
        state: rebalance,
        age_ms,
    }))
}

/// The stream's pages: one per list, each with its own paging.
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct StreamParams {
    pub instances_offset: Option<i64>,
    pub instances_limit: Option<i64>,
    pub instances_q: Option<String>,
    pub placements_offset: Option<i64>,
    pub placements_limit: Option<i64>,
    pub placements_q: Option<String>,
    pub issues_offset: Option<i64>,
    pub issues_limit: Option<i64>,
    pub issues_q: Option<String>,
}

#[utoipa::path(
    get,
    path = "/stream",
    operation_id = "cluster-stream",
    summary = "The cluster, live (Server-Sent Events)",
    description = "Every `[scenes] stream_interval_ms`, from one read of the cluster database: `instances` (`Instances`, the page `instances_offset` / `_limit` / `_q` asks for, as `GET /api/cluster/instances`), `placements` (`Placements`: `placements_…`), `issues` (`Issues`: open ones, `issues_…`); `stream_error` (`ErrorBody`: the cluster database didn't answer; the stream goes on). Another page or search: a new stream. Ends when the server stops. Keep-alive comments every 15 s.",
    params(StreamParams),
    responses(
        (status = 200, description = "An event stream", content_type = "text/event-stream", body = String),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
    )
)]
async fn stream(
    State(state): State<ClusterState>,
    Query(params): Query<StreamParams>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>>, ApiError>
{
    state.backbone()?;
    let page = |offset, limit, q| ListParams { offset, limit, q }.query();
    let queries = Arc::new((
        page(
            params.instances_offset,
            params.instances_limit,
            params.instances_q,
        ),
        page(
            params.placements_offset,
            params.placements_limit,
            params.placements_q,
        ),
        page(params.issues_offset, params.issues_limit, params.issues_q),
    ));
    let mut ticker = tokio::time::interval(state.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let events = futures_util::stream::unfold(
        (state, ticker, queries, Vec::<Event>::new()),
        |(state, mut ticker, queries, mut pending)| async move {
            if pending.is_empty() {
                tokio::select! {
                    biased;
                    () = state.stopping.cancelled() => return None,
                    _ = ticker.tick() => {}
                }
                pending = match snapshot(&state).await {
                    Ok(snap) => {
                        let (instances, placements, issues) = &*queries;
                        vec![
                            json_event("instances", &instances_page(&snap, instances, false)),
                            json_event(
                                "placements",
                                &placements_page(&state, &snap, placements, None).await,
                            ),
                            json_event("issues", &issues_page(snap.issues.clone(), issues)),
                        ]
                    }
                    Err((_, Json(body))) => vec![json_event("stream_error", &body)],
                };
                pending.reverse();
            }
            let event = pending.pop()?;
            Some((Ok(event), (state, ticker, queries, pending)))
        },
    );
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

pub(super) fn json_event(name: &str, data: &impl Serialize) -> Event {
    let data = serde_json::to_string(data).unwrap_or_else(|_| "{}".into());
    Event::default().event(name).data(data)
}

/// `GET /issues`' parameters.
#[derive(Deserialize, utoipa::IntoParams, Debug, Default)]
#[into_params(parameter_in = Query)]
pub(crate) struct IssuesParams {
    /// Only issues still open (default), or resolved ones too.
    pub open: Option<bool>,
    pub offset: Option<i64>,
    /// Rows in the page: 1–200; default 50.
    pub limit: Option<i64>,
    /// Searched: the instance, the kind, the message.
    pub q: Option<String>,
}

/// How many issues are read to be paged (resolved ones are pruned a day
/// after their last report; open ones are one per instance and kind).
const ISSUES_READ: u32 = 10_000;

#[utoipa::path(
    get,
    path = "/issues",
    operation_id = "cluster-issues",
    summary = "Issues instances reported, a page at a time",
    description = "What instances ran into: `duplicate_id` (waiting while another live incarnation holds its id), `replaced` (its id was taken while it ran), `database_unreachable` (recorded once the database answered again), `lease_lost`, `gossip_refused` (datagrams not signed with the cluster's secret). One row per instance and kind while open, counted; newest first. `q` searches the instance, the kind and the message.",
    params(IssuesParams),
    responses(
        (status = 200, description = "Issues", body = Issues),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn issues(
    State(state): State<ClusterState>,
    Query(params): Query<IssuesParams>,
) -> Result<Json<Issues>, ApiError> {
    let query = ListParams {
        offset: params.offset,
        limit: params.limit,
        q: params.q,
    }
    .query();
    let rows = state
        .backbone()?
        .issues(params.open.unwrap_or(true), ISSUES_READ)
        .await
        .map_err(unavailable)?;
    Ok(Json(issues_page(rows, &query)))
}

/// An issue closed by hand.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct ClosedIssue {
    pub id: i64,
}

#[utoipa::path(
    post,
    path = "/issues/by-id/{id}/close",
    operation_id = "cluster-close-issue",
    summary = "Close an issue",
    description = "Marks an open issue resolved, from any instance: someone dealt with it, or it's over (e.g. leases lost while the machine slept). It stays listed with `open=false` until pruned. The next occurrence of its kind on its instance opens a new issue; a condition that still holds (`plugin_unrunnable`) is reported again when it changes or its instance restarts.",
    params(("id" = i64, Path, description = "The issue's id")),
    responses(
        (status = 200, description = "Closed", body = ClosedIssue),
        (status = 404, description = "No open issue has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn close_issue(
    State(state): State<ClusterState>,
    Path(id): Path<i64>,
) -> Result<Json<ClosedIssue>, ApiError> {
    if state
        .backbone()?
        .close_issue(id)
        .await
        .map_err(unavailable)?
    {
        Ok(Json(ClosedIssue { id }))
    } else {
        Err(api_error(
            StatusCode::NOT_FOUND,
            format!("no open issue {id}"),
            vec![],
        ))
    }
}

/// An instance's taints, set or cleared.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Tainted {
    pub instance_id: String,
    /// Its taints in effect now.
    #[schema(value_type = Vec<Object>)]
    pub taints: Vec<Taint>,
    /// `set` or `config`.
    pub taints_from: String,
}

/// Taints to set on an instance.
#[derive(Deserialize, utoipa::ToSchema, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaintsRequest {
    /// `[{key, value?, effect}]`; effect `no_schedule`, `prefer_no_schedule`
    /// or `no_execute`. Empty: none (its config's don't apply either).
    #[schema(value_type = Vec<Object>)]
    pub taints: Vec<Taint>,
}

async fn change_taints(
    state: ClusterState,
    id: String,
    taints: Option<Vec<Taint>>,
) -> Result<Json<Tainted>, ApiError> {
    let b = state.backbone()?;
    if let Some(t) = &taints {
        let problems = super::config::taint_problems(t, "taints");
        if !problems.is_empty() {
            return Err(api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the taints aren't valid",
                problems,
            ));
        }
    }
    let members = b.members(state.lease_ttl).await.map_err(unavailable)?;
    let Some(member) = members.iter().find(|m| m.id == id) else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            format!("no instance \"{id}\""),
            vec![],
        ));
    };
    let json = taints
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| crate::modules::api_error::internal("the taints didn't serialize", e))?;
    b.set_taints(&id, json.as_ref())
        .await
        .map_err(unavailable)?;
    (state.changed)();
    let set: Vec<TaintRow> = json
        .map(|taints| TaintRow {
            instance_id: id.clone(),
            taints,
        })
        .into_iter()
        .collect();
    Ok(Json(Tainted {
        taints: super::taints_of(&id, &member.capabilities, &set),
        taints_from: if set.is_empty() { "config" } else { "set" }.into(),
        instance_id: id,
    }))
}

#[utoipa::path(
    put,
    path = "/instances/by-id/{id}/taints",
    operation_id = "cluster-set-taints",
    summary = "Set an instance's taints",
    description = "Replaces the instance's taints, from any instance, until they're cleared (its config's `[cluster] taints` then apply again); kept across its restarts. A scene is placed on it only if its `placement` groups tolerate each `no_schedule` and `no_execute` taint; one running there without tolerating a `no_execute` taint moves off; `prefer_no_schedule` puts it last.",
    params(("id" = String, Path, description = "The instance's id")),
    request_body = TaintsRequest,
    responses(
        (status = 200, description = "Its taints now", body = Tainted),
        (status = 404, description = "No instance has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 422, description = "The taints aren't valid", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn set_taints(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
    Json(request): Json<TaintsRequest>,
) -> Result<Json<Tainted>, ApiError> {
    change_taints(state, id, Some(request.taints)).await
}

#[utoipa::path(
    delete,
    path = "/instances/by-id/{id}/taints",
    operation_id = "cluster-clear-taints",
    summary = "Clear an instance's set taints",
    description = "Drops the taints set through the API: the instance's config's `[cluster] taints` apply again.",
    params(("id" = String, Path, description = "The instance's id")),
    responses(
        (status = 200, description = "Its taints now", body = Tainted),
        (status = 404, description = "No instance has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn clear_taints(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
) -> Result<Json<Tainted>, ApiError> {
    change_taints(state, id, None).await
}

/// An instance drained or undrained.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Drained {
    pub instance_id: String,
    /// `draining` or `active`.
    pub state: String,
    /// Scenes whose lease it still holds: they move as they stop there.
    pub scenes: usize,
}

async fn set_draining(
    state: ClusterState,
    id: String,
    draining: bool,
) -> Result<Json<Drained>, ApiError> {
    let b = state.backbone()?;
    match b.set_draining(&id, draining).await.map_err(unavailable)? {
        Some(_) => (state.changed)(),
        None => {
            return Err(api_error(
                StatusCode::NOT_FOUND,
                format!("no joined instance \"{id}\""),
                vec![],
            ));
        }
    }
    let scenes = b
        .holders(SCENE_PREFIX)
        .await
        .map_err(unavailable)?
        .iter()
        .filter(|(_, h)| h.owner == id)
        .filter_map(|(r, _)| lease_slots(r).map(|(scene, _)| scene))
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    Ok(Json(Drained {
        instance_id: id,
        state: if draining { "draining" } else { "active" }.into(),
        scenes,
    }))
}

#[utoipa::path(
    post,
    path = "/instances/by-id/{id}/drain",
    operation_id = "cluster-drain",
    summary = "Drain an instance",
    description = "Marks the instance draining, from any instance: no scenes are placed on it, and those it runs move to the others (each stopped there first, then started by its next owner). It stays in the cluster and serves the API until it's undrained or stops; a restart makes it active again. Draining an instance that's draining changes nothing.",
    params(("id" = String, Path, description = "The instance's id")),
    responses(
        (status = 200, description = "Draining", body = Drained),
        (status = 404, description = "No joined instance has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn drain(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
) -> Result<Json<Drained>, ApiError> {
    set_draining(state, id, true).await
}

#[utoipa::path(
    delete,
    path = "/instances/by-id/{id}/drain",
    operation_id = "cluster-undrain",
    summary = "Undrain an instance",
    description = "Marks a draining instance active again: scenes may be placed on it. Scenes that moved away stay where they are (placement is sticky); new and moving ones may come.",
    params(("id" = String, Path, description = "The instance's id")),
    responses(
        (status = 200, description = "Active", body = Drained),
        (status = 404, description = "No joined instance has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn undrain(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
) -> Result<Json<Drained>, ApiError> {
    set_draining(state, id, false).await
}

/// A refresh's outcome.
#[derive(Serialize, utoipa::ToSchema, Debug)]
pub(crate) struct Refreshed {
    /// The instances asked to write their status reports now.
    pub asked: Vec<String>,
    /// Those that couldn't, with why (their rows stay as they were).
    pub failed: std::collections::BTreeMap<String, String>,
}

async fn refresh_of(ids: std::collections::BTreeSet<String>) -> Result<Json<Refreshed>, ApiError> {
    let rt = super::runtime()
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "cluster mode is off", vec![]))?;
    let failed = super::status::refresh(rt, &ids).await;
    Ok(Json(Refreshed {
        asked: ids.into_iter().collect(),
        failed,
    }))
}

#[utoipa::path(
    post,
    path = "/instances/by-id/{id}/refresh",
    operation_id = "cluster-refresh-instance",
    summary = "Refresh an instance's status",
    description = "Instances write their status (their figures and their scenes' states and counters) to the cluster database every 10 s, and what the API shows of other instances is read from there, so it may be that much behind. This asks the instance, over the cluster's internal channel, to write its status now; what's read next shows it.",
    params(("id" = String, Path, description = "The instance's id")),
    responses(
        (status = 200, description = "Asked; `failed` names it if it couldn't", body = Refreshed),
        (status = 404, description = "No live instance has that id", body = ErrorBody),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
    )
)]
async fn refresh_instance(Path(id): Path<String>) -> Result<Json<Refreshed>, ApiError> {
    let live = super::runtime().is_some_and(|rt| rt.view().members.iter().any(|(m, _)| *m == id));
    if super::runtime().is_some() && !live {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            format!("no live instance \"{id}\""),
            vec![],
        ));
    }
    refresh_of([id].into()).await
}

#[utoipa::path(
    post,
    path = "/scenes/by-id/{id}/refresh",
    operation_id = "cluster-refresh-scene",
    summary = "Refresh a scene's status",
    description = "As refreshing an instance, for every instance placed to run the scene or holding one of its leases (a scene that's moving, spread over several instances, or a cool scene's replicas).",
    params(("id" = String, Path, description = "The scene's id")),
    responses(
        (status = 200, description = "Asked (`asked` empty: it runs nowhere)", body = Refreshed),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn refresh_scene(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
) -> Result<Json<Refreshed>, ApiError> {
    let rt = super::runtime()
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "cluster mode is off", vec![]))?;
    let mut ids = std::collections::BTreeSet::new();
    if let Some(a) = rt.assignment_of(&id) {
        ids.extend(a.slot_map().into_iter().map(|h| h.instance_id));
        ids.extend(a.replicas.iter().flat_map(|n| n.instances.iter().cloned()));
    }
    let holders = state
        .backbone()?
        .holders(&super::backbone::scene_leases(&id))
        .await
        .map_err(unavailable)?;
    ids.extend(holders.into_iter().map(|(_, h)| h.owner));
    let live: std::collections::BTreeSet<String> =
        rt.view().members.into_iter().map(|(m, _)| m).collect();
    ids.retain(|i| live.contains(i));
    refresh_of(ids).await
}

/// What the assigner would work out now.
struct Planning {
    current: Vec<Assignment>,
    /// The live, active instances.
    members: Vec<Candidate>,
    needs: Vec<Needs>,
    loads: std::collections::BTreeMap<String, Load>,
    /// Those pending included.
    orders: Orders,
}

impl Planning {
    async fn read(state: &ClusterState) -> Result<Self, ApiError> {
        let b = state.backbone()?;
        let (current, members, loads, moves, pins, taints, rebalance) = tokio::try_join!(
            b.assignments(),
            b.members(state.lease_ttl),
            b.scene_loads(),
            b.move_orders(),
            b.pins(),
            b.taints(),
            b.rebalance_state(),
        )
        .map_err(unavailable)?;
        let orchestration = rebalance.and_then(|(state, _)| Orchestration::read(&state));
        let mut needs = (state.needs)().await.map_err(|e| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the enabled scenes couldn't be read",
                vec![e],
            )
        })?;
        let figures = loads
            .into_iter()
            .filter_map(|row| {
                let f: super::balance::Figures = serde_json::from_value(row.figures).ok()?;
                f.load.sane().then_some((row.scene_id, f))
            })
            .collect();
        let loads = super::balance::with_hosts(figures, &mut needs);
        Ok(Self {
            current,
            members: members
                .iter()
                .filter(|m| m.alive && m.state == "active")
                .filter_map(|m| {
                    super::candidate(&m.id, &m.capabilities, &taints, orchestration.as_ref())
                })
                .collect(),
            needs,
            loads,
            orders: Orders::read(&moves, &pins, state.sustain),
        })
    }

    fn plan(&self, rebalance: &Rebalance) -> super::assign::Decision {
        plan(
            &self.current,
            &self.members,
            &self.needs,
            &self.loads,
            rebalance,
            &self.orders,
        )
    }
}

/// An order to move a scene.
#[derive(Deserialize, utoipa::ToSchema, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveRequest {
    /// Where to: an instance, or any of those meeting some requirements.
    pub target: Target,
    /// Keep it there: it runs elsewhere only while no instance of the target
    /// can run it, and goes back afterwards. Without it, a pin the scene had
    /// is dropped.
    #[serde(default)]
    pub pin: bool,
    /// Pin it and hold it there: while no instance of the target can run
    /// it, it runs nowhere (a scene tied to one machine). Implies `pin`.
    #[serde(default)]
    pub hold: bool,
    /// Only say where it would go and what it would lose.
    #[serde(default)]
    pub dry_run: bool,
}

/// What an order does.
#[derive(Serialize, utoipa::ToSchema, Debug)]
pub(crate) struct Ordered {
    pub scene_id: String,
    /// Where it's placed now.
    pub from: Option<String>,
    /// Where it goes, as things are now (the same: it's there already).
    pub to: String,
    pub pinned: bool,
    /// Pinned and held: it doesn't fail over.
    pub held: bool,
    /// Its queues are emptied before it stops.
    pub drains: bool,
    /// What the move loses, or may lose.
    pub warnings: Vec<String>,
    pub dry_run: bool,
}

/// What an ordered move loses: unlike a rebalancing one, it goes on when the
/// drain runs out of time, and takes scenes with local state along.
fn losses(needs: &Needs) -> Vec<String> {
    needs
        .mobility
        .nodes
        .iter()
        .map(|n| {
            let name = n.name.as_deref().unwrap_or(&n.node_id);
            let what = n.reasons.join("; ");
            match n.mobility {
                Mobility::Lossy => format!("{name} loses {what}"),
                _ => format!("{name} loses what hasn't drained when the time is up: {what}"),
            }
        })
        .collect()
}

#[utoipa::path(
    post,
    path = "/scenes/by-id/{id}/move",
    operation_id = "cluster-move-scene",
    summary = "Move a scene to an instance, or a group of them",
    description = "Orders an enabled scene moved to `target`: an instance (`{\"instance\": \"node-2\"}`), or whichever instance meeting some requirements suits it best (`{\"requires\": {\"labels\": {\"zone\": \"a\"}, \"accelerators\": {\"cuda\": \"*\"}}}`; on one of them already, it stays there). The assigner carries it out within moments. It's the operator's decision: the load doesn't hold it back, and neither does what it loses (`warnings` says what; its queues are drained first, and what's left when the drain times out is lost). With `pin`, the scene is kept on the target from then on. `dry_run`: nothing is ordered.",
    params(("id" = String, Path, description = "The scene's id")),
    request_body = MoveRequest,
    responses(
        (status = 200, description = "Where it goes", body = Ordered),
        (status = 404, description = "No such scene", body = ErrorBody),
        (status = 409, description = "The scene is disabled, no live, active instance is the target, or none of them can run it (why); or cluster mode is off", body = ErrorBody),
        (status = 422, description = "Not a target", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn move_scene(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
    Json(request): Json<MoveRequest>,
) -> Result<Json<Ordered>, ApiError> {
    let b = state.backbone()?;
    if let Some(why) = request.target.problem() {
        return Err(api_error(StatusCode::UNPROCESSABLE_ENTITY, why, vec![]));
    }
    let mut planning = Planning::read(&state).await?;
    let Some(needs) = planning.needs.iter().find(|n| n.scene_id == id).cloned() else {
        let known = (state.names)(vec![id.clone()]).await.contains_key(&id);
        return Err(if known {
            api_error(
                StatusCode::CONFLICT,
                "the scene is disabled: only enabled scenes are placed",
                vec![],
            )
        } else {
            api_error(StatusCode::NOT_FOUND, format!("no scene \"{id}\""), vec![])
        });
    };
    // As the assigner will see it.
    planning
        .orders
        .moves
        .insert(id.clone(), request.target.clone());
    planning.orders.pins.remove(&id);
    planning.orders.held.remove(&id);
    let pinning = if request.hold {
        Pinning::Held
    } else if request.pin {
        Pinning::Pinned
    } else {
        Pinning::None
    };
    if pinning != Pinning::None {
        planning
            .orders
            .pins
            .insert(id.clone(), request.target.clone());
    }
    if pinning == Pinning::Held {
        planning.orders.held.insert(id.clone());
    }
    let decision = planning.plan(&Rebalance::OFF);
    if let Some((_, why)) = decision.refused.iter().find(|(s, _)| *s == id) {
        return Err(api_error(
            StatusCode::CONFLICT,
            format!("the scene can't move to {}", request.target.describe()),
            vec![why.clone()],
        ));
    }
    let from = planning
        .current
        .iter()
        .find(|a| a.scene_id == id)
        .and_then(|a| a.instance_id.clone());
    // Not in `set`: nothing changes for it.
    let to = match decision.set.iter().find(|a| a.scene_id == id) {
        Some(a) => a.instance_id.clone(),
        None => from.clone(),
    }
    .ok_or_else(|| {
        api_error(
            StatusCode::CONFLICT,
            "no instance can run the scene",
            vec![],
        )
    })?;
    if !request.dry_run {
        let target = serde_json::to_value(&request.target)
            .map_err(|e| crate::modules::api_error::internal("the target didn't serialize", e))?;
        let order = MoveOrder {
            order_id: ulid::Ulid::generate().to_string(),
            scene_id: id.clone(),
            target,
        };
        b.order_move(&order, pinning).await.map_err(unavailable)?;
        (state.changed)();
    }
    let moves = from.as_ref() != Some(&to) && from.is_some();
    Ok(Json(Ordered {
        drains: moves && needs.mobility.mobility != Mobility::Lossless,
        warnings: if moves { losses(&needs) } else { vec![] },
        scene_id: id,
        from,
        to,
        pinned: pinning != Pinning::None,
        held: pinning == Pinning::Held,
        dry_run: request.dry_run,
    }))
}

/// A scene unpinned.
#[derive(Serialize, utoipa::ToSchema, Debug)]
pub(crate) struct Unpinned {
    pub scene_id: String,
    /// It was pinned.
    pub was_pinned: bool,
}

#[utoipa::path(
    delete,
    path = "/scenes/by-id/{id}/pin",
    operation_id = "cluster-unpin-scene",
    summary = "Unpin a scene",
    description = "The scene stays where it runs; from now on it's placed and rebalanced as any other. A scene that isn't pinned stays as it is.",
    params(("id" = String, Path, description = "The scene's id")),
    responses(
        (status = 200, description = "Unpinned", body = Unpinned),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn unpin_scene(
    State(state): State<ClusterState>,
    Path(id): Path<String>,
) -> Result<Json<Unpinned>, ApiError> {
    let gone = state.backbone()?.unpin(&id).await.map_err(unavailable)?;
    if gone.is_some() {
        (state.changed)();
    }
    Ok(Json(Unpinned {
        scene_id: id,
        was_pinned: gone.is_some(),
    }))
}

/// A rebalancing pass asked for.
#[derive(Deserialize, utoipa::IntoParams, Debug)]
#[into_params(parameter_in = Query)]
pub(crate) struct RebalanceParams {
    /// Only work the moves out.
    #[serde(default)]
    pub dry_run: bool,
}

/// What a rebalancing pass does, as things are now.
#[derive(Serialize, utoipa::ToSchema, Debug)]
pub(crate) struct RebalancePass {
    /// The moves (none: the loads are within the threshold already, or
    /// nothing that may move helps).
    pub moves: Vec<Move>,
    pub imbalance: Option<super::assign::Imbalance>,
    pub threshold: f64,
    pub dry_run: bool,
    /// The names of the scenes moved, by id.
    pub scene_names: BTreeMap<String, String>,
}

#[utoipa::path(
    post,
    path = "/rebalance",
    operation_id = "cluster-rebalance-now",
    summary = "Rebalance now",
    description = "One rebalancing pass out of turn, whatever the mode: it doesn't wait for the imbalance to last (`sustain`), moves recently placed scenes too (`cooldown`) and makes as many moves as it takes (`max_moves`) to bring the loads within `threshold` of each other. Otherwise it's rebalancing as ever: scenes whose move would lose something stay, pinned ones stay within their pin, and a move whose drain runs out of time is given up. `dry_run=true`: only answers the moves. The assigner works the pass out itself when it makes it, so it may differ from this answer if loads or instances changed meanwhile.",
    params(RebalanceParams),
    responses(
        (status = 200, description = "The moves", body = RebalancePass),
        (status = 409, description = "Cluster mode is off", body = ErrorBody),
        (status = 503, description = "The cluster database doesn't answer", body = ErrorBody),
    )
)]
async fn rebalance_now(
    State(state): State<ClusterState>,
    Query(params): Query<RebalanceParams>,
) -> Result<Json<RebalancePass>, ApiError> {
    let b = state.backbone()?;
    let decision = Planning::read(&state)
        .await?
        .plan(&Rebalance::out_of_band(state.threshold));
    if !params.dry_run {
        b.order_rebalance(&ulid::Ulid::generate().to_string())
            .await
            .map_err(unavailable)?;
        (state.changed)();
    }
    Ok(Json(RebalancePass {
        scene_names: names_of(&state, scenes_of(decision.moves.iter())).await,
        moves: decision.moves,
        imbalance: decision.imbalance,
        threshold: state.threshold,
        dry_run: params.dry_run,
    }))
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Cluster",
        description = "The cluster's instances, placements, issues and locations (cluster mode)"
    ),
    paths(
        instances,
        super::api_instance::instance,
        super::api_instance::stream,
        placements,
        locations,
        rebalance,
        stream,
        issues,
        close_issue,
        drain,
        undrain,
        refresh_instance,
        refresh_scene,
        set_taints,
        clear_taints,
        move_scene,
        unpin_scene,
        rebalance_now
    ),
    components(schemas(
        Instances,
        Instance,
        InstanceView,
        MemberRow,
        IssueRow,
        Holder,
        Status,
        Drained,
        Refreshed,
        Tainted,
        TaintsRequest,
        ErrorBody,
        Placements,
        Placement,
        Issues,
        ClosedIssue,
        Locations,
        PageOf,
        super::backbone::LocationRow,
        InstanceLoad,
        Load,
        super::balance::Dimension,
        RebalanceView,
        RebalanceState,
        Move,
        MoveRequest,
        Target,
        Ordered,
        Unpinned,
        RebalancePass,
        super::assign::Imbalance,
        super::config::RebalanceMode
    ))
)]
pub(crate) struct Api;

pub(crate) fn router(state: ClusterState) -> Router {
    Router::new()
        .route("/cluster/instances", get(instances))
        .route("/cluster/stream", get(stream))
        .route(
            "/cluster/instances/by-id/{id}",
            get(super::api_instance::instance),
        )
        .route(
            "/cluster/instances/by-id/{id}/stream",
            get(super::api_instance::stream),
        )
        .route("/cluster/report", post(super::status::answer))
        .route("/cluster/issues", get(issues))
        .route("/cluster/issues/by-id/{id}/close", post(close_issue))
        .route("/cluster/placements", get(placements))
        .route("/cluster/locations", get(locations))
        .route("/cluster/rebalance", get(rebalance).post(rebalance_now))
        .route("/cluster/scenes/by-id/{id}/move", post(move_scene))
        .route("/cluster/scenes/by-id/{id}/pin", delete(unpin_scene))
        .route("/cluster/scenes/by-id/{id}/refresh", post(refresh_scene))
        .route(
            "/cluster/instances/by-id/{id}/refresh",
            post(refresh_instance),
        )
        .route(
            "/cluster/instances/by-id/{id}/taints",
            put(set_taints).delete(clear_taints),
        )
        .route(
            "/cluster/instances/by-id/{id}/drain",
            post(drain).delete(undrain),
        )
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::cluster::backbone::tests::{TTL, backbones, member};
    use crate::modules::cluster::runtime::MemberState;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    async fn get(state: ClusterState, path: &str) -> (StatusCode, Value) {
        let res = router(state)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn send(state: ClusterState, method: Method, path: &str) -> (StatusCode, Value) {
        let res = router(state)
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn instances_are_drained_and_undrained() {
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            b.acquire(&format!("{SCENE_PREFIX}s1/0-1"), "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            let state = ClusterState {
                backbone: Some(b.clone()),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names: no_names,
                needs: no_needs,
                reports: no_reports,
                threshold: 0.2,
                sustain: std::time::Duration::ZERO,
            };
            let path = "/cluster/instances/by-id/a/drain";
            let (status, body) = send(state.clone(), Method::POST, path).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["state"], "draining", "{label}");
            assert_eq!(body["scenes"], 1, "{label}");
            assert_eq!(
                b.members(TTL * 50).await.unwrap()[0].state,
                "draining",
                "{label}"
            );
            let (status, body) = send(state.clone(), Method::DELETE, path).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["state"], "active", "{label}");
            let (status, _) =
                send(state, Method::POST, "/cluster/instances/by-id/nobody/drain").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
        }
    }

    /// The stream sends the instances, again and again, and ends when the
    /// server stops; off, it's refused.
    #[tokio::test]
    async fn the_stream_sends_the_instances() {
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            let stopping = tokio_util::sync::CancellationToken::new();
            let state = ClusterState {
                backbone: Some(b.clone()),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: stopping.clone(),
                interval: std::time::Duration::from_millis(50),
                names: no_names,
                needs: no_needs,
                reports: no_reports,
                threshold: 0.2,
                sustain: std::time::Duration::ZERO,
            };
            let res = router(state)
                .oneshot(Request::get("/cluster/stream").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{label}");
            let mut body = res.into_body().into_data_stream();
            let mut seen = String::new();
            while seen.matches("event: instances").count() < 2 || !seen.contains("event: issues") {
                use futures_util::StreamExt;
                let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), body.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                seen.push_str(&String::from_utf8_lossy(&chunk));
            }
            assert!(seen.contains("\"id\":\"a\""), "{label}: {seen}");
            assert!(seen.contains("event: placements"), "{label}: {seen}");
            stopping.cancel();
            use futures_util::StreamExt;
            let end = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while body.next().await.is_some() {}
            })
            .await;
            assert!(end.is_ok(), "{label}: ended with the server");
        }
        let off = ClusterState {
            backbone: None,
            status: || None,
            lease_ttl: TTL,
            changed: || {},
            stopping: Default::default(),
            interval: std::time::Duration::from_millis(50),
            names: no_names,
            needs: no_needs,
            reports: no_reports,
            threshold: 0.2,
            sustain: std::time::Duration::ZERO,
        };
        let (status, _) = get(off, "/cluster/stream").await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    fn me() -> Option<Status> {
        Some(Status {
            instance_id: "a".into(),
            incarnation: "a1".into(),
            state: MemberState::Active,
            backbone_ok: true,
            assigner: true,
            assigner_epoch: Some(1),
            scenes: 0,
            members_alive: 2,
            waiting_on: None,
        })
    }

    #[tokio::test]
    async fn off_is_a_conflict() {
        let state = ClusterState {
            backbone: None,
            status: || None,
            lease_ttl: TTL,
            changed: || {},
            stopping: Default::default(),
            interval: std::time::Duration::from_millis(50),
            names: no_names,
            needs: no_needs,
            reports: no_reports,
            threshold: 0.2,
            sustain: std::time::Duration::ZERO,
        };
        assert_eq!(
            get(state.clone(), "/cluster/instances").await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            get(state.clone(), "/cluster/issues").await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(state, Method::POST, "/cluster/instances/by-id/a/drain")
                .await
                .0,
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn instances_carry_their_issues() {
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            b.join(&member("b", "b1"), TTL * 50).await.unwrap();
            b.acquire(ASSIGNER, "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            b.report("b", "b1", "lease_lost", "lost x").await.unwrap();
            b.report("c", "c1", "duplicate_id", "waiting")
                .await
                .unwrap();
            let state = ClusterState {
                backbone: Some(b),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names: no_names,
                needs: no_needs,
                reports: no_reports,
                threshold: 0.2,
                sustain: std::time::Duration::ZERO,
            };
            let (status, body) = get(state.clone(), "/cluster/instances").await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(body["self"]["instance_id"], "a", "{label}");
            assert_eq!(body["assigner"]["owner"], "a", "{label}");
            let list = body["instances"].as_array().unwrap();
            assert_eq!(list.len(), 2, "{label}");
            assert_eq!(list[0]["id"], "a", "{label}");
            assert_eq!(list[0]["assigner"], true, "{label}");
            assert_eq!(list[0]["alive"], true, "{label}");
            assert_eq!(list[0]["issues"], serde_json::json!([]), "{label}");
            assert_eq!(list[1]["issues"][0]["kind"], "lease_lost", "{label}");
            assert_eq!(body["total"], 2, "{label}");
            // A page, and a search.
            let (_, body) = get(state.clone(), "/cluster/instances?offset=1&limit=1").await;
            assert_eq!(body["instances"][0]["id"], "b", "{label}: {body}");
            assert_eq!(
                (body["total"].clone(), body["offset"].clone()),
                (json!(2), json!(1))
            );
            let (_, body) = get(state.clone(), "/cluster/instances?q=ASSIGNER").await;
            assert_eq!(body["instances"].as_array().unwrap().len(), 1, "{label}");
            assert_eq!(body["instances"][0]["id"], "a", "{label}");
            // Issues of every instance (one never joined, too), paged.
            let (status, body) = get(state.clone(), "/cluster/issues?open=false&limit=1").await;
            assert_eq!(status, StatusCode::OK, "{label}");
            assert_eq!(body["issues"].as_array().unwrap().len(), 1, "{label}");
            assert_eq!(body["total"], 2, "{label}");
            let (_, body) = get(state.clone(), "/cluster/issues?q=waiting").await;
            assert_eq!(body["issues"][0]["instance_id"], "c", "{label}: {body}");
            assert_eq!(body["total"], 1, "{label}");
            // Closed by hand: gone from the open ones; a second close is a 404.
            let id = body["issues"][0]["id"].as_i64().unwrap();
            let path = format!("/cluster/issues/by-id/{id}/close");
            let (status, body) = send(state.clone(), Method::POST, &path).await;
            assert_eq!(
                (status, body["id"].as_i64()),
                (StatusCode::OK, Some(id)),
                "{label}"
            );
            let (_, body) = get(state.clone(), "/cluster/issues").await;
            assert_eq!(body["total"], 1, "{label}: {body}");
            assert_eq!(body["issues"][0]["kind"], "lease_lost", "{label}");
            let (status, _) = send(state, Method::POST, &path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
        }
    }

    /// Placements: assigned scenes (nowhere first) and scenes only still
    /// leased, with who runs them; their names; paged and searched; each
    /// instance's counts.
    /// An instance's load: the loads of the scenes it runs against the
    /// capacity it advertises; none without one.
    #[tokio::test]
    async fn instances_carry_their_load() {
        fn names(_: Vec<String>) -> BoxFuture<'static, HashMap<String, SceneLabel>> {
            Box::pin(async { HashMap::new() })
        }
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            b.join(&member("b", "b1"), TTL * 50).await.unwrap();
            let capacity = json!({"capacity": {"cores": 2.0, "memory_bytes": 4000,
                "events_per_second": 1000.0, "bytes_per_second": 1.0e6, "max_scenes": 4}});
            b.set_capabilities("a", "a1", &capacity).await.unwrap();
            for scene in ["s1", "s2"] {
                b.acquire(&format!("{SCENE_PREFIX}{scene}/0-1"), "a", "a1", TTL * 50)
                    .await
                    .unwrap()
                    .unwrap();
            }
            b.put_loads(&[(
                "s1".into(),
                json!({"nodes": 3, "events_per_second": 300.0, "cpu_cores": 1.0, "memory_bytes": 1000}),
            )])
            .await
            .unwrap();
            let state = ClusterState {
                backbone: Some(b),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names,
                needs: no_needs,
                reports: no_reports,
                threshold: 0.2,
                sustain: std::time::Duration::ZERO,
            };
            let (status, body) = get(state, "/cluster/instances").await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            let of = |id: &str| {
                body["instances"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|i| i["id"] == json!(id))
                    .unwrap()["load"]
                    .clone()
            };
            let a = of("a");
            assert_eq!(a["scenes"], 2, "{label}: {a:#}");
            assert_eq!(a["total"]["nodes"], 3.0, "{label}");
            assert_eq!(a["shares"]["cpu"], 0.5, "{label}");
            assert_eq!(a["shares"]["scenes"], 0.5, "{label}");
            assert_eq!(a["shares"]["events"], 0.3, "{label}");
            assert_eq!(a["shares"]["memory"], 0.25, "{label}");
            assert_eq!(
                (a["dominant"].clone(), a["dimension"].clone()),
                (json!(0.5), json!("scenes")),
                "{label}"
            );
            assert_eq!(of("b"), Value::Null, "{label}: advertises no capacity");
        }
    }

    #[tokio::test]
    async fn placements_are_paged_with_their_runners() {
        fn names(ids: Vec<String>) -> BoxFuture<'static, HashMap<String, SceneLabel>> {
            Box::pin(async move {
                ids.into_iter()
                    .map(|id| {
                        // s3 keeps state in a node folder, not allowed to lose it.
                        let mobility = (id == "s3").then(|| {
                            crate::modules::scene::mobility::scene(vec![
                                crate::modules::scene::mobility::NodeMobility {
                                    node_id: "n".into(),
                                    name: None,
                                    mobility: Mobility::Lossy,
                                    reasons: vec!["its state in its node folder".into()],
                                    allowed: false,
                                },
                            ])
                        });
                        let label = SceneLabel {
                            name: format!("Scene {id}"),
                            mobility,
                            mode: Default::default(),
                        };
                        (id, label)
                    })
                    .collect()
            })
        }
        for (label, b) in backbones().await {
            b.join(&member("a", "a1"), TTL * 50).await.unwrap();
            let lease = b
                .acquire(ASSIGNER, "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            let row = |scene: &str, on: Option<&str>| Assignment {
                scene_id: scene.into(),
                instance_id: on.map(String::from),
                problem: on.is_none().then(|| "no instance has a camera".into()),
                assign_time: None,
                ..Default::default()
            };
            b.assign(
                ASSIGNER,
                "a",
                "a1",
                lease.epoch,
                &[row("s1", Some("a")), row("s2", None), row("s3", Some("a"))],
                &[],
            )
            .await
            .unwrap()
            .unwrap();
            for scene in ["s1", "s4"] {
                b.acquire(&format!("{SCENE_PREFIX}{scene}/0-1"), "a", "a1", TTL * 50)
                    .await
                    .unwrap()
                    .unwrap();
            }
            let state = ClusterState {
                backbone: Some(b),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names,
                needs: no_needs,
                reports: no_reports,
                threshold: 0.2,
                sustain: std::time::Duration::ZERO,
            };
            let (status, body) = get(state.clone(), "/cluster/placements").await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            let rows: Vec<_> = body["placements"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    (
                        p["scene_id"].as_str().unwrap().to_string(),
                        p["assigned"].as_bool().unwrap(),
                        p["instance_id"].as_str().map(String::from),
                        p["running_on"].as_str().map(String::from),
                    )
                })
                .collect();
            let s = |v: &str| Some(v.to_string());
            assert_eq!(
                rows,
                [
                    ("s2".into(), true, None, None),
                    ("s1".into(), true, s("a"), s("a")),
                    ("s3".into(), true, s("a"), None),
                    ("s4".into(), false, None, s("a")),
                ],
                "{label}"
            );
            assert_eq!(body["placements"][0]["scene_name"], "Scene s2", "{label}");
            assert_eq!(
                body["placements"][0]["problem"], "no instance has a camera",
                "{label}"
            );
            let (_, body) = get(state.clone(), "/cluster/placements?offset=1&limit=2").await;
            assert_eq!(body["placements"][0]["scene_id"], "s1", "{label}");
            assert_eq!(
                (body["total"].clone(), body["limit"].clone()),
                (json!(4), json!(2))
            );
            // Searched by name, by what's going on.
            let (_, body) = get(state.clone(), "/cluster/placements?q=scene%20S3").await;
            assert_eq!(body["placements"][0]["scene_id"], "s3", "{label}: {body}");
            assert_eq!(body["total"], 1, "{label}");
            let (_, body) = get(state.clone(), "/cluster/placements?q=stopping").await;
            assert_eq!(body["placements"][0]["scene_id"], "s4", "{label}");
            // And by what a move would lose.
            let (_, body) = get(state.clone(), "/cluster/placements?q=not%20rebalanced").await;
            assert_eq!(body["total"], 1, "{label}: {body}");
            assert_eq!(body["placements"][0]["scene_id"], "s3", "{label}");
            assert_eq!(
                body["placements"][0]["mobility"]["mobility"], "lossy",
                "{label}"
            );
            assert_eq!(
                body["placements"][0]["mobility"]["may_rebalance"], false,
                "{label}"
            );
            let (_, body) = get(state.clone(), "/cluster/placements?q=camera").await;
            assert_eq!(body["placements"][0]["scene_id"], "s2", "{label}");
            // The instance's counts.
            let (_, body) = get(state, "/cluster/instances").await;
            assert_eq!(
                (
                    body["instances"][0]["scenes_assigned"].clone(),
                    body["instances"][0]["scenes_running"].clone()
                ),
                (json!(2), json!(2)),
                "{label}"
            );
        }
    }

    async fn post_json(state: ClusterState, path: &str, body: Value) -> (StatusCode, Value) {
        let res = router(state)
            .oneshot(
                Request::post(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// Orders are checked as the assigner would carry them out, then
    /// recorded; a dry run records nothing.
    #[tokio::test]
    async fn scenes_are_ordered_moved_and_unpinned() {
        fn names(ids: Vec<String>) -> BoxFuture<'static, HashMap<String, SceneLabel>> {
            Box::pin(async move {
                ids.into_iter()
                    .filter(|id| id == "off")
                    .map(|id| {
                        let label = SceneLabel {
                            name: id.clone(),
                            mobility: None,
                            mode: Default::default(),
                        };
                        (id, label)
                    })
                    .collect()
            })
        }
        fn needs() -> BoxFuture<'static, Result<Vec<Needs>, String>> {
            Box::pin(async {
                Ok(vec![Needs {
                    scene_id: "s1".into(),
                    nodes: 1,
                    mobility: crate::modules::scene::mobility::scene(vec![
                        crate::modules::scene::mobility::NodeMobility {
                            node_id: "n".into(),
                            name: Some("Counter".into()),
                            mobility: Mobility::Lossy,
                            reasons: vec!["its state in its node folder".into()],
                            allowed: false,
                        },
                    ]),
                    ..Needs::default()
                }])
            })
        }
        for (label, b) in backbones().await {
            for (id, zone) in [("a", "x"), ("b", "y")] {
                let caps = json!({"os": "linux", "arch": "x86_64", "labels": {"zone": zone}});
                let m = crate::modules::cluster::backbone::Member {
                    capabilities: caps,
                    ..member(id, &format!("{id}1"))
                };
                b.join(&m, TTL * 50).await.unwrap();
            }
            let lease = b
                .acquire(ASSIGNER, "a", "a1", TTL * 50)
                .await
                .unwrap()
                .unwrap();
            let row = Assignment {
                scene_id: "s1".into(),
                instance_id: Some("a".into()),
                ..Default::default()
            };
            b.assign(ASSIGNER, "a", "a1", lease.epoch, &[row], &[])
                .await
                .unwrap()
                .unwrap();
            let state = ClusterState {
                backbone: Some(b.clone()),
                status: me,
                lease_ttl: TTL * 50,
                changed: || {},
                stopping: Default::default(),
                interval: std::time::Duration::from_millis(50),
                names,
                needs,
                reports: no_reports,
                threshold: 0.2,
                sustain: std::time::Duration::ZERO,
            };
            let path = "/cluster/scenes/by-id/s1/move";
            let to_b = json!({"target": {"instance": "b"}, "pin": true, "dry_run": true});
            let (status, body) = post_json(state.clone(), path, to_b).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(
                (&body["from"], &body["to"], &body["drains"]),
                (&json!("a"), &json!("b"), &json!(true)),
                "{label}"
            );
            assert!(
                body["warnings"][0].as_str().unwrap().contains("Counter"),
                "{label}: {body}"
            );
            assert!(b.move_orders().await.unwrap().is_empty(), "{label}: dry");
            // A group, for real.
            let group = json!({"requires": {"labels": {"zone": "y"}}});
            let (status, body) = post_json(
                state.clone(),
                path,
                json!({"target": group.clone(), "pin": true}),
            )
            .await;
            assert_eq!((status, &body["to"]), (StatusCode::OK, &json!("b")));
            let orders = b.move_orders().await.unwrap();
            assert_eq!(orders.len(), 1, "{label}");
            assert_eq!(orders[0].target, group, "{label}");
            let (_, body) = get(state.clone(), "/cluster/placements?q=pinned").await;
            assert_eq!(body["placements"][0]["pin"], group, "{label}: {body}");
            // Refused: no such instance, not a target, unknown, disabled.
            for (path, target, want) in [
                (path, json!({"instance": "c"}), StatusCode::CONFLICT),
                (path, json!({}), StatusCode::UNPROCESSABLE_ENTITY),
                (
                    path,
                    json!({"requires": {}}),
                    StatusCode::UNPROCESSABLE_ENTITY,
                ),
                (
                    "/cluster/scenes/by-id/nobody/move",
                    json!({"instance": "b"}),
                    StatusCode::NOT_FOUND,
                ),
                (
                    "/cluster/scenes/by-id/off/move",
                    json!({"instance": "b"}),
                    StatusCode::CONFLICT,
                ),
            ] {
                let (status, body) =
                    post_json(state.clone(), path, json!({"target": target})).await;
                assert_eq!(status, want, "{label}: {path} {target}: {body}");
            }
            let pin = "/cluster/scenes/by-id/s1/pin";
            for was in [true, false] {
                let (status, body) = send(state.clone(), Method::DELETE, pin).await;
                assert_eq!(status, StatusCode::OK, "{label}");
                assert_eq!(body["was_pinned"], was, "{label}");
            }
            // A rebalancing pass: recorded unless it's a dry run.
            let (status, body) = send(
                state.clone(),
                Method::POST,
                "/cluster/rebalance?dry_run=true",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            assert_eq!(b.rebalance_order().await.unwrap(), None, "{label}");
            let (status, _) = send(state, Method::POST, "/cluster/rebalance").await;
            assert_eq!(status, StatusCode::OK, "{label}");
            assert!(b.rebalance_order().await.unwrap().is_some(), "{label}");
        }
    }
}
