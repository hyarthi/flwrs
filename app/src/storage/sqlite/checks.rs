//! Stored checks, check keys and scene states (`CheckOps`).

use super::rows::{all, search_cond};
use crate::storage::{AttentionRow, CheckRow, PageQuery, StateCounts, StateRow, StoredCheck};
use flwrs_core::sqlite::Json;
use flwrs_core::sqlite::rusqlite::types::Value;
use flwrs_core::sqlite::rusqlite::{Connection, Result, params, params_from_iter};

pub(super) fn stale_checks(c: &Connection) -> Result<Vec<String>> {
    all(
        c,
        "SELECT s.id FROM scenes s LEFT JOIN scene_checks c ON c.scene_id = s.id \
         WHERE c.scene_id IS NULL OR c.revision <> s.revision OR c.enabled <> s.enabled \
         ORDER BY s.id",
        [],
        |r| r.get(0),
    )
}

pub(super) fn all_scene_ids(c: &Connection) -> Result<Vec<String>> {
    all(c, "SELECT id FROM scenes ORDER BY id", [], |r| r.get(0))
}

pub(super) fn check_keys(c: &Connection, scene_id: &str) -> Result<Vec<String>> {
    all(
        c,
        "SELECT check_key FROM scene_check_keys WHERE scene_id = ?1 ORDER BY check_key",
        [scene_id],
        |r| r.get(0),
    )
}

pub(super) fn set_check_keys(c: &Connection, scene_id: &str, keys: &[String]) -> Result<()> {
    c.prepare_cached("DELETE FROM scene_check_keys WHERE scene_id = ?1")?
        .execute([scene_id])?;
    let mut insert = c.prepare_cached(
        "INSERT OR IGNORE INTO scene_check_keys (scene_id, check_key) \
         SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM scenes WHERE id = ?1)",
    )?;
    for key in keys {
        insert.execute([scene_id, key])?;
    }
    Ok(())
}

pub(super) fn scenes_with_keys(
    c: &Connection,
    except: &str,
    exact: &[String],
    prefixes: &[String],
    enabled_only: bool,
) -> Result<Vec<String>> {
    if exact.is_empty() && prefixes.is_empty() {
        return Ok(vec![]);
    }
    let mut values: Vec<Value> = vec![Value::Text(except.to_string())];
    let mut any = vec![];
    for key in exact {
        values.push(Value::Text(key.clone()));
        any.push(format!("k.check_key = ?{}", values.len()));
    }
    for prefix in prefixes {
        values.push(Value::Text(crate::storage::like_prefix(prefix)));
        any.push(format!("k.check_key LIKE ?{} ESCAPE '!'", values.len()));
    }
    let sql = format!(
        "SELECT DISTINCT k.scene_id FROM scene_check_keys k JOIN scenes s ON s.id = k.scene_id \
         WHERE k.scene_id <> ?1{} AND ({}) ORDER BY k.scene_id",
        if enabled_only { " AND s.enabled" } else { "" },
        any.join(" OR ")
    );
    all(c, &sql, params_from_iter(values), |r| r.get(0))
}

pub(super) fn mark_checks_stale(c: &Connection, scene_ids: &[String]) -> Result<()> {
    let mut stmt = c.prepare_cached("UPDATE scene_checks SET revision = -1 WHERE scene_id = ?1")?;
    for id in scene_ids {
        stmt.execute([id])?;
    }
    Ok(())
}

pub(super) fn put_check(c: &Connection, row: &CheckRow) -> Result<()> {
    c.prepare_cached(
        "INSERT INTO scene_checks (scene_id, revision, enabled, problem_count, warning_count, \
             problems, warnings, summary, mobility, check_time) \
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, CURRENT_TIMESTAMP \
         WHERE EXISTS (SELECT 1 FROM scenes WHERE id = ?1) \
         ON CONFLICT (scene_id) DO UPDATE SET revision = excluded.revision, \
             enabled = excluded.enabled, problem_count = excluded.problem_count, \
             warning_count = excluded.warning_count, problems = excluded.problems, \
             warnings = excluded.warnings, summary = excluded.summary, \
             mobility = excluded.mobility, check_time = excluded.check_time",
    )?
    .execute(params![
        row.scene_id,
        row.revision,
        row.enabled,
        row.problems.len() as i64,
        row.warnings.len() as i64,
        Json(&row.problems),
        Json(&row.warnings),
        row.summary,
        row.mobility,
    ])?;
    Ok(())
}

/// A stored check's lists, read from a row's `check_problems` /
/// `check_warnings` (NULL: none stored).
pub(super) fn stored_check(
    r: &flwrs_core::sqlite::rusqlite::Row<'_>,
) -> Result<Option<StoredCheck>> {
    let problems: Option<Json<Vec<String>>> = r.get("check_problems")?;
    let warnings: Option<Json<Vec<String>>> = r.get("check_warnings")?;
    Ok(problems.map(|p| StoredCheck {
        problems: p.0,
        warnings: warnings.map(|w| w.0).unwrap_or_default(),
    }))
}

pub(super) fn put_state(c: &Connection, row: &StateRow, alive: Option<&str>) -> Result<bool> {
    let n = c
        .prepare_cached(
            "INSERT INTO scene_states (scene_id, instance_id, state, level, reason, update_time) \
             SELECT ?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP \
             WHERE EXISTS (SELECT 1 FROM scenes WHERE id = ?1) \
             ON CONFLICT (scene_id) DO UPDATE SET instance_id = excluded.instance_id, \
                 state = excluded.state, level = excluded.level, reason = excluded.reason, \
                 update_time = excluded.update_time \
             WHERE ?6 IS NULL OR scene_states.instance_id = excluded.instance_id \
                 OR scene_states.instance_id NOT IN (SELECT value FROM json_each(?6))",
        )?
        .execute(params![
            row.scene_id,
            row.instance_id,
            row.state,
            row.level,
            row.reason,
            alive
        ])?;
    Ok(n > 0)
}

pub(super) fn delete_state(c: &Connection, scene_id: &str, instance_id: &str) -> Result<()> {
    c.prepare_cached("DELETE FROM scene_states WHERE scene_id = ?1 AND instance_id = ?2")?
        .execute([scene_id, instance_id])?;
    Ok(())
}

pub(super) fn states_of(c: &Connection, instance_id: &str) -> Result<Vec<StateRow>> {
    all(
        c,
        "SELECT scene_id, instance_id, state, level, reason FROM scene_states WHERE instance_id = ?1",
        [instance_id],
        |r| {
            Ok(StateRow {
                scene_id: r.get(0)?,
                instance_id: r.get(1)?,
                state: r.get(2)?,
                level: r.get(3)?,
                reason: r.get(4)?,
            })
        },
    )
}

pub(super) fn clear_states(c: &Connection, instance_id: Option<&str>) -> Result<()> {
    match instance_id {
        Some(id) => c
            .prepare_cached("DELETE FROM scene_states WHERE instance_id = ?1")?
            .execute([id])?,
        None => c.prepare_cached("DELETE FROM scene_states")?.execute([])?,
    };
    Ok(())
}

/// `st`'s instance counts (`alive`), its values numbered from `values`'s end.
fn live_cond(alive: &Option<Vec<String>>, values: &mut Vec<Value>) -> String {
    match alive {
        None => "1 = 1".into(),
        Some(ids) if ids.is_empty() => "1 = 0".into(),
        Some(ids) => {
            let marks: Vec<String> = ids
                .iter()
                .map(|id| {
                    values.push(Value::Text(id.clone()));
                    format!("?{}", values.len())
                })
                .collect();
            format!("st.instance_id IN ({})", marks.join(", "))
        }
    }
}

pub(super) fn state_counts(c: &Connection, alive: Option<Vec<String>>) -> Result<StateCounts> {
    let mut values = vec![];
    let live = live_cond(&alive, &mut values);
    let sql = format!(
        "SELECT COUNT(*), \
             COALESCE(SUM(CASE WHEN st.state = 'RUNNING' THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN st.state = 'WAITING' THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN st.state = 'FAILED' THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN st.scene_id IS NULL AND s.enabled THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN st.scene_id IS NULL AND NOT s.enabled THEN 1 ELSE 0 END), 0) \
         FROM scenes s LEFT JOIN scene_states st ON st.scene_id = s.id AND {live}"
    );
    c.prepare_cached(&sql)?
        .query_row(params_from_iter(values), |r| {
            Ok(StateCounts {
                total: r.get(0)?,
                running: r.get(1)?,
                waiting: r.get(2)?,
                failed: r.get(3)?,
                not_running: r.get(4)?,
                disabled: r.get(5)?,
            })
        })
}

/// The attention rows as one relation `a` (scene_id, scene_name, level,
/// reason, instance_id, tag), its values added to `values`.
fn attention_rows(alive: &Option<Vec<String>>, values: &mut Vec<Value>) -> String {
    let live = live_cond(alive, values);
    format!(
        "SELECT c.scene_id, s.\"name\" AS scene_name, \
             CASE WHEN s.enabled THEN 'danger' ELSE 'warn' END AS level, \
             c.summary AS reason, NULL AS instance_id \
           FROM scene_checks c JOIN scenes s ON s.id = c.scene_id WHERE c.problem_count > 0 \
         UNION ALL \
         SELECT st.scene_id, s.\"name\", st.level, st.reason, st.instance_id \
           FROM scene_states st JOIN scenes s ON s.id = st.scene_id \
           WHERE st.level IS NOT NULL AND {live} \
         UNION ALL \
         SELECT st.scene_id, s.\"name\", 'warn', 'no recent report from its instance', st.instance_id \
           FROM scene_states st JOIN scenes s ON s.id = st.scene_id \
           WHERE s.enabled AND NOT ({live}) \
         UNION ALL \
         SELECT s.id, s.\"name\", 'warn', 'enabled, but not running', NULL FROM scenes s \
           WHERE s.enabled AND NOT EXISTS (SELECT 1 FROM scene_states st WHERE st.scene_id = s.id)"
    )
}

pub(super) fn attention_page(
    c: &Connection,
    q: &PageQuery,
    alive: Option<Vec<String>>,
) -> Result<(Vec<AttentionRow>, i64)> {
    let patterns = q.like_patterns();
    let mut values: Vec<Value> = patterns.into_iter().map(Value::Text).collect();
    let cond = search_cond(
        &[
            "scene_name",
            "reason",
            "CASE level WHEN 'danger' THEN 'error' ELSE 'warning' END",
        ],
        values.len(),
        1,
    );
    let rows = attention_rows(&alive, &mut values);
    let from = format!("FROM ({rows}) a WHERE {cond}");
    let total: i64 = c
        .prepare_cached(&format!("SELECT COUNT(*) {from}"))?
        .query_row(params_from_iter(values.clone()), |r| r.get(0))?;
    values.push(Value::Integer(q.limit));
    values.push(Value::Integer(q.offset));
    let n = values.len();
    let page = all(
        c,
        &format!(
            "SELECT * {from} ORDER BY level, scene_name, scene_id, reason LIMIT ?{} OFFSET ?{n}",
            n - 1
        ),
        params_from_iter(values),
        |r| {
            Ok(AttentionRow {
                scene_id: r.get("scene_id")?,
                scene_name: r.get("scene_name")?,
                level: r.get("level")?,
                reason: r.get::<_, Option<String>>("reason")?.unwrap_or_default(),
                instance_id: r.get("instance_id")?,
            })
        },
    )?;
    Ok((page, total))
}
