//! Draft undo history in SQLite: a state is a JSON snapshot of the draft's
//! rows, built and put back by SQLite's JSON functions. The rules (what a
//! step is, labels, groups, bounds) are `scene::service::draft::history`'s.

use flwrs_core::sqlite::SqlTime;
use flwrs_core::sqlite::rusqlite::{Connection, OptionalExtension, Result, params};

// Each part goes through `json(…)`: a subquery's result loses its JSON
// subtype in the SQLite we bundle (3.55), and would be embedded as a
// string.
const SNAPSHOT: &str = "SELECT json_object(
    'draft', json((SELECT json_object('base_revision', base_revision, 'name', \"name\", 'max_hops', max_hops,
                                 'defaults', defaults, 'groups', \"groups\", 'base_hash', base_hash, 'conflict', conflict)
              FROM scene_drafts WHERE scene_id = ?1)),
    'nodes', json((SELECT json_group_array(json_object('id', id, 'name', \"name\", 'type', \"type\", 'plugin_id', plugin_id,
                 'plugin_version', plugin_version, 'config', config, 'create_time', create_time,
                 'update_time', update_time, 'base_hash', base_hash, 'removed', removed,
                 'conflict', conflict, 'ui', ui))
              FROM (SELECT * FROM scene_draft_nodes WHERE scene_id = ?1 ORDER BY create_time, id))),
    'edges', json((SELECT json_group_array(json_object('id', id, 'name', \"name\", 'source_node_id', source_node_id,
                 'target_node_id', target_node_id, 'mapping', mapping, 'create_time', create_time,
                 'update_time', update_time, 'base_hash', base_hash, 'removed', removed,
                 'conflict', conflict, 'ui', ui))
              FROM (SELECT * FROM scene_draft_edges WHERE scene_id = ?1 ORDER BY create_time, id))),
    'uploads', json((SELECT json_group_array(json_object('node_id', u.node_id, 'name', u.\"name\", 'sha256', u.sha256,
                   'size', u.\"size\", 'create_time', u.create_time))
                FROM scene_draft_node_uploads u JOIN scene_draft_nodes n ON n.id = u.node_id
                WHERE n.scene_id = ?1)))";

/// The draft's state now, as a snapshot (equal snapshots = equal states).
pub(super) fn history_snapshot(c: &Connection, scene_id: &str) -> Result<String> {
    c.prepare_cached(SNAPSHOT)?
        .query_row([scene_id], |r| r.get(0))
}

/// The current state's seq.
pub(super) fn history_at(c: &Connection, scene_id: &str) -> Result<i64> {
    c.prepare_cached("SELECT history_at FROM scene_drafts WHERE scene_id = ?1")?
        .query_row([scene_id], |r| r.get(0))
}

/// Makes `seq` the current state.
pub(super) fn history_set_at(c: &Connection, scene_id: &str, seq: i64) -> Result<()> {
    c.execute(
        "UPDATE scene_drafts SET history_at = ?1 WHERE scene_id = ?2",
        params![seq, scene_id],
    )?;
    Ok(())
}

/// A state: its snapshot, undo group and label.
pub(super) fn history_state(
    c: &Connection,
    scene_id: &str,
    seq: i64,
) -> Result<Option<(String, Option<String>, String)>> {
    c.prepare_cached(
        "SELECT snapshot, undo_group, label FROM scene_draft_history WHERE scene_id = ?1 AND seq = ?2",
    )?
    .query_row(params![scene_id, seq], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .optional()
}

/// Drops the states after `at` (undone ones).
pub(super) fn history_drop_after(c: &Connection, scene_id: &str, at: i64) -> Result<()> {
    c.execute(
        "DELETE FROM scene_draft_history WHERE scene_id = ?1 AND seq > ?2",
        params![scene_id, at],
    )?;
    Ok(())
}

/// Drops one state.
pub(super) fn history_delete(c: &Connection, scene_id: &str, seq: i64) -> Result<()> {
    c.execute(
        "DELETE FROM scene_draft_history WHERE scene_id = ?1 AND seq = ?2",
        params![scene_id, seq],
    )?;
    Ok(())
}

/// Stores a state (and keeps the uploads it names from garbage collection).
pub(super) fn history_insert(
    c: &Connection,
    scene_id: &str,
    seq: i64,
    label: &str,
    group: Option<&str>,
    snapshot: &str,
) -> Result<()> {
    c.execute(
        "INSERT INTO scene_draft_history (scene_id, seq, label, undo_group, snapshot, \"size\") \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            scene_id,
            seq,
            label,
            group,
            snapshot,
            i64::try_from(snapshot.len()).unwrap_or(i64::MAX)
        ],
    )?;
    c.execute(
        "INSERT INTO scene_draft_history_uploads (scene_id, seq, \"name\", sha256) \
         SELECT ?1, ?2, json_extract(value, '$.name'), json_extract(value, '$.sha256') \
         FROM json_each(json_extract(?3, '$.uploads'))",
        params![scene_id, seq, snapshot],
    )?;
    Ok(())
}

/// Drops the oldest states beyond `max_steps` and `max_bytes` of snapshots
/// (never the current one, `at`).
pub(super) fn history_trim(
    c: &Connection,
    scene_id: &str,
    at: i64,
    max_steps: i64,
    max_bytes: i64,
) -> Result<()> {
    c.execute(
        "DELETE FROM scene_draft_history WHERE scene_id = ?1 AND seq <= ?2",
        params![scene_id, at - max_steps],
    )?;
    loop {
        let (total, oldest): (i64, i64) = c
            .prepare_cached(
                "SELECT COALESCE(SUM(\"size\"), 0), COALESCE(MIN(seq), 0) FROM scene_draft_history WHERE scene_id = ?1",
            )?
            .query_row([scene_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if total <= max_bytes || oldest >= at {
            return Ok(());
        }
        c.execute(
            "DELETE FROM scene_draft_history WHERE scene_id = ?1 AND seq = ?2",
            params![scene_id, oldest],
        )?;
    }
}

/// Whether there's a state before `at`.
pub(super) fn history_has_before(c: &Connection, scene_id: &str, at: i64) -> Result<bool> {
    c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM scene_draft_history WHERE scene_id = ?1 AND seq < ?2)",
    )?
    .query_row(params![scene_id, at], |r| r.get(0))
}

/// A state's label.
pub(super) fn history_label(c: &Connection, scene_id: &str, seq: i64) -> Result<Option<String>> {
    c.prepare_cached("SELECT label FROM scene_draft_history WHERE scene_id = ?1 AND seq = ?2")?
        .query_row(params![scene_id, seq], |r| r.get(0))
        .optional()
}

/// The state just before (`back`) or after `at`: its seq and snapshot.
pub(super) fn history_next(
    c: &Connection,
    scene_id: &str,
    at: i64,
    back: bool,
) -> Result<Option<(i64, String)>> {
    let sql = if back {
        "SELECT seq, snapshot FROM scene_draft_history WHERE scene_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT 1"
    } else {
        "SELECT seq, snapshot FROM scene_draft_history WHERE scene_id = ?1 AND seq > ?2 ORDER BY seq LIMIT 1"
    };
    c.prepare_cached(sql)?
        .query_row(params![scene_id, at], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
}

/// After an undo or redo: `seq` is the current state, the draft changed now,
/// and a submit's mark no longer applies.
pub(super) fn history_moved(c: &Connection, scene_id: &str, seq: i64) -> Result<()> {
    c.execute(
        "UPDATE scene_drafts SET history_at = ?1, update_time = ?2, submit_state = NULL, \
             submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL \
         WHERE scene_id = ?3",
        params![seq, SqlTime(chrono::Local::now()), scene_id],
    )?;
    Ok(())
}

/// Puts a snapshot's rows in place of the draft's (layout shared with live
/// moves back there too).
pub(super) fn history_restore(c: &Connection, scene_id: &str, snapshot: &str) -> Result<()> {
    // A node's edges and uploads go with it (cascade).
    c.execute(
        "DELETE FROM scene_draft_edges WHERE scene_id = ?1",
        params![scene_id],
    )?;
    c.execute(
        "DELETE FROM scene_draft_nodes WHERE scene_id = ?1",
        params![scene_id],
    )?;
    c.execute(
        "UPDATE scene_drafts SET base_revision = json_extract(?2, '$.draft.base_revision'), \
             \"name\" = json_extract(?2, '$.draft.name'), max_hops = json_extract(?2, '$.draft.max_hops'), \
             defaults = json_extract(?2, '$.draft.defaults'), \"groups\" = COALESCE(json_extract(?2, '$.draft.groups'), '[]'), base_hash = json_extract(?2, '$.draft.base_hash'), \
             conflict = json_extract(?2, '$.draft.conflict') \
         WHERE scene_id = ?1",
        params![scene_id, snapshot],
    )?;
    c.execute(
        "INSERT INTO scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         SELECT json_extract(value, '$.id'), json_extract(value, '$.name'), ?1, json_extract(value, '$.type'), \
             json_extract(value, '$.plugin_id'), json_extract(value, '$.plugin_version'), json_extract(value, '$.config'), \
             json_extract(value, '$.create_time'), json_extract(value, '$.update_time'), json_extract(value, '$.base_hash'), \
             json_extract(value, '$.removed'), json_extract(value, '$.conflict'), json_extract(value, '$.ui') \
         FROM json_each(json_extract(?2, '$.nodes'))",
        params![scene_id, snapshot],
    )?;
    c.execute(
        "INSERT INTO scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         SELECT json_extract(value, '$.id'), json_extract(value, '$.name'), ?1, json_extract(value, '$.source_node_id'), \
             json_extract(value, '$.target_node_id'), json_extract(value, '$.mapping'), json_extract(value, '$.create_time'), \
             json_extract(value, '$.update_time'), json_extract(value, '$.base_hash'), json_extract(value, '$.removed'), \
             json_extract(value, '$.conflict'), json_extract(value, '$.ui') \
         FROM json_each(json_extract(?2, '$.edges'))",
        params![scene_id, snapshot],
    )?;
    c.execute(
        "INSERT INTO scene_draft_node_uploads (node_id, \"name\", sha256, \"size\", create_time) \
         SELECT json_extract(value, '$.node_id'), json_extract(value, '$.name'), json_extract(value, '$.sha256'), \
             json_extract(value, '$.size'), json_extract(value, '$.create_time') \
         FROM json_each(json_extract(?1, '$.uploads'))",
        params![snapshot],
    )?;
    // Layout is shared with live: nodes and edges there move back too.
    c.execute(
        "UPDATE scene_nodes SET ui = (SELECT d.ui FROM scene_draft_nodes d WHERE d.id = scene_nodes.id) \
         WHERE scene_id = ?1 AND id IN (SELECT id FROM scene_draft_nodes WHERE scene_id = ?1)",
        params![scene_id],
    )?;
    c.execute(
        "UPDATE scene_edges SET ui = (SELECT d.ui FROM scene_draft_edges d WHERE d.id = scene_edges.id) \
         WHERE scene_id = ?1 AND id IN (SELECT id FROM scene_draft_edges WHERE scene_id = ?1)",
        params![scene_id],
    )?;
    Ok(())
}
