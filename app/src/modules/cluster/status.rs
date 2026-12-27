//! The cluster's merged status: each instance reports its director's
//! overview to the cluster database every [`REPORT_EVERY`]; any instance
//! answers the overview (and the scenes list's status) from every live
//! instance's last report, its own taken fresh.

use super::backbone::StatusReport;
use super::runtime::{MemberState, Runtime};
use crate::modules::director::handle::{InstanceOverview, Overview, SceneState, SceneSummary};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How often an instance reports.
pub(crate) const REPORT_EVERY: Duration = Duration::from_secs(2);

/// A report older than this is shown as stale.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(3 * REPORT_EVERY.as_secs());

/// How long a report or the reports' read may take.
const TIMEOUT: Duration = Duration::from_secs(2);

/// Reports this instance's overview every [`REPORT_EVERY`] while it's
/// joined, until `shutdown`.
pub(crate) fn report(rt: &'static Runtime, shutdown: CancellationToken) {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(REPORT_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = every.tick() => {}
            }
            let status = rt.status();
            if !matches!(status.state, MemberState::Active | MemberState::Draining) {
                continue;
            }
            let director = crate::modules::director::handle();
            let Ok(Ok(overview)) = tokio::time::timeout(TIMEOUT, director.overview()).await else {
                continue;
            };
            let Ok(report) = serde_json::to_value(&overview) else {
                continue;
            };
            let me = &rt.settings().instance_id;
            let write = rt
                .backbone()
                .report_status(me, &status.incarnation, &report);
            match tokio::time::timeout(TIMEOUT, write).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => log::debug!("Cluster mode: reporting the status failed: {err}"),
                Err(_) => log::debug!("Cluster mode: reporting the status took too long"),
            }
        }
    });
}

/// The cluster's overview from this instance's `local` one: the other live
/// instances' last reports merged in (when the cluster database answers in
/// time; else `local` alone, with its instance listed).
pub(crate) async fn merged(rt: &Runtime, local: Overview) -> Overview {
    let reports = tokio::time::timeout(TIMEOUT, rt.backbone().status_reports()).await;
    let reports = match reports {
        Ok(Ok(reports)) => reports,
        Ok(Err(err)) => {
            log::debug!("Cluster mode: reading the status reports failed: {err}");
            vec![]
        }
        Err(_) => vec![],
    };
    let live: BTreeSet<String> = rt.view().members.into_iter().map(|(id, _)| id).collect();
    let now = chrono::Utc::now().timestamp_millis();
    merge(&rt.settings().instance_id, local, reports, &live, now)
}

/// A partitioned scene's slots on each live instance running it, as last
/// reported (this instance's own report included: a few seconds old at
/// most). Empty when the reports don't read.
pub(crate) async fn scene_slots(
    rt: &Runtime,
    scene_id: &str,
) -> Vec<crate::modules::director::handle::SlotHost> {
    let Ok(Ok(reports)) = tokio::time::timeout(TIMEOUT, rt.backbone().status_reports()).await
    else {
        return vec![];
    };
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
                report("a", 9_000, &overview("a:1", 0, vec![on(2, 4, vec![1, 2])])),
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
                report("c", 30_000, &c),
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
                ("s3", "c", SceneState::Failed, 70_000, true),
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
                ("c", 30_000, true, 1)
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
