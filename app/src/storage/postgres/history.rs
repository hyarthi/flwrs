//! Draft undo history in Postgres: a state is a JSON snapshot of the
//! draft's rows, built and put back by Postgres' JSON functions, shaped as
//! the SQLite backend shapes it (`removed` as 0 / 1, JSON columns as their
//! text). The rules are `scene::service::draft::history`'s.

use super::{Client, Result, exec, one, opt};
use flwrs_core::postgres::{JsonParam, JsonText};

const SNAPSHOT: &str = "SELECT jsonb_build_object(
    'draft', (SELECT jsonb_build_object('base_revision', base_revision, 'name', \"name\", 'max_hops', max_hops,
                  'defaults', defaults::text, 'groups', \"groups\"::text, 'base_hash', base_hash,
                  'conflict', conflict)
              FROM ~.scene_drafts WHERE scene_id = $1),
    'nodes', COALESCE((SELECT jsonb_agg(jsonb_build_object('id', id, 'name', \"name\", 'type', \"type\",
                 'plugin_id', plugin_id, 'plugin_version', plugin_version, 'config', config::text,
                 'create_time', create_time, 'update_time', update_time, 'base_hash', base_hash,
                 'removed', removed::int, 'conflict', conflict, 'ui', ui::text) ORDER BY create_time, id)
              FROM ~.scene_draft_nodes WHERE scene_id = $1), '[]'::jsonb),
    'edges', COALESCE((SELECT jsonb_agg(jsonb_build_object('id', id, 'name', \"name\",
                 'source_node_id', source_node_id, 'target_node_id', target_node_id,
                 'mapping', mapping::text,
                 'create_time', create_time, 'update_time', update_time, 'base_hash', base_hash,
                 'removed', removed::int, 'conflict', conflict, 'ui', ui::text) ORDER BY create_time, id)
              FROM ~.scene_draft_edges WHERE scene_id = $1), '[]'::jsonb),
    'uploads', COALESCE((SELECT jsonb_agg(jsonb_build_object('node_id', u.node_id, 'name', u.\"name\",
                   'sha256', u.sha256, 'size', u.\"size\", 'create_time', u.create_time)
                   ORDER BY u.node_id, u.\"name\")
                FROM ~.scene_draft_node_uploads u JOIN ~.scene_draft_nodes n ON n.id = u.node_id
                WHERE n.scene_id = $1), '[]'::jsonb))::text";

/// The draft's state now, as a snapshot (equal snapshots = equal states).
pub(super) async fn history_snapshot(c: &impl Client, scene_id: &str) -> Result<String> {
    one(c, SNAPSHOT, &[&scene_id], |r| Ok(r.try_get(0)?)).await
}

/// The current state's seq.
pub(super) async fn history_at(c: &impl Client, scene_id: &str) -> Result<i64> {
    one(
        c,
        "SELECT history_at FROM ~.scene_drafts WHERE scene_id = $1",
        &[&scene_id],
        |r| Ok(r.try_get(0)?),
    )
    .await
}

/// Makes `seq` the current state.
pub(super) async fn history_set_at(c: &impl Client, scene_id: &str, seq: i64) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET history_at = $1 WHERE scene_id = $2",
        &[&seq, &scene_id],
    )
    .await?;
    Ok(())
}

/// A state: its snapshot, undo group and label.
pub(super) async fn history_state(
    c: &impl Client,
    scene_id: &str,
    seq: i64,
) -> Result<Option<(String, Option<String>, String)>> {
    opt(
        c,
        "SELECT snapshot, undo_group, label FROM ~.scene_draft_history WHERE scene_id = $1 AND seq = $2",
        &[&scene_id, &seq],
        |r| Ok((r.try_get::<_, JsonText>(0)?.0, r.try_get(1)?, r.try_get(2)?)),
    )
    .await
}

/// Drops the states after `at` (undone ones).
pub(super) async fn history_drop_after(c: &impl Client, scene_id: &str, at: i64) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_draft_history WHERE scene_id = $1 AND seq > $2",
        &[&scene_id, &at],
    )
    .await?;
    Ok(())
}

/// Drops one state.
pub(super) async fn history_delete(c: &impl Client, scene_id: &str, seq: i64) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_draft_history WHERE scene_id = $1 AND seq = $2",
        &[&scene_id, &seq],
    )
    .await?;
    Ok(())
}

/// Stores a state (and keeps the uploads it names from garbage collection).
pub(super) async fn history_insert(
    c: &impl Client,
    scene_id: &str,
    seq: i64,
    label: &str,
    group: Option<&str>,
    snapshot: &str,
) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_draft_history (scene_id, seq, label, undo_group, snapshot, \"size\") \
         VALUES ($1, $2, $3, $4, $5, $6)",
        &[
            &scene_id,
            &seq,
            &label,
            &group,
            &JsonParam(snapshot),
            &i64::try_from(snapshot.len()).unwrap_or(i64::MAX),
        ],
    )
    .await?;
    exec(
        c,
        "INSERT INTO ~.scene_draft_history_uploads (scene_id, seq, \"name\", sha256) \
         SELECT $1, $2, e->>'name', e->>'sha256' \
         FROM jsonb_array_elements(($3::text::jsonb)->'uploads') e",
        &[&scene_id, &seq, &snapshot],
    )
    .await?;
    Ok(())
}

/// Drops the oldest states beyond `max_steps` and `max_bytes` of snapshots
/// (never the current one, `at`).
pub(super) async fn history_trim(
    c: &impl Client,
    scene_id: &str,
    at: i64,
    max_steps: i64,
    max_bytes: i64,
) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_draft_history WHERE scene_id = $1 AND seq <= $2",
        &[&scene_id, &(at - max_steps)],
    )
    .await?;
    loop {
        let (total, oldest): (i64, i64) = one(
            c,
            "SELECT COALESCE(SUM(\"size\"), 0)::bigint, COALESCE(MIN(seq), 0) \
             FROM ~.scene_draft_history WHERE scene_id = $1",
            &[&scene_id],
            |r| Ok((r.try_get(0)?, r.try_get(1)?)),
        )
        .await?;
        if total <= max_bytes || oldest >= at {
            return Ok(());
        }
        history_delete(c, scene_id, oldest).await?;
    }
}

/// Whether there's a state before `at`.
pub(super) async fn history_has_before(c: &impl Client, scene_id: &str, at: i64) -> Result<bool> {
    one(
        c,
        "SELECT EXISTS (SELECT 1 FROM ~.scene_draft_history WHERE scene_id = $1 AND seq < $2)",
        &[&scene_id, &at],
        |r| Ok(r.try_get(0)?),
    )
    .await
}

/// A state's label.
pub(super) async fn history_label(
    c: &impl Client,
    scene_id: &str,
    seq: i64,
) -> Result<Option<String>> {
    opt(
        c,
        "SELECT label FROM ~.scene_draft_history WHERE scene_id = $1 AND seq = $2",
        &[&scene_id, &seq],
        |r| Ok(r.try_get(0)?),
    )
    .await
}

/// The state just before (`back`) or after `at`: its seq and snapshot.
pub(super) async fn history_next(
    c: &impl Client,
    scene_id: &str,
    at: i64,
    back: bool,
) -> Result<Option<(i64, String)>> {
    let sql = if back {
        "SELECT seq, snapshot FROM ~.scene_draft_history WHERE scene_id = $1 AND seq < $2 ORDER BY seq DESC LIMIT 1"
    } else {
        "SELECT seq, snapshot FROM ~.scene_draft_history WHERE scene_id = $1 AND seq > $2 ORDER BY seq LIMIT 1"
    };
    opt(c, sql, &[&scene_id, &at], |r| {
        Ok((r.try_get(0)?, r.try_get::<_, JsonText>(1)?.0))
    })
    .await
}

/// After an undo or redo: `seq` is the current state, the draft changed now,
/// and a submit's mark no longer applies.
pub(super) async fn history_moved(c: &impl Client, scene_id: &str, seq: i64) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_drafts SET history_at = $1, update_time = $2, submit_state = NULL, \
             submit_problems = NULL, submit_message = NULL, submit_time = NULL, submit_id = NULL \
         WHERE scene_id = $3",
        &[&seq, &chrono::Local::now(), &scene_id],
    )
    .await?;
    Ok(())
}

/// Puts a snapshot's rows in place of the draft's (layout shared with live
/// moves back there too).
pub(super) async fn history_restore(c: &impl Client, scene_id: &str, snapshot: &str) -> Result<()> {
    // A node's edges and uploads go with it (cascade).
    exec(
        c,
        "DELETE FROM ~.scene_draft_edges WHERE scene_id = $1",
        &[&scene_id],
    )
    .await?;
    exec(
        c,
        "DELETE FROM ~.scene_draft_nodes WHERE scene_id = $1",
        &[&scene_id],
    )
    .await?;
    exec(
        c,
        "UPDATE ~.scene_drafts SET base_revision = (s->'draft'->>'base_revision')::bigint, \
             \"name\" = s->'draft'->>'name', max_hops = (s->'draft'->>'max_hops')::bigint, \
             defaults = (s->'draft'->>'defaults')::jsonb, \
             \"groups\" = COALESCE(s->'draft'->>'groups', '[]')::jsonb, \
             base_hash = s->'draft'->>'base_hash', conflict = s->'draft'->>'conflict' \
         FROM (SELECT $2::text::jsonb AS s) x \
         WHERE scene_id = $1",
        &[&scene_id, &snapshot],
    )
    .await?;
    exec(
        c,
        "INSERT INTO ~.scene_draft_nodes (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         SELECT e->>'id', e->>'name', $1, e->>'type', e->>'plugin_id', e->>'plugin_version', (e->>'config')::jsonb, \
             (e->>'create_time')::timestamptz, (e->>'update_time')::timestamptz, e->>'base_hash', \
             (e->>'removed')::int = 1, e->>'conflict', (e->>'ui')::jsonb \
         FROM jsonb_array_elements(($2::text::jsonb)->'nodes') WITH ORDINALITY AS t(e, i) ORDER BY i",
        &[&scene_id, &snapshot],
    )
    .await?;
    exec(
        c,
        "INSERT INTO ~.scene_draft_edges (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
             create_time, update_time, base_hash, removed, conflict, ui) \
         SELECT e->>'id', e->>'name', $1, e->>'source_node_id', e->>'target_node_id', (e->>'mapping')::jsonb, \
             (e->>'create_time')::timestamptz, (e->>'update_time')::timestamptz, e->>'base_hash', \
             (e->>'removed')::int = 1, e->>'conflict', (e->>'ui')::jsonb \
         FROM jsonb_array_elements(($2::text::jsonb)->'edges') WITH ORDINALITY AS t(e, i) ORDER BY i",
        &[&scene_id, &snapshot],
    )
    .await?;
    exec(
        c,
        "INSERT INTO ~.scene_draft_node_uploads (node_id, \"name\", sha256, \"size\", create_time) \
         SELECT e->>'node_id', e->>'name', e->>'sha256', (e->>'size')::bigint, \
             (e->>'create_time')::timestamptz \
         FROM jsonb_array_elements(($1::text::jsonb)->'uploads') e",
        &[&snapshot],
    )
    .await?;
    // Layout is shared with live: nodes and edges there move back too.
    exec(
        c,
        "UPDATE ~.scene_nodes n SET ui = d.ui FROM ~.scene_draft_nodes d \
         WHERE d.id = n.id AND n.scene_id = $1 AND d.scene_id = $1",
        &[&scene_id],
    )
    .await?;
    exec(
        c,
        "UPDATE ~.scene_edges l SET ui = d.ui FROM ~.scene_draft_edges d \
         WHERE d.id = l.id AND l.scene_id = $1 AND d.scene_id = $1",
        &[&scene_id],
    )
    .await?;
    Ok(())
}
