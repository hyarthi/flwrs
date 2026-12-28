//! The cluster's merged status. Each instance writes its director's
//! overview to the cluster database every [`REPORT_EVERY`] ([`report`]),
//! its scenes in rows of their own, only those whose figures changed since
//! it last wrote them ([`split`]): what's idle costs nothing;
//! the others read the rows ([`reports`]: a couple of seconds' worth shared
//! by every reader here), so reading costs the
//! same however many look. What's shown may be that much behind;
//! [`refresh`] asks an instance over the internal channel to write its row
//! at once (`POST /api/cluster/report`, answered only to a forwarded call).
//! An instance that's gone keeps its last row until it's pruned, shown
//! stale.

use super::backbone::{SceneReports, StatusReport};
use super::runtime::{MemberState, Runtime};
use crate::modules::director::handle::{InstanceOverview, Overview, SceneState, SceneSummary};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How often an instance writes its overview.
pub(crate) const REPORT_EVERY: Duration = Duration::from_secs(10);

/// A report older than this (three missed writes) is shown as stale.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(3 * REPORT_EVERY.as_secs());

/// How long a report's write or read, or a peer's answer, may take.
const TIMEOUT: Duration = Duration::from_secs(2);

/// The rows read are shared by every reader here for this long.
const FRESH: Duration = Duration::from_secs(2);

/// Where an instance writes its overview at once, for another.
pub(crate) const REPORT_PATH: &str = "/api/cluster/report";

/// An instance's answer at [`REPORT_PATH`]: written, at this time.
#[derive(Serialize, Deserialize)]
pub(crate) struct Answer {
    pub incarnation: String,
    /// When it was taken (Unix ms, its clock).
    pub time_ms: i64,
}

/// Asks this instance's writer for a write now.
static WRITE_NOW: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Writes this instance's overview to the cluster database while it's
/// joined, until `shutdown`: every [`REPORT_EVERY`], and at once when
/// [`write_now`] asks.
pub(crate) fn report(rt: &'static Runtime, shutdown: CancellationToken) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(REPORT_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
                () = WRITE_NOW.notified() => {}
            }
            if let Err(err) = write(rt).await {
                log::debug!("Cluster mode: writing the status report: {err}");
            }
        }
    });
}

/// This instance's overview written now (a member only).
async fn write(rt: &Runtime) -> Result<Answer, String> {
    let mut written = WRITTEN.lock().await;
    let status = rt.status();
    if !matches!(status.state, MemberState::Active | MemberState::Draining) {
        return Err("not an active member".into());
    }
    let director = crate::modules::director::handle();
    let overview = tokio::time::timeout(TIMEOUT, director.overview())
        .await
        .map_err(|_| "the director didn't answer in time".to_string())?
        .map_err(|e| format!("director: {e}"))?;
    let me = &rt.settings().instance_id;
    // Taken: a write that fails or is cut off leaves it unknown what's
    // stored, so the next one is whole.
    let mut before = written
        .take()
        .filter(|w| w.incarnation == status.incarnation)
        .map(|w| w.scenes);
    loop {
        let (report, scenes) = split(&overview, before.as_ref());
        let write = rt
            .backbone()
            .report_status(me, &status.incarnation, &report, &scenes);
        let ours = tokio::time::timeout(TIMEOUT, write)
            .await
            .map_err(|_| "the write took too long".to_string())?
            .map_err(|e| e.to_string())?;
        if ours {
            let mut stored = before.unwrap_or_default();
            for id in &scenes.remove {
                stored.remove(id);
            }
            let set: BTreeSet<&str> = scenes.set.iter().map(|(id, _)| id.as_str()).collect();
            for s in &overview.scenes {
                if set.contains(s.scene_id.as_str()) {
                    stored.insert(s.scene_id.clone(), s.clone());
                }
            }
            *written = Some(Written {
                incarnation: status.incarnation.clone(),
                scenes: stored,
            });
            break;
        }
        // Another incarnation's rows, or none: whole, once.
        if before.take().is_none() {
            return Err("the report wasn't taken".into());
        }
    }
    Ok(Answer {
        incarnation: status.incarnation,
        time_ms: chrono::Utc::now().timestamp_millis(),
    })
}

/// The scenes this instance has stored, as it wrote them (what the next
/// report is compared with). `None`: not known, the next one is whole.
struct Written {
    incarnation: String,
    scenes: BTreeMap<String, SceneSummary>,
}

/// Held for a whole write: reports go one at a time.
static WRITTEN: tokio::sync::Mutex<Option<Written>> = tokio::sync::Mutex::const_new(None);

/// How much a scene's CPU or memory must have moved (relatively) to be
/// written for that alone: idle plugins' figures never quite stand still.
const USAGE_MOVED: f64 = 0.1;

/// Whether `now` is worth writing over `was`: anything differs, CPU and
/// memory by more than [`USAGE_MOVED`] (or appearing or going).
fn moved(was: &SceneSummary, now: &SceneSummary) -> bool {
    let apart = |a: f64, b: f64, least: f64| {
        let diff = (a - b).abs();
        diff > least && diff > USAGE_MOVED * a.max(b)
    };
    apart(was.cpu_cores, now.cpu_cores, 0.01)
        || apart(was.memory_bytes as f64, now.memory_bytes as f64, 0.0)
        || SceneSummary {
            cpu_cores: was.cpu_cores,
            memory_bytes: was.memory_bytes,
            ..now.clone()
        } != *was
}

/// An overview as it's stored: without its scenes, and what changed of
/// them since `written` (`None`: all of them).
pub(crate) fn split(
    overview: &Overview,
    written: Option<&BTreeMap<String, SceneSummary>>,
) -> (serde_json::Value, SceneReports) {
    let rest = Overview {
        scenes: vec![],
        ..overview.clone()
    };
    let changed = overview.scenes.iter().filter(|s| {
        written
            .and_then(|w| w.get(&s.scene_id))
            .is_none_or(|was| moved(was, s))
    });
    let here: BTreeSet<&str> = overview
        .scenes
        .iter()
        .map(|s| s.scene_id.as_str())
        .collect();
    let scenes = SceneReports {
        whole: written.is_none(),
        set: changed
            .filter_map(|s| Some((s.scene_id.clone(), serde_json::to_value(s).ok()?)))
            .collect(),
        remove: written
            .into_iter()
            .flat_map(BTreeMap::keys)
            .filter(|id| !here.contains(id.as_str()))
            .cloned()
            .collect(),
    };
    (serde_json::to_value(rest).unwrap_or_default(), scenes)
}

struct Cache {
    taken: Option<tokio::time::Instant>,
    rows: Vec<StatusReport>,
}

static CACHE: tokio::sync::Mutex<Cache> = tokio::sync::Mutex::const_new(Cache {
    taken: None,
    rows: vec![],
});

/// Every live instance's overview, as it last wrote it, this instance's
/// own fresh: read from the cluster database, shared by every caller for
/// [`FRESH`] (`age_ms`: stale past [`STALE_AFTER`]). One that never wrote
/// is left out.
pub(crate) async fn reports(rt: &Runtime) -> Vec<StatusReport> {
    let live: BTreeSet<String> = rt.view().members.into_iter().map(|(id, _)| id).collect();
    let me = rt.settings().instance_id.clone();
    let mut out: Vec<StatusReport> = stored(rt)
        .await
        .into_iter()
        .filter(|r| r.instance_id != me && live.contains(&r.instance_id))
        .collect();
    if let Some(own) = own(rt).await {
        out.push(own);
    }
    out
}

/// Every row, as last read (gone instances' too).
pub(crate) async fn stored(rt: &Runtime) -> Vec<StatusReport> {
    let mut cache = CACHE.lock().await;
    if cache.taken.is_none_or(|t| t.elapsed() >= FRESH) {
        let read = tokio::time::timeout(TIMEOUT, rt.backbone().status_reports()).await;
        match read {
            Ok(Ok(rows)) => {
                cache.rows = rows;
                cache.taken = Some(tokio::time::Instant::now());
            }
            // The last rows, aging (their `age_ms` as they were read).
            Ok(Err(err)) => log::debug!("Cluster mode: reading the status reports: {err}"),
            Err(_) => log::debug!("Cluster mode: reading the status reports took too long"),
        }
    }
    let since = cache.taken.map_or(0, |t| t.elapsed().as_millis() as i64);
    cache
        .rows
        .iter()
        .cloned()
        .map(|mut r| {
            r.age_ms += since;
            r
        })
        .collect()
}

/// This instance's own overview, now.
async fn own(rt: &Runtime) -> Option<StatusReport> {
    let director = crate::modules::director::handle();
    let overview = tokio::time::timeout(TIMEOUT, director.overview())
        .await
        .ok()?
        .ok()?;
    Some(StatusReport {
        instance_id: rt.settings().instance_id.clone(),
        incarnation: rt.status().incarnation,
        report: serde_json::to_value(&overview).ok()?,
        age_ms: 0,
        time_ms: chrono::Utc::now().timestamp_millis(),
    })
}

/// Has these instances write their overviews now (this one directly, the
/// others over the internal channel, in parallel), then reads the rows
/// again at the next [`reports`]. The instances that couldn't, with why.
pub(crate) async fn refresh(rt: &Runtime, ids: &BTreeSet<String>) -> BTreeMap<String, String> {
    let me = rt.settings().instance_id.clone();
    let view = rt.view();
    let asked = ids.iter().map(|id| {
        let address = view
            .addresses
            .get(id)
            .and_then(|a| a.get("internal"))
            .and_then(|a| a.as_str())
            .and_then(super::redirect::parse_address);
        let me = &me;
        async move {
            if id == me {
                return (id.clone(), write(rt).await.map(drop));
            }
            let Some(address) = address else {
                return (id.clone(), Err("not a live instance".to_string()));
            };
            let peer = super::forward::Peer {
                instance_id: id.clone(),
                address,
            };
            let asked = tokio::time::timeout(
                TIMEOUT * 2,
                super::forward::call_json(&peer, axum::http::Method::POST, REPORT_PATH),
            );
            let result = match asked.await {
                Ok(Ok((status, _))) if status.is_success() => Ok(()),
                Ok(Ok((status, body))) => Err(format!(
                    "{status}: {}",
                    body.get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("refused")
                )),
                Ok(Err(err)) => Err(err.to_string()),
                Err(_) => Err("no answer in time".to_string()),
            };
            (id.clone(), result)
        }
    });
    let results = futures_util::future::join_all(asked).await;
    CACHE.lock().await.taken = None;
    results
        .into_iter()
        .filter_map(|(id, r)| r.err().map(|e| (id, e)))
        .collect()
}

/// `POST /api/cluster/report`: this instance's overview written now, for
/// another instance of the cluster (403 to anyone else; not in the API's
/// documentation).
pub(crate) async fn answer(
    forwarded: Option<axum::Extension<super::forward::Forwarded>>,
) -> Result<axum::Json<Answer>, crate::modules::api_error::ApiError> {
    use crate::modules::api_error::api_error;
    use axum::http::StatusCode;
    if forwarded.is_none() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "only another instance of the cluster may ask for this",
            vec![],
        ));
    }
    let rt = super::runtime()
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "cluster mode is off", vec![]))?;
    write(rt)
        .await
        .map(axum::Json)
        .map_err(|e| api_error(StatusCode::SERVICE_UNAVAILABLE, e, vec![]))
}

/// The cluster's overview from this instance's `local` one: the other live
/// instances' overviews merged in (as [`reports`] has them).
pub(crate) async fn merged(rt: &Runtime, local: Overview) -> Overview {
    let reports = reports(rt).await;
    let live: BTreeSet<String> = rt.view().members.into_iter().map(|(id, _)| id).collect();
    let now = chrono::Utc::now().timestamp_millis();
    merge(&rt.settings().instance_id, local, reports, &live, now)
}

/// A partitioned scene's slots on each live instance running it, as
/// [`reports`] has them.
pub(crate) async fn scene_slots(
    rt: &Runtime,
    scene_id: &str,
) -> Vec<crate::modules::director::handle::SlotHost> {
    let reports = reports(rt).await;
    let live: BTreeSet<String> = rt.view().members.into_iter().map(|(id, _)| id).collect();
    slot_hosts(scene_id, reports, &live)
}

/// [`scene_slots`]' rule, pure.
pub(crate) fn slot_hosts(
    scene_id: &str,
    reports: Vec<StatusReport>,
    live: &BTreeSet<String>,
) -> Vec<crate::modules::director::handle::SlotHost> {
    let stale_after = STALE_AFTER.as_millis() as i64;
    let mut out = vec![];
    for report in reports {
        if !live.contains(&report.instance_id) {
            continue;
        }
        let Ok(overview) = serde_json::from_value::<Overview>(report.report) else {
            continue;
        };
        let figures = overview
            .scenes
            .into_iter()
            .filter(|s| s.scene_id == scene_id && s.state != SceneState::Stopped)
            .find_map(|s| s.slots);
        if let Some(figures) = figures.filter(|f| !f.held.is_empty()) {
            out.push(crate::modules::director::handle::SlotHost {
                instance_id: Some(report.instance_id),
                sample_time: report.time_ms,
                stale: report.age_ms > stale_after,
                figures,
            });
        }
    }
    out.sort_by(|a, b| a.figures.held[0].range.cmp(&b.figures.held[0].range));
    out
}

/// `id`'s part of a cluster's overview, from what it reported `age_ms` ago.
pub(crate) fn instance_overview(id: &str, age_ms: i64, overview: &Overview) -> InstanceOverview {
    InstanceOverview {
        instance_id: id.to_string(),
        age_ms,
        stale: age_ms > STALE_AFTER.as_millis() as i64,
        hub_address: overview.hub_address.clone(),
        hub_connections: overview.hub_connections.clone(),
        queued_memory: overview.queued_memory.clone(),
        spill_memory: overview.spill_memory.clone(),
        spill_disk: overview.spill_disk.clone(),
        process: overview.process,
        scenes: overview
            .scenes
            .iter()
            .filter(|s| s.state != SceneState::Stopped)
            .count(),
    }
}

/// [`merged`]'s rule, pure: `me`'s `local` overview (fresh) and the
/// reports of the other `live` instances. A scene several instances
/// report (while it moves) is shown once: the one running it, else the
/// newest report.
pub(crate) fn merge(
    me: &str,
    local: Overview,
    reports: Vec<StatusReport>,
    live: &BTreeSet<String>,
    now: i64,
) -> Overview {
    // Id, age, when it was taken, the overview.
    let mut parts: Vec<(String, i64, i64, Overview)> = vec![(me.to_string(), 0, now, local)];
    for report in reports {
        if report.instance_id == me || !live.contains(&report.instance_id) {
            continue;
        }
        match serde_json::from_value::<Overview>(report.report) {
            Ok(overview) => parts.push((
                report.instance_id,
                report.age_ms.max(0),
                report.time_ms,
                overview,
            )),
            Err(err) => log::debug!(
                "Cluster mode: instance {}'s status report doesn't read: {err}",
                report.instance_id
            ),
        }
    }
    let stale_after = STALE_AFTER.as_millis() as i64;
    let mut scenes: BTreeMap<String, SceneSummary> = BTreeMap::new();
    let mut instances = vec![];
    let mut total = parts[0].3.clone();
    total.scenes.clear();
    for (i, (id, age_ms, time_ms, overview)) in parts.into_iter().enumerate() {
        let stale = age_ms > stale_after;
        if i > 0 {
            for (sum, add) in [
                (&mut total.queued_memory, &overview.queued_memory),
                (&mut total.spill_memory, &overview.spill_memory),
                (&mut total.spill_disk, &overview.spill_disk),
            ] {
                sum.used_bytes += add.used_bytes;
                sum.limit_bytes += add.limit_bytes;
            }
            let (sum, add) = (&mut total.hub_connections, &overview.hub_connections);
            sum.connected += add.connected;
            sum.pending += add.pending;
            sum.refused_busy += add.refused_busy;
            sum.failed_handshakes += add.failed_handshakes;
            // The instances' server processes, added up.
            if let Some(add) = overview.process {
                total.process.get_or_insert_with(Default::default).add(add);
            }
        }
        instances.push(instance_overview(&id, age_ms, &overview));
        for mut scene in overview.scenes {
            scene.instance_id = Some(id.clone());
            scene.sample_time = Some(time_ms);
            scene.stale = stale;
            let keep = match scenes.get(&scene.scene_id) {
                None => true,
                Some(kept) => {
                    let runs = |s: &SceneSummary| s.state != SceneState::Stopped;
                    (runs(&scene), scene.sample_time) > (runs(kept), kept.sample_time)
                }
            };
            if keep {
                scenes.insert(scene.scene_id.clone(), scene);
            }
        }
    }
    total.scenes = scenes.into_values().collect();
    total.instances = Some(instances);
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::director::handle::Usage;
    use serde_json::json;

    fn scene(id: &str, state: SceneState, emitted: u64) -> SceneSummary {
        SceneSummary {
            scene_id: id.into(),
            state,
            nodes: 2,
            running_nodes: 2,
            errors: 0,
            emitted,
            received: 0,
            dropped: 0,
            ..Default::default()
        }
    }

    fn overview(hub: &str, used: u64, scenes: Vec<SceneSummary>) -> Overview {
        let usage = Usage {
            used_bytes: used,
            limit_bytes: 100,
        };
        Overview {
            process: None,
            hub_address: hub.into(),
            hub_connections: Default::default(),
            queued_memory: usage.clone(),
            spill_memory: usage.clone(),
            spill_disk: usage,
            scenes,
            instances: None,
        }
    }

    fn report(id: &str, age_ms: i64, overview: &Overview) -> StatusReport {
        StatusReport {
            instance_id: id.into(),
            incarnation: format!("{id}1"),
            report: serde_json::to_value(overview).unwrap(),
            age_ms,
            time_ms: 100_000 - age_ms,
        }
    }

    #[test]
    fn each_hosts_slots_are_listed() {
        use crate::modules::director::handle::{HeldSlots, SlotFigures};
        use crate::modules::slots::SlotRange;
        let on = |from, to, events: Vec<u64>| SceneSummary {
            slots: Some(SlotFigures {
                slots: 4,
                held: vec![HeldSlots {
                    range: SlotRange::new(from, to).unwrap(),
                    epoch: 3,
                }],
                bytes: events.iter().map(|e| e * 10).collect(),
                queued: vec![0; events.len()],
                events,
            }),
            ..scene("s1", SceneState::Running, 0)
        };
        let live: BTreeSet<String> = ["a", "b"].into_iter().map(String::from).collect();
        let hosts = slot_hosts(
            "s1",
            vec![
                report("b", 500, &overview("b:1", 0, vec![on(0, 2, vec![5, 6])])),
                report("a", 45_000, &overview("a:1", 0, vec![on(2, 4, vec![1, 2])])),
                report("gone", 0, &overview("g:1", 0, vec![on(0, 4, vec![0; 4])])),
                // Another scene, or one stopped there: not listed.
                report(
                    "a",
                    0,
                    &overview("a:1", 0, vec![scene("s2", SceneState::Running, 0)]),
                ),
            ],
            &live,
        );
        let got: Vec<(Option<&str>, bool, &[u64])> = hosts
            .iter()
            .map(|h| {
                (
                    h.instance_id.as_deref(),
                    h.stale,
                    h.figures.events.as_slice(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (Some("b"), false, &[5, 6][..]),
                (Some("a"), true, &[1, 2][..])
            ]
        );
        assert_eq!(hosts[0].sample_time, 99_500);
    }

    #[test]
    fn only_changed_scenes_are_written() {
        let busy = |emitted, cpu_cores, memory_bytes| SceneSummary {
            cpu_cores,
            memory_bytes,
            ..scene("busy", SceneState::Running, emitted)
        };
        let idle = scene("idle", SceneState::Running, 3);
        let first = overview("a:1", 1, vec![busy(5, 0.5, 1_000), idle.clone()]);
        let ids = |r: &SceneReports| r.set.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
        let (rest, scenes) = split(&first, None);
        assert!(scenes.whole);
        assert_eq!(ids(&scenes), ["busy", "idle"]);
        assert_eq!(rest["scenes"], json!([]));
        assert_eq!(rest["hub_address"], "a:1");
        let written: BTreeMap<String, SceneSummary> = first
            .scenes
            .iter()
            .map(|s| (s.scene_id.clone(), s.clone()))
            .collect();
        let next = |scenes| split(&overview("a:1", 1, scenes), Some(&written)).1;
        // Usage a little off isn't a change; a counter, or more of it, is.
        let same = next(vec![busy(5, 0.52, 1_050), idle.clone()]);
        assert_eq!(same, SceneReports::default());
        assert_eq!(
            ids(&next(vec![busy(6, 0.5, 1_000), idle.clone()])),
            ["busy"]
        );
        assert_eq!(
            ids(&next(vec![busy(5, 0.9, 1_000), idle.clone()])),
            ["busy"]
        );
        assert_eq!(
            ids(&next(vec![busy(5, 0.5, 2_000), idle.clone()])),
            ["busy"]
        );
        let gone = next(vec![idle.clone(), scene("new", SceneState::Failed, 0)]);
        assert_eq!(ids(&gone), ["new"]);
        assert_eq!(gone.remove, ["busy"]);
    }

    #[test]
    fn instances_are_merged() {
        let local = overview("a:1", 1, vec![scene("s1", SceneState::Running, 5)]);
        let b = overview(
            "b:1",
            2,
            vec![
                scene("s2", SceneState::Running, 7),
                // Moving: stopped on b, already running here.
                scene("s1", SceneState::Stopped, 3),
            ],
        );
        let c = overview("c:1", 4, vec![scene("s3", SceneState::Failed, 0)]);
        let gone = overview("d:1", 8, vec![scene("s4", SceneState::Running, 1)]);
        let live: BTreeSet<String> = ["a", "b", "c"].into_iter().map(String::from).collect();
        let merged = merge(
            "a",
            local,
            vec![
                // Its own row is older than what it knows now.
                report("a", 1500, &overview("a:1", 9, vec![])),
                report("b", 1000, &b),
                report("c", 45_000, &c),
                report("d", 0, &gone),
            ],
            &live,
            100_000,
        );
        assert_eq!(merged.hub_address, "a:1");
        assert_eq!(merged.queued_memory.used_bytes, 1 + 2 + 4);
        assert_eq!(merged.queued_memory.limit_bytes, 300);
        let got: Vec<_> = merged
            .scenes
            .iter()
            .map(|s| {
                (
                    s.scene_id.as_str(),
                    s.instance_id.as_deref().unwrap(),
                    s.state,
                    s.sample_time.unwrap(),
                    s.stale,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("s1", "a", SceneState::Running, 100_000, false),
                ("s2", "b", SceneState::Running, 99_000, false),
                ("s3", "c", SceneState::Failed, 55_000, true),
            ]
        );
        let instances = merged.instances.unwrap();
        let ids: Vec<_> = instances
            .iter()
            .map(|i| (i.instance_id.as_str(), i.age_ms, i.stale, i.scenes))
            .collect();
        assert_eq!(
            ids,
            [
                ("a", 0, false, 1),
                // The stopped s1 isn't one it runs.
                ("b", 1000, false, 1),
                ("c", 45_000, true, 1)
            ]
        );
    }

    #[test]
    fn a_report_that_does_not_read_is_left_out() {
        let local = overview("a:1", 1, vec![]);
        let live: BTreeSet<String> = ["a", "b"].into_iter().map(String::from).collect();
        let bad = StatusReport {
            instance_id: "b".into(),
            incarnation: "b1".into(),
            report: json!({"scenes": "no"}),
            age_ms: 0,
            time_ms: 0,
        };
        let merged = merge("a", local, vec![bad], &live, 0);
        assert_eq!(merged.instances.unwrap().len(), 1);
    }

    /// Another version's report: fields this build doesn't know ignored,
    /// ones it has that the other lacks defaulted, a scene that doesn't read
    /// (a state this build doesn't know) left out, the rest kept.
    #[test]
    fn another_versions_report_reads_leniently() {
        let local = overview("a:1", 1, vec![]);
        let live: BTreeSet<String> = ["a", "b"].into_iter().map(String::from).collect();
        let other = StatusReport {
            instance_id: "b".into(),
            incarnation: "b1".into(),
            report: json!({
                "hub_address": "b:1",
                "queued_memory": {"used_bytes": 4, "limit_bytes": 100, "peak_bytes": 9},
                "gpu_memory": {"used_bytes": 1},
                "scenes": [
                    {"scene_id": "s1", "state": "RUNNING", "nodes": 3, "partitions": 64},
                    {"scene_id": "s2", "state": "REBALANCING"},
                    {"scene_id": "s3"},
                ],
            }),
            age_ms: 0,
            time_ms: 0,
        };
        let merged = merge("a", local, vec![other], &live, 0);
        let ids: Vec<&str> = merged.scenes.iter().map(|s| s.scene_id.as_str()).collect();
        assert_eq!(ids, ["s1", "s3"]);
        assert_eq!(merged.scenes[0].nodes, 3);
        assert_eq!(merged.scenes[1].state, SceneState::Stopped);
        assert_eq!(merged.queued_memory.used_bytes, 5);
        assert_eq!(merged.instances.unwrap().len(), 2);
    }
}
