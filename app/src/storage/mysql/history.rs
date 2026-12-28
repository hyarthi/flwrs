//! Draft undo history in MySQL: a state is a JSON snapshot of the draft's
//! rows, built and put back here (MySQL's and MariaDB's JSON functions
//! differ too much to share SQL), shaped as the SQLite backend shapes it
//! (`removed` as 0 / 1, JSON columns as their text, times as UTC text). The
//! rules are `scene::service::draft::history`'s.

use super::rows::{at, col};
use super::{Result, all, exec, now, one, opt, v};
use chrono::NaiveDateTime;
use flwrs_core::mysql::Conn;
use flwrs_core::mysql::mysql_async::{Row, Value};
use flwrs_core::store::StoreError;
use serde_json::{Value as Json, json};

/// How times are written in snapshots (and read back by MySQL).
const TIME: &str = "%Y-%m-%d %H:%M:%S%.6f";

fn time_text(r: &Row, column: &str) -> Result<String> {
    let t: NaiveDateTime = col(r, column)?;
    Ok(t.format(TIME).to_string())
}

fn text(r: &Row, column: &str) -> Result<Json> {
    let s: Option<String> = col(r, column)?;
    Ok(s.map_or(Json::Null, Json::String))
}

/// The draft's state now, as a snapshot (equal snapshots = equal states).
pub(super) async fn history_snapshot(c: &mut Conn, scene_id: &str) -> Result<String> {
    let draft = opt(
        c,
        "SELECT base_revision, \"name\", max_hops, defaults, \"groups\", base_hash, conflict \
         FROM ~.scene_drafts WHERE scene_id = ?",
        vec![v(scene_id)],
        |r| {
            Ok(json!({
                "base_revision": col::<i64>(r, "base_revision")?,
                "name": text(r, "name")?,
                "max_hops": col::<Option<i64>>(r, "max_hops")?,
                "defaults": text(r, "defaults")?,
                "groups": text(r, "groups")?,
                "base_hash": text(r, "base_hash")?,
                "conflict": text(r, "conflict")?,
            }))
        },
    )
    .await?
    .unwrap_or(Json::Null);
    let nodes = all(
        c,
        "SELECT * FROM ~.scene_draft_nodes WHERE scene_id = ? ORDER BY create_time, id",
        vec![v(scene_id)],
        |r| {
            Ok(json!({
                "id": text(r, "id")?,
                "name": text(r, "name")?,
                "type": text(r, "type")?,
                "plugin_id": text(r, "plugin_id")?,
                "plugin_version": text(r, "plugin_version")?,
                "config": text(r, "config")?,
                "create_time": time_text(r, "create_time")?,
                "update_time": time_text(r, "update_time")?,
                "base_hash": text(r, "base_hash")?,
                "removed": i64::from(col::<bool>(r, "removed")?),
                "conflict": text(r, "conflict")?,
                "ui": text(r, "ui")?,
            }))
        },
    )
    .await?;
    let edges = all(
        c,
        "SELECT * FROM ~.scene_draft_edges WHERE scene_id = ? ORDER BY create_time, id",
        vec![v(scene_id)],
        |r| {
            Ok(json!({
                "id": text(r, "id")?,
                "name": text(r, "name")?,
                "source_node_id": text(r, "source_node_id")?,
                "target_node_id": text(r, "target_node_id")?,
                "mapping": text(r, "mapping")?,
                "create_time": time_text(r, "create_time")?,
                "update_time": time_text(r, "update_time")?,
                "base_hash": text(r, "base_hash")?,
                "removed": i64::from(col::<bool>(r, "removed")?),
                "conflict": text(r, "conflict")?,
                "ui": text(r, "ui")?,
            }))
        },
    )
    .await?;
    let uploads = all(
        c,
        "SELECT u.* FROM ~.scene_draft_node_uploads u JOIN ~.scene_draft_nodes n ON n.id = u.node_id \
         WHERE n.scene_id = ? ORDER BY u.node_id, u.\"name\"",
        vec![v(scene_id)],
        |r| {
            Ok(json!({
                "node_id": text(r, "node_id")?,
                "name": text(r, "name")?,
                "sha256": text(r, "sha256")?,
                "size": col::<i64>(r, "size")?,
                "create_time": time_text(r, "create_time")?,
            }))
        },
    )
    .await?;
    let snapshot = json!({ "draft": draft, "nodes": nodes, "edges": edges, "uploads": uploads });
    serde_json::to_string(&snapshot).map_err(StoreError::other)
}

/// The current state's seq.
pub(super) async fn history_at(c: &mut Conn, scene_id: &str) -> Result<i64> {
    one(
        c,
        "SELECT history_at FROM ~.scene_drafts WHERE scene_id = ?",
        vec![v(scene_id)],
        |r| at(r, 0),
    )
    .await
}

/// Makes `seq` the current state.
pub(super) async fn history_set_at(c: &mut Conn, scene_id: &str, seq: i64) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET history_at = ? WHERE scene_id = ?",
        vec![v(seq), v(scene_id)],
    )
    .await?;
    Ok(())
}

/// A state: its snapshot, undo group and label.
pub(super) async fn history_state(
    c: &mut Conn,
    scene_id: &str,
    seq: i64,
) -> Result<Option<(String, Option<String>, String)>> {
    opt(
        c,
        "SELECT snapshot, undo_group, label FROM ~.scene_draft_history WHERE scene_id = ? AND seq = ?",
        vec![v(scene_id), v(seq)],
        |r| Ok((at(r, 0)?, at(r, 1)?, at(r, 2)?)),
    )
    .await
}

/// Drops the states after `at` (undone ones).
pub(super) async fn history_drop_after(c: &mut Conn, scene_id: &str, at: i64) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_draft_history WHERE scene_id = ? AND seq > ?",
        vec![v(scene_id), v(at)],
    )
    .await?;
    Ok(())
}

/// Drops one state.
pub(super) async fn history_delete(c: &mut Conn, scene_id: &str, seq: i64) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_draft_history WHERE scene_id = ? AND seq = ?",
        vec![v(scene_id), v(seq)],
    )
    .await?;
    Ok(())
}

/// The snapshot's uploads, nodes or edges.
fn list<'a>(snapshot: &'a Json, key: &str) -> &'a [Json] {
    snapshot[key].as_array().map_or(&[], Vec::as_slice)
}

fn parse(snapshot: &str) -> Result<Json> {
    serde_json::from_str(snapshot).map_err(|e| StoreError::other(format!("snapshot: {e}")))
}

/// A snapshot's text field as a parameter (NULL when missing or null).
fn field(e: &Json, key: &str) -> Value {
    match &e[key] {
        Json::String(s) => v(s.as_str()),
        Json::Number(n) => n.as_i64().map_or(Value::NULL, v),
        _ => Value::NULL,
    }
}

/// Stores a state (and keeps the uploads it names from garbage collection).
pub(super) async fn history_insert(
    c: &mut Conn,
    scene_id: &str,
    seq: i64,
    label: &str,
    group: Option<&str>,
    snapshot: &str,
) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_draft_history (scene_id, seq, label, undo_group, snapshot, \"size\", create_time) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vec![
            v(scene_id),
            v(seq),
            v(label),
            v(group),
            v(snapshot),
            v(i64::try_from(snapshot.len()).unwrap_or(i64::MAX)),
            now(),
        ],
    )
    .await?;
    let parsed = parse(snapshot)?;
    for u in list(&parsed, "uploads") {
        exec(
            c,
            "INSERT INTO ~.scene_draft_history_uploads (scene_id, seq, \"name\", sha256) VALUES (?, ?, ?, ?)",
            vec![v(scene_id), v(seq), field(u, "name"), field(u, "sha256")],
        )
        .await?;
    }
    Ok(())
}

/// Drops the oldest states beyond `max_steps` and `max_bytes` of snapshots
/// (never the current one, `at`).
pub(super) async fn history_trim(
    c: &mut Conn,
    scene_id: &str,
    at_seq: i64,
    max_steps: i64,
    max_bytes: i64,
) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_draft_history WHERE scene_id = ? AND seq <= ?",
        vec![v(scene_id), v(at_seq - max_steps)],
    )
    .await?;
    loop {
        let (total, oldest): (i64, i64) = one(
            c,
            "SELECT CAST(COALESCE(SUM(\"size\"), 0) AS SIGNED), COALESCE(MIN(seq), 0) \
             FROM ~.scene_draft_history WHERE scene_id = ?",
            vec![v(scene_id)],
            |r| Ok((at(r, 0)?, at(r, 1)?)),
        )
        .await?;
        if total <= max_bytes || oldest >= at_seq {
            return Ok(());
        }
        history_delete(c, scene_id, oldest).await?;
    }
}

/// Whether there's a state before `at`.
pub(super) async fn history_has_before(c: &mut Conn, scene_id: &str, at_seq: i64) -> Result<bool> {
    one(
        c,
        "SELECT EXISTS (SELECT 1 FROM ~.scene_draft_history WHERE scene_id = ? AND seq < ?)",
        vec![v(scene_id), v(at_seq)],
        |r| at(r, 0),
    )
    .await
}

/// A state's label.
pub(super) async fn history_label(
    c: &mut Conn,
    scene_id: &str,
    seq: i64,
) -> Result<Option<String>> {
    opt(
        c,
        "SELECT label FROM ~.scene_draft_history WHERE scene_id = ? AND seq = ?",
        vec![v(scene_id), v(seq)],
        |r| at(r, 0),
    )
    .await
}

/// The state just before (`back`) or after `at`: its seq and snapshot.
pub(super) async fn history_next(
    c: &mut Conn,
    scene_id: &str,
    at_seq: i64,
    back: bool,
) -> Result<Option<(i64, String)>> {
    let sql = if back {
        "SELECT seq, snapshot FROM ~.scene_draft_history WHERE scene_id = ? AND seq < ? ORDER BY seq DESC LIMIT 1"
    } else {
        "SELECT seq, snapshot FROM ~.scene_draft_history WHERE scene_id = ? AND seq > ? ORDER BY seq LIMIT 1"
    };
    opt(c, sql, vec![v(scene_id), v(at_seq)], |r| {
        Ok((at(r, 0)?, at(r, 1)?))
    })
    .await
}

/// After an undo or redo: `seq` is the current state, the draft changed now,
/// and a submit's mark no longer applies.
pub(super) async fn history_moved(c: &mut Conn, scene_id: &str, seq: i64) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET history_at = ?, update_time = ?, submit_state = NULL, \
             submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL \
         WHERE scene_id = ?",
        vec![v(seq), now(), v(scene_id)],
    )
    .await?;
    Ok(())
}

/// Puts a snapshot's rows in place of the draft's (layout shared with live
/// moves back there too).
pub(super) async fn history_restore(c: &mut Conn, scene_id: &str, snapshot: &str) -> Result<()> {
    let s = parse(snapshot)?;
    // A node's edges and uploads go with it (cascade).
    exec(
        c,
        "DELETE FROM ~.scene_draft_edges WHERE scene_id = ?",
        vec![v(scene_id)],
    )
    .await?;
    exec(
        c,
        "DELETE FROM ~.scene_draft_nodes WHERE scene_id = ?",
        vec![v(scene_id)],
    )
    .await?;
    let d = &s["draft"];
    let groups = match field(d, "groups") {
        Value::NULL => v("[]"),
        g => g,
    };
    exec(
        c,
        "UPDATE ~.scene_drafts SET base_revision = ?, \"name\" = ?, max_hops = ?, defaults = ?, \
             \"groups\" = ?, base_hash = ?, conflict = ? WHERE scene_id = ?",
        vec![
            field(d, "base_revision"),
            field(d, "name"),
            field(d, "max_hops"),
            field(d, "defaults"),
            groups,
            field(d, "base_hash"),
            field(d, "conflict"),
            v(scene_id),
        ],
    )
    .await?;
    for n in list(&s, "nodes") {
        exec(
            c,
            "INSERT INTO ~.scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, \
                 config, create_time, update_time, base_hash, removed, conflict, ui) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                field(n, "id"),
                field(n, "name"),
                v(scene_id),
                field(n, "type"),
                field(n, "plugin_id"),
                field(n, "plugin_version"),
                field(n, "config"),
                field(n, "create_time"),
                field(n, "update_time"),
                field(n, "base_hash"),
                v(n["removed"].as_i64() == Some(1)),
                field(n, "conflict"),
                field(n, "ui"),
            ],
        )
        .await?;
    }
    for e in list(&s, "edges") {
        exec(
            c,
            "INSERT INTO ~.scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
                 create_time, update_time, base_hash, removed, conflict, ui) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                field(e, "id"),
                field(e, "name"),
                v(scene_id),
                field(e, "source_node_id"),
                field(e, "target_node_id"),
                field(e, "mapping"),
                field(e, "create_time"),
                field(e, "update_time"),
                field(e, "base_hash"),
                v(e["removed"].as_i64() == Some(1)),
                field(e, "conflict"),
                field(e, "ui"),
            ],
        )
        .await?;
    }
    for u in list(&s, "uploads") {
        exec(
            c,
            "INSERT INTO ~.scene_draft_node_uploads (node_id, \"name\", sha256, \"size\", create_time) \
             VALUES (?, ?, ?, ?, ?)",
            vec![
                field(u, "node_id"),
                field(u, "name"),
                field(u, "sha256"),
                field(u, "size"),
                field(u, "create_time"),
            ],
        )
        .await?;
    }
    // Layout is shared with live: nodes and edges there move back too.
    exec(
        c,
        "UPDATE ~.scene_nodes n JOIN ~.scene_draft_nodes d ON d.id = n.id SET n.ui = d.ui \
         WHERE n.scene_id = ? AND d.scene_id = ?",
        vec![v(scene_id), v(scene_id)],
    )
    .await?;
    exec(
        c,
        "UPDATE ~.scene_edges l JOIN ~.scene_draft_edges d ON d.id = l.id SET l.ui = d.ui \
         WHERE l.scene_id = ? AND d.scene_id = ?",
        vec![v(scene_id), v(scene_id)],
    )
    .await?;
    Ok(())
}
