//! Draft undo history in SQLite: a state is a JSON snapshot of the draft's
//! rows, built and put back by SQLite's JSON functions. The rules (what a
//! step is, labels, groups, bounds) are `scene::service::draft::history`'s.

use sqlx::SqliteConnection;

const SNAPSHOT: &str = "SELECT json_object(
    'draft', (SELECT json_object('base_revision', base_revision, 'name', \"name\", 'max_hops', max_hops,
                                 'defaults', defaults, 'groups', \"groups\", 'base_hash', base_hash, 'conflict', conflict)
              FROM scene_drafts WHERE scene_id = $1),
    'nodes', (SELECT json_group_array(json_object('id', id, 'name', \"name\", 'type', \"type\", 'plugin_id', plugin_id,
                 'plugin_version', plugin_version, 'config', config, 'create_time', create_time,
                 'update_time', update_time, 'base_hash', base_hash, 'removed', removed,
                 'conflict', conflict, 'ui', ui))
              FROM (SELECT * FROM scene_draft_nodes WHERE scene_id = $1 ORDER BY create_time, id)),
    'edges', (SELECT json_group_array(json_object('id', id, 'name', \"name\", 'source_node_id', source_node_id,
                 'target_node_id', target_node_id, 'mapping', mapping, 'create_time', create_time,
                 'update_time', update_time, 'base_hash', base_hash, 'removed', removed,
                 'conflict', conflict, 'ui', ui))
              FROM (SELECT * FROM scene_draft_edges WHERE scene_id = $1 ORDER BY create_time, id)),
    'uploads', (SELECT json_group_array(json_object('node_id', u.node_id, 'name', u.\"name\", 'sha256', u.sha256,
                   'size', u.\"size\", 'create_time', u.create_time))
                FROM scene_draft_node_uploads u JOIN scene_draft_nodes n ON n.id = u.node_id
                WHERE n.scene_id = $1))";

/// The draft's state now, as a snapshot (equal snapshots = equal states).
pub(super) async fn history_snapshot(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar::<_, String>(SNAPSHOT)
        .bind(scene_id)
        .fetch_one(conn)
        .await
}

/// The current state's seq.
pub(super) async fn history_at(
    conn: &mut SqliteConnection,
    scene_id: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT history_at FROM scene_drafts WHERE scene_id = $1")
        .bind(scene_id)
        .fetch_one(conn)
        .await
}

/// Makes `seq` the current state.
pub(super) async fn history_set_at(
    conn: &mut SqliteConnection,
    scene_id: &str,
    seq: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE scene_drafts SET history_at = $1 WHERE scene_id = $2")
        .bind(seq)
        .bind(scene_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// A state: its snapshot, undo group and label.
pub(super) async fn history_state(
    conn: &mut SqliteConnection,
    scene_id: &str,
    seq: i64,
) -> Result<Option<(String, Option<String>, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT snapshot, undo_group, label FROM scene_draft_history WHERE scene_id = $1 AND seq = $2",
    )
    .bind(scene_id)
    .bind(seq)
    .fetch_optional(conn)
    .await
}

/// Drops the states after `at` (undone ones).
pub(super) async fn history_drop_after(
    conn: &mut SqliteConnection,
    scene_id: &str,
    at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM scene_draft_history WHERE scene_id = $1 AND seq > $2")
        .bind(scene_id)
        .bind(at)
        .execute(conn)
        .await?;
    Ok(())
}

/// Drops one state.
pub(super) async fn history_delete(
    conn: &mut SqliteConnection,
    scene_id: &str,
    seq: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM scene_draft_history WHERE scene_id = $1 AND seq = $2")
        .bind(scene_id)
        .bind(seq)
        .execute(conn)
        .await?;
    Ok(())
}

/// Stores a state (and keeps the uploads it names from garbage collection).
pub(super) async fn history_insert(
    conn: &mut SqliteConnection,
    scene_id: &str,
    seq: i64,
    label: &str,
    group: Option<&str>,
    snapshot: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO scene_draft_history (scene_id, seq, label, undo_group, snapshot, \"size\") \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(scene_id)
    .bind(seq)
    .bind(label)
    .bind(group)
    .bind(snapshot)
    .bind(i64::try_from(snapshot.len()).unwrap_or(i64::MAX))
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO scene_draft_history_uploads (scene_id, seq, \"name\", sha256) \
         SELECT $1, $2, json_extract(value, '$.name'), json_extract(value, '$.sha256') \
         FROM json_each(json_extract($3, '$.uploads'))",
    )
    .bind(scene_id)
    .bind(seq)
    .bind(snapshot)
    .execute(conn)
    .await?;
    Ok(())
}

/// Drops the oldest states beyond `max_steps` and `max_bytes` of snapshots
/// (never the current one, `at`).
pub(super) async fn history_trim(
    conn: &mut SqliteConnection,
    scene_id: &str,
    at: i64,
    max_steps: i64,
    max_bytes: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM scene_draft_history WHERE scene_id = $1 AND seq <= $2")
        .bind(scene_id)
        .bind(at - max_steps)
        .execute(&mut *conn)
        .await?;
    loop {
        let (total, oldest): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(\"size\"), 0), COALESCE(MIN(seq), 0) FROM scene_draft_history WHERE scene_id = $1",
        )
        .bind(scene_id)
        .fetch_one(&mut *conn)
        .await?;
        if total <= max_bytes || oldest >= at {
            return Ok(());
        }
        sqlx::query("DELETE FROM scene_draft_history WHERE scene_id = $1 AND seq = $2")
            .bind(scene_id)
            .bind(oldest)
            .execute(&mut *conn)
            .await?;
    }
}

/// Whether there's a state before `at`.
pub(super) async fn history_has_before(
    conn: &mut SqliteConnection,
    scene_id: &str,
    at: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM scene_draft_history WHERE scene_id = $1 AND seq < $2)",
    )
    .bind(scene_id)
    .bind(at)
    .fetch_one(conn)
    .await
}

/// A state's label.
pub(super) async fn history_label(
    conn: &mut SqliteConnection,
    scene_id: &str,
    seq: i64,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT label FROM scene_draft_history WHERE scene_id = $1 AND seq = $2")
        .bind(scene_id)
        .bind(seq)
        .fetch_optional(conn)
        .await
}

/// The state just before (`back`) or after `at`: its seq and snapshot.
pub(super) async fn history_next(
    conn: &mut SqliteConnection,
    scene_id: &str,
    at: i64,
    back: bool,
) -> Result<Option<(i64, String)>, sqlx::Error> {
    if back {
        sqlx::query_as("SELECT seq, snapshot FROM scene_draft_history WHERE scene_id = $1 AND seq < $2 ORDER BY seq DESC LIMIT 1")
    } else {
        sqlx::query_as("SELECT seq, snapshot FROM scene_draft_history WHERE scene_id = $1 AND seq > $2 ORDER BY seq LIMIT 1")
    }
    .bind(scene_id)
    .bind(at)
    .fetch_optional(conn)
    .await
}

/// After an undo or redo: `seq` is the current state, the draft changed now,
/// and a submit's mark no longer applies.
pub(super) async fn history_moved(
    conn: &mut SqliteConnection,
    scene_id: &str,
    seq: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE scene_drafts SET history_at = $1, update_time = $2, submit_state = NULL, \
             submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL \
         WHERE scene_id = $3",
    )
    .bind(seq)
    .bind(chrono::Local::now())
    .bind(scene_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Puts a snapshot's rows in place of the draft's (layout shared with live
/// moves back there too).
pub(super) async fn history_restore(
    conn: &mut SqliteConnection,
    scene_id: &str,
    snapshot: &str,
) -> Result<(), sqlx::Error> {
    // A node's edges and uploads go with it (cascade).
    sqlx::query("DELETE FROM scene_draft_edges WHERE scene_id = $1")
        .bind(scene_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM scene_draft_nodes WHERE scene_id = $1")
        .bind(scene_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE scene_drafts SET base_revision = json_extract($2, '$.draft.base_revision'), \
             \"name\" = json_extract($2, '$.draft.name'), max_hops = json_extract($2, '$.draft.max_hops'), \
             defaults = json_extract($2, '$.draft.defaults'), \"groups\" = COALESCE(json_extract($2, '$.draft.groups'), '[]'), base_hash = json_extract($2, '$.draft.base_hash'), \
             conflict = json_extract($2, '$.draft.conflict') \
         WHERE scene_id = $1",
    )
    .bind(scene_id)
    .bind(snapshot)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         SELECT json_extract(value, '$.id'), json_extract(value, '$.name'), $1, json_extract(value, '$.type'), \
             json_extract(value, '$.plugin_id'), json_extract(value, '$.plugin_version'), json_extract(value, '$.config'), \
             json_extract(value, '$.create_time'), json_extract(value, '$.update_time'), json_extract(value, '$.base_hash'), \
             json_extract(value, '$.removed'), json_extract(value, '$.conflict'), json_extract(value, '$.ui') \
         FROM json_each(json_extract($2, '$.nodes'))",
    )
    .bind(scene_id)
    .bind(snapshot)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         SELECT json_extract(value, '$.id'), json_extract(value, '$.name'), $1, json_extract(value, '$.source_node_id'), \
             json_extract(value, '$.target_node_id'), json_extract(value, '$.mapping'), json_extract(value, '$.create_time'), \
             json_extract(value, '$.update_time'), json_extract(value, '$.base_hash'), json_extract(value, '$.removed'), \
             json_extract(value, '$.conflict'), json_extract(value, '$.ui') \
         FROM json_each(json_extract($2, '$.edges'))",
    )
    .bind(scene_id)
    .bind(snapshot)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO scene_draft_node_uploads (node_id, \"name\", sha256, \"size\", create_time) \
         SELECT json_extract(value, '$.node_id'), json_extract(value, '$.name'), json_extract(value, '$.sha256'), \
             json_extract(value, '$.size'), json_extract(value, '$.create_time') \
         FROM json_each(json_extract($1, '$.uploads'))",
    )
    .bind(snapshot)
    .execute(&mut *conn)
    .await?;
    // Layout is shared with live: nodes and edges there move back too.
    sqlx::query(
        "UPDATE scene_nodes SET ui = (SELECT d.ui FROM scene_draft_nodes d WHERE d.id = scene_nodes.id) \
         WHERE scene_id = $1 AND id IN (SELECT id FROM scene_draft_nodes WHERE scene_id = $1)",
    )
    .bind(scene_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE scene_edges SET ui = (SELECT d.ui FROM scene_draft_edges d WHERE d.id = scene_edges.id) \
         WHERE scene_id = $1 AND id IN (SELECT id FROM scene_draft_edges WHERE scene_id = $1)",
    )
    .bind(scene_id)
    .execute(conn)
    .await?;
    Ok(())
}
