//! A cool scene's status in cluster mode: its nodes run as replicas on
//! several instances, each reporting only its own. The instance asked
//! gathers the others' reports (`…/status?here=true`, answered locally) and
//! merges them: one report per node, its state the first running replica's,
//! its counters every replica's added up, and `replicas` listing each.

use serde_json::{Map, Value};
use std::time::Duration;

/// How long another instance's report is waited for.
const ASK_TIMEOUT: Duration = Duration::from_secs(2);

/// The instances other than this one running a replica of the cool scene
/// `scene_id`, with their addresses (`None`: not a cool scene, or cluster
/// mode is off).
async fn others(scene_id: &str) -> Option<Vec<(String, super::forward::Peer)>> {
    let rt = super::RUNTIME.get()?;
    let me = rt.settings().instance_id.clone();
    let a = rt
        .assignments()
        .into_iter()
        .find(|a| a.scene_id == scene_id && a.is_cool())?;
    let mut ids: Vec<String> = a
        .replicas
        .iter()
        .flat_map(|r| r.instances.iter().cloned())
        .filter(|i| *i != me)
        .collect();
    ids.sort();
    ids.dedup();
    Some(
        ids.into_iter()
            .filter_map(|i| super::peer_of(rt, &i).map(|p| (i, p)))
            .collect(),
    )
}

/// `local` (this instance's status of the scene, as JSON) with the other
/// replicas' instances' merged in, for a cool scene; as it is otherwise.
pub(crate) async fn merged(scene_id: &str, local: Value) -> Value {
    let Some(others) = others(scene_id).await else {
        return local;
    };
    let me = super::instance_id().unwrap_or_default().to_string();
    let path = format!("/api/scenes/by-id/{scene_id}/status?here=true");
    let asks = others.iter().map(|(id, peer)| {
        let path = path.clone();
        async move {
            let answer = tokio::time::timeout(ASK_TIMEOUT, super::forward::get_json(peer, &path))
                .await
                .ok()
                .and_then(Result::ok)
                .filter(|(code, _)| code.is_success())
                .map(|(_, body)| body);
            (id.clone(), answer)
        }
    });
    let mut reports = vec![(me, local)];
    for (id, answer) in futures_util::future::join_all(asks).await {
        match answer {
            Some(body) => reports.push((id, body)),
            None => log::debug!("Cluster: no status of cool scene {scene_id} from {id}"),
        }
    }
    let mut out = merge(reports);
    with_wanted(&mut out, &wanted(scene_id));
    out
}

/// How many replicas of each of the cool scene's nodes are placed (what
/// autoscaling chose), by node id.
fn wanted(scene_id: &str) -> std::collections::BTreeMap<String, usize> {
    super::RUNTIME
        .get()
        .and_then(|rt| {
            rt.assignments()
                .into_iter()
                .find(|a| a.scene_id == scene_id)
        })
        .map(|a| {
            a.replicas
                .iter()
                .map(|r| (r.node_id.clone(), r.instances.len()))
                .collect()
        })
        .unwrap_or_default()
}

/// Each node report gets `replicas_wanted`: the replicas placed for it
/// (more than run while it scales up, fewer while it scales down).
fn with_wanted(status: &mut Value, wanted: &std::collections::BTreeMap<String, usize>) {
    let Some(nodes) = status["nodes"].as_array_mut() else {
        return;
    };
    for node in nodes {
        if let Some(n) = node["node_id"].as_str().and_then(|id| wanted.get(id)) {
            node["replicas_wanted"] = Value::from(*n);
        }
    }
}

/// Each instance's status (its own replicas) → one. The first report is
/// the base (its scene-wide fields stay), its state the best of theirs.
pub(crate) fn merge(reports: Vec<(String, Value)>) -> Value {
    let mut reports = reports.into_iter();
    let Some((first_id, mut base)) = reports.next() else {
        return Value::Null;
    };
    let rest: Vec<(String, Value)> = reports.collect();
    // The scene runs if it runs anywhere.
    if base["state"] != "RUNNING"
        && let Some(state) = rest
            .iter()
            .map(|(_, r)| &r["state"])
            .find(|s| *s == "RUNNING")
    {
        base["state"] = state.clone();
    }
    // Every replica, by node, in the order met.
    let mut order: Vec<String> = vec![];
    let mut by_node: Map<String, Value> = Map::new();
    let all = std::iter::once((first_id, base["nodes"].take()))
        .chain(rest.into_iter().map(|(id, mut r)| (id, r["nodes"].take())));
    let mut replicas: Vec<(String, String, Value)> = vec![];
    for (instance, nodes) in all {
        for node in nodes.as_array().cloned().unwrap_or_default() {
            let Some(id) = node["node_id"].as_str().map(str::to_string) else {
                continue;
            };
            if !by_node.contains_key(&id) {
                order.push(id.clone());
            }
            replicas.push((id.clone(), instance.clone(), node.clone()));
            let entry = by_node.entry(id).or_insert(node.clone());
            // The first running replica's report stands for the node.
            if entry["status"]["state"] != "RUNNING" && node["status"]["state"] == "RUNNING" {
                *entry = node;
            }
        }
    }
    let mut nodes = vec![];
    for id in order {
        let Some(mut node) = by_node.remove(&id) else {
            continue;
        };
        let mine: Vec<&(String, String, Value)> =
            replicas.iter().filter(|(n, _, _)| *n == id).collect();
        // Counters add up over the replicas.
        let mut counters = Map::new();
        for (_, _, r) in &mine {
            for (k, v) in r["counters"].as_object().into_iter().flatten() {
                let sum =
                    counters.get(k).and_then(Value::as_u64).unwrap_or(0) + v.as_u64().unwrap_or(0);
                counters.insert(k.clone(), sum.into());
            }
        }
        node["counters"] = Value::Object(counters);
        node["replicas"] = mine
            .iter()
            .map(|(_, instance, r)| {
                serde_json::json!({
                    "instance_id": instance,
                    "status": r["status"],
                    "counters": r["counters"],
                })
            })
            .collect();
        nodes.push(node);
    }
    base["nodes"] = Value::Array(nodes);
    base
}

#[cfg(test)]
mod tests {
    use super::{merge, with_wanted};
    use serde_json::json;

    fn node(id: &str, state: &str, received: u64) -> serde_json::Value {
        json!({"node_id": id, "status": {"state": state}, "counters": {"received": received, "emitted": 1}})
    }

    #[test]
    fn wanted_counts_are_added() {
        let mut status = serde_json::json!({"nodes": [{"node_id": "a"}, {"node_id": "b"}]});
        with_wanted(&mut status, &[("a".to_string(), 3)].into_iter().collect());
        assert_eq!(status["nodes"][0]["replicas_wanted"], 3);
        assert!(status["nodes"][1].get("replicas_wanted").is_none());
    }

    #[test]
    fn replicas_are_merged_per_node() {
        let merged = merge(vec![
            (
                "a".into(),
                json!({"state": "STOPPED", "nodes": [node("sink", "LAUNCHING", 2)]}),
            ),
            (
                "b".into(),
                json!({"state": "RUNNING", "nodes": [node("src", "RUNNING", 0), node("sink", "RUNNING", 5)]}),
            ),
        ]);
        assert_eq!(merged["state"], "RUNNING");
        let nodes = merged["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2, "{merged}");
        assert_eq!(nodes[0]["node_id"], "sink");
        assert_eq!(
            nodes[0]["status"]["state"], "RUNNING",
            "a running replica stands for it"
        );
        assert_eq!(nodes[0]["counters"]["received"], 7);
        assert_eq!(nodes[0]["counters"]["emitted"], 2);
        let replicas = nodes[0]["replicas"].as_array().unwrap();
        assert_eq!(replicas.len(), 2);
        assert_eq!(replicas[0]["instance_id"], "a");
        assert_eq!(replicas[1]["counters"]["received"], 5);
        assert_eq!(nodes[1]["replicas"].as_array().unwrap().len(), 1);
    }
}
