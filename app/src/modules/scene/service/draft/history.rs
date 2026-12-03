//! Undo / redo for drafts: every state a draft has been in is recorded
//! after each change ([`record`], called by `query::touch`, which every
//! draft write ends with, and when a draft starts). A state is a JSON
//! snapshot of the draft's rows (settings, nodes, edges, uploads; layout
//! too), built and restored by the storage backend. `history_at` points
//! at the current state; undo restores the one before it, redo the one
//! after; a change after an undo drops the states after it.
//!
//! Requests can share an undo group ([`with_group`], the API's
//! `X-Flwrs-Undo-Group` header): consecutive changes in one group make a
//! single step (e.g. a paste of several nodes and edges).
//!
//! Bounded per draft: [`MAX_STEPS`] states and [`MAX_BYTES`] of snapshots
//! (the oldest go). Uploads a snapshot names are kept from garbage
//! collection (`scene_draft_history_uploads`).

use crate::storage::{Ops, StoreError};
use serde_json::Value;

/// States kept per draft.
pub(crate) const MAX_STEPS: i64 = 100;
/// Snapshot bytes kept per draft.
const MAX_BYTES: i64 = 16 * 1024 * 1024;

tokio::task_local! {
    /// The undo group (and the step's label) of the request being handled.
    static GROUP: (String, Option<String>);
}

/// Runs `f` with changes recorded in `group` (merged into one step), named
/// `label` if given.
pub(crate) async fn with_group<F: Future>(
    group: Option<(String, Option<String>)>,
    f: F,
) -> F::Output {
    match group {
        Some(g) => GROUP.scope(g, f).await,
        None => f.await,
    }
}

fn current_group() -> Option<(String, Option<String>)> {
    GROUP.try_with(Clone::clone).ok()
}

/// Records the draft's state after a change (in the change's transaction).
pub(crate) async fn record(
    conn: &mut (impl Ops + ?Sized),
    scene_id: &str,
) -> Result<(), StoreError> {
    record_in(conn, scene_id, current_group()).await
}

/// Records a new draft's first state: never part of the request's undo
/// group, so the group's changes stay undoable.
pub(crate) async fn record_start(
    conn: &mut (impl Ops + ?Sized),
    scene_id: &str,
) -> Result<(), StoreError> {
    record_in(conn, scene_id, None).await
}

async fn record_in(
    conn: &mut (impl Ops + ?Sized),
    scene_id: &str,
    group: Option<(String, Option<String>)>,
) -> Result<(), StoreError> {
    let now = conn.history_snapshot(scene_id).await?;
    let at = conn.history_at(scene_id).await?;
    let current = conn.history_state(scene_id, at).await?;
    if current.as_ref().is_some_and(|(s, _, _)| *s == now) {
        return Ok(()); // nothing changed (e.g. a refused or repeated write)
    }
    // States after the current one (undone) go.
    conn.history_drop_after(scene_id, at).await?;

    let previous = current.as_ref().map(|(s, _, _)| s.as_str());
    let label = match (&group, previous) {
        (_, None) => "Start the draft".into(),
        (Some((_, Some(label))), _) => label.clone(),
        (_, Some(before)) => describe(before, &now),
    };
    let merge =
        matches!((&group, &current), (Some((g, _)), Some((_, Some(cg), _))) if g == cg) && at > 0;
    let seq = if merge { at } else { at + 1 };
    let label = if merge {
        // The same group: this step's state moves on; its label stays its
        // first change's unless the group names it.
        conn.history_delete(scene_id, seq).await?;
        match &group {
            Some((_, Some(l))) => l.clone(),
            _ => current.as_ref().map(|(_, _, l)| l.clone()).unwrap_or(label),
        }
    } else {
        label
    };
    conn.history_insert(
        scene_id,
        seq,
        &label,
        group.as_ref().map(|g| g.0.as_str()),
        &now,
    )
    .await?;
    conn.history_set_at(scene_id, seq).await?;
    conn.history_trim(scene_id, seq, MAX_STEPS, MAX_BYTES).await
}

/// The labels of the step undo would take back and the one redo would
/// make again.
pub(crate) async fn steps(
    conn: &mut (impl Ops + ?Sized),
    scene_id: &str,
) -> Result<(Option<String>, Option<String>), StoreError> {
    let at = conn.history_at(scene_id).await?;
    let undo = if conn.history_has_before(scene_id, at).await? {
        conn.history_label(scene_id, at).await?
    } else {
        None
    };
    let redo = match conn.history_next(scene_id, at, false).await? {
        Some((seq, _)) => conn.history_label(scene_id, seq).await?,
        None => None,
    };
    Ok((undo, redo))
}

/// Moves to the state before (`back`) or after the current one and puts it
/// in place. `None` if there's none (nothing to undo / redo). Returns the
/// step's label.
pub(crate) async fn step(
    conn: &mut (impl Ops + ?Sized),
    scene_id: &str,
    back: bool,
) -> Result<Option<String>, StoreError> {
    let at = conn.history_at(scene_id).await?;
    let Some((seq, snapshot)) = conn.history_next(scene_id, at, back).await? else {
        return Ok(None);
    };
    // The step undone is the current one; the one redone is the next.
    let label = conn
        .history_label(scene_id, if back { at } else { seq })
        .await?
        .unwrap_or_default();
    conn.history_restore(scene_id, &snapshot).await?;
    // Another state: a submit's mark no longer applies.
    conn.history_moved(scene_id, seq).await?;
    Ok(Some(label))
}

/// A short description of the change between two snapshots, for the undo
/// and redo buttons.
fn describe(before: &str, after: &str) -> String {
    let parse = |s: &str| serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
    let (b, a) = (parse(before), parse(after));
    let rows =
        |v: &Value, key: &str| -> Vec<Value> { v[key].as_array().cloned().unwrap_or_default() };
    let by_id = |list: &[Value]| -> std::collections::BTreeMap<String, Value> {
        list.iter()
            .filter_map(|r| Some((r["id"].as_str()?.to_string(), r.clone())))
            .collect()
    };
    let node_names: std::collections::BTreeMap<String, String> = rows(&a, "nodes")
        .iter()
        .chain(rows(&b, "nodes").iter())
        .filter_map(|n| {
            let id = n["id"].as_str()?.to_string();
            let name = n["name"]
                .as_str()
                .unwrap_or_else(|| n["plugin_id"].as_str().unwrap_or("node"));
            Some((id, name.to_string()))
        })
        .collect();
    let name = |id: &str| node_names.get(id).cloned().unwrap_or_else(|| "node".into());

    // What differs, besides `update_time` and layout.
    let content = |r: &Value| {
        let mut r = r.clone();
        if let Some(o) = r.as_object_mut() {
            o.remove("update_time");
            o.remove("ui");
        }
        r
    };
    let mut parts: Vec<String> = vec![];
    let mut moved = 0;
    for (kind, key) in [("node", "nodes"), ("edge", "edges")] {
        let (old, new) = (by_id(&rows(&b, key)), by_id(&rows(&a, key)));
        let label = |id: &str, row: &Value| {
            if kind == "node" {
                name(id)
            } else {
                format!(
                    "{} → {}",
                    name(row["source_node_id"].as_str().unwrap_or_default()),
                    name(row["target_node_id"].as_str().unwrap_or_default())
                )
            }
        };
        let added: Vec<String> = new
            .iter()
            .filter(|(id, _)| !old.contains_key(*id))
            .map(|(id, r)| label(id, r))
            .collect();
        let gone: Vec<String> = old
            .iter()
            .filter(|(id, _)| !new.contains_key(*id))
            .map(|(id, r)| label(id, r))
            .collect();
        let mut removed = vec![];
        let mut restored = vec![];
        let mut changed = vec![];
        for (id, n) in &new {
            let Some(o) = old.get(id) else { continue };
            let (was, is) = (
                o["removed"].as_i64() == Some(1),
                n["removed"].as_i64() == Some(1),
            );
            if !was && is {
                removed.push(label(id, n));
            } else if was && !is {
                restored.push(label(id, n));
            } else if content(o) != content(n) {
                changed.push(label(id, n));
            } else if o["ui"] != n["ui"] {
                moved += 1;
            }
        }
        let say = |verb: &str, list: &[String], parts: &mut Vec<String>| match list {
            [] => {}
            [one] => parts.push(format!("{verb} {one}")),
            many => parts.push(format!("{verb} {} {kind}s", many.len())),
        };
        let add_verb = if kind == "edge" { "Connect" } else { "Add" };
        say(add_verb, &added, &mut parts);
        say("Remove", &[gone, removed].concat(), &mut parts);
        say("Restore", &restored, &mut parts);
        say("Edit", &changed, &mut parts);
    }
    if b["draft"] != a["draft"] {
        parts.push("Scene settings".into());
    }
    let uploads = |v: &Value| v["uploads"].to_string();
    if parts.is_empty() && uploads(&b) != uploads(&a) {
        parts.push("Uploads".into());
    }
    if parts.is_empty() && moved > 0 {
        parts.push(if moved == 1 {
            "Move".into()
        } else {
            format!("Move {moved} items")
        });
    }
    match parts.len() {
        0 => "Change".into(),
        1 | 2 => parts.join(", "),
        _ => format!("{} and more", parts[..2].join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::describe;
    use serde_json::json;

    #[test]
    fn describes_changes() {
        let node = |id: &str, removed: i64, cfg: &str, ui: Option<&str>| json!({"id": id, "name": null, "plugin_id": "ticker", "removed": removed, "config": cfg, "ui": ui, "update_time": "t"});
        let state = |nodes: Vec<serde_json::Value>| {
            json!({"draft": {}, "nodes": nodes, "edges": [], "uploads": []}).to_string()
        };
        let a = state(vec![node("a", 0, "{}", None)]);
        assert_eq!(describe(&state(vec![]), &a), "Add ticker");
        assert_eq!(
            describe(&a, &state(vec![node("a", 1, "{}", None)])),
            "Remove ticker"
        );
        assert_eq!(
            describe(&a, &state(vec![node("a", 0, "{\"x\":1}", None)])),
            "Edit ticker"
        );
        assert_eq!(
            describe(&a, &state(vec![node("a", 0, "{}", Some("{\"x\":1}"))])),
            "Move"
        );
    }
}
