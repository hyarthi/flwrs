//! Stored checks, check keys and scene states (`CheckOps`).

use crate::storage::{AttentionRow, CheckRow, PageQuery, StateCounts, StateRow, StoredCheck};
use flwrs_core::mysql::Conn;
use flwrs_core::mysql::mysql_async::{Row, Value};

use super::rows::{at, col};
use super::{Result, all, exec, json_text, one, search_cond, v};

/// Keys are cut to what the column holds (a prefix finds a superset).
const KEY_CHARS: usize = 500;

fn cut(key: &str) -> String {
    key.chars().take(KEY_CHARS).collect()
}

pub(super) async fn stale_checks(c: &mut Conn) -> Result<Vec<String>> {
    all(
        c,
        "SELECT s.id FROM ~.scenes s LEFT JOIN ~.scene_checks c ON c.scene_id = s.id \
         WHERE c.scene_id IS NULL OR c.revision <> s.revision OR c.enabled <> s.enabled \
         ORDER BY s.id",
        vec![],
        |r| at(r, 0),
    )
    .await
}

pub(super) async fn all_scene_ids(c: &mut Conn) -> Result<Vec<String>> {
    all(c, "SELECT id FROM ~.scenes ORDER BY id", vec![], |r| {
        at(r, 0)
    })
    .await
}

pub(super) async fn check_keys(c: &mut Conn, scene_id: &str) -> Result<Vec<String>> {
    all(
        c,
        "SELECT check_key FROM ~.scene_check_keys WHERE scene_id = ? ORDER BY check_key",
        vec![v(scene_id)],
        |r| at(r, 0),
    )
    .await
}

pub(super) async fn set_check_keys(c: &mut Conn, scene_id: &str, keys: &[String]) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_check_keys WHERE scene_id = ?",
        vec![v(scene_id)],
    )
    .await?;
    for key in keys {
        exec(
            c,
            "INSERT IGNORE INTO ~.scene_check_keys (scene_id, check_key) \
             SELECT ?, ? FROM DUAL WHERE EXISTS (SELECT 1 FROM ~.scenes WHERE id = ?)",
            vec![v(scene_id), v(cut(key)), v(scene_id)],
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn scenes_with_keys(
    c: &mut Conn,
    except: &str,
    exact: &[String],
    prefixes: &[String],
    enabled_only: bool,
) -> Result<Vec<String>> {
    if exact.is_empty() && prefixes.is_empty() {
        return Ok(vec![]);
    }
    let mut values: Vec<Value> = vec![v(except)];
    let mut any = vec![];
    for key in exact {
        values.push(v(cut(key)));
        any.push("k.check_key = ?");
    }
    for prefix in prefixes {
        values.push(v(crate::storage::like_prefix(&cut(prefix))));
        any.push("k.check_key LIKE ? ESCAPE '!'");
    }
    let sql = format!(
        "SELECT DISTINCT k.scene_id FROM ~.scene_check_keys k JOIN ~.scenes s ON s.id = k.scene_id \
         WHERE k.scene_id <> ?{} AND ({}) ORDER BY k.scene_id",
        if enabled_only { " AND s.enabled" } else { "" },
        any.join(" OR ")
    );
    all(c, &sql, values, |r| at(r, 0)).await
}

pub(super) async fn mark_checks_stale(c: &mut Conn, scene_ids: &[String]) -> Result<()> {
    for id in scene_ids {
        exec(
            c,
            "UPDATE ~.scene_checks SET revision = -1 WHERE scene_id = ?",
            vec![v(id.as_str())],
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn put_check(c: &mut Conn, row: &CheckRow) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_checks (scene_id, revision, enabled, problem_count, warning_count, \
             problems, warnings, summary, mobility, check_time) \
         SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, UTC_TIMESTAMP(6) FROM DUAL \
         WHERE EXISTS (SELECT 1 FROM ~.scenes WHERE id = ?) \
         ON DUPLICATE KEY UPDATE revision = VALUES(revision), enabled = VALUES(enabled), \
             problem_count = VALUES(problem_count), warning_count = VALUES(warning_count), \
             problems = VALUES(problems), warnings = VALUES(warnings), \
             summary = VALUES(summary), mobility = VALUES(mobility), \
             check_time = VALUES(check_time)",
        vec![
            v(row.scene_id.as_str()),
            v(row.revision),
            v(row.enabled),
            v(row.problems.len() as i64),
            v(row.warnings.len() as i64),
            v(json_text(&row.problems)?),
            v(json_text(&row.warnings)?),
            v(row.summary.clone()),
            v(row.mobility.clone()),
            v(row.scene_id.as_str()),
        ],
    )
    .await?;
    Ok(())
}

/// A stored check's lists, read from a row's `check_problems` /
/// `check_warnings` (NULL: none stored).
pub(super) fn stored_check(r: &Row) -> Result<Option<StoredCheck>> {
    let problems: Option<String> = col(r, "check_problems")?;
    let warnings: Option<String> = col(r, "check_warnings")?;
    let list = |text: Option<String>| -> Result<Vec<String>> {
        Ok(match text {
            Some(t) => {
                serde_json::from_str(&t).map_err(|e| crate::storage::StoreError::Other(e.into()))?
            }
            None => vec![],
        })
    };
    Ok(match problems {
        Some(p) => Some(StoredCheck {
            problems: list(Some(p))?,
            warnings: list(warnings)?,
        }),
        None => None,
    })
}

/// Two statements (affected rows count matched rows here, so an upsert
/// that kept another's row can't be told from one that wrote): an update
/// of a row it may take, else an insert of a missing one.
pub(super) async fn put_state(
    c: &mut Conn,
    row: &StateRow,
    alive: &Option<Vec<String>>,
) -> Result<bool> {
    let (cond, mut params) = match alive {
        None => (String::new(), vec![]),
        Some(ids) if ids.is_empty() => (String::new(), vec![]),
        Some(ids) => (
            format!(
                " AND (instance_id = ? OR instance_id NOT IN ({}))",
                vec!["?"; ids.len()].join(", ")
            ),
            std::iter::once(v(row.instance_id.as_str()))
                .chain(ids.iter().map(|id| v(id.as_str())))
                .collect(),
        ),
    };
    let mut all_params = vec![
        v(row.instance_id.as_str()),
        v(row.state.as_str()),
        v(row.level.clone()),
        v(row.reason.clone()),
        v(row.scene_id.as_str()),
    ];
    all_params.append(&mut params);
    let updated = exec(
        c,
        &format!(
            "UPDATE ~.scene_states SET instance_id = ?, state = ?, level = ?, reason = ?, \
                 update_time = UTC_TIMESTAMP(6) \
             WHERE scene_id = ?{cond}"
        ),
        all_params,
    )
    .await?;
    if updated > 0 {
        return Ok(true);
    }
    let inserted = exec(
        c,
        "INSERT IGNORE INTO ~.scene_states (scene_id, instance_id, state, level, reason, update_time) \
         SELECT ?, ?, ?, ?, ?, UTC_TIMESTAMP(6) FROM DUAL \
         WHERE EXISTS (SELECT 1 FROM ~.scenes WHERE id = ?)",
        vec![
            v(row.scene_id.as_str()),
            v(row.instance_id.as_str()),
            v(row.state.as_str()),
            v(row.level.clone()),
            v(row.reason.clone()),
            v(row.scene_id.as_str()),
        ],
    )
    .await?;
    Ok(inserted > 0)
}

pub(super) async fn delete_state(c: &mut Conn, scene_id: &str, instance_id: &str) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_states WHERE scene_id = ? AND instance_id = ?",
        vec![v(scene_id), v(instance_id)],
    )
    .await?;
    Ok(())
}

pub(super) async fn states_of(c: &mut Conn, instance_id: &str) -> Result<Vec<StateRow>> {
    all(c, "SELECT scene_id, instance_id, state, level, reason FROM ~.scene_states WHERE instance_id = ?", vec![v(instance_id)], |r| {
        Ok(StateRow {
            scene_id: at(r, 0)?,
            instance_id: at(r, 1)?,
            state: at(r, 2)?,
            level: at(r, 3)?,
            reason: at(r, 4)?,
        })
    })
    .await
}

pub(super) async fn clear_states(c: &mut Conn, instance_id: Option<&str>) -> Result<()> {
    match instance_id {
        Some(id) => {
            exec(
                c,
                "DELETE FROM ~.scene_states WHERE instance_id = ?",
                vec![v(id)],
            )
            .await?
        }
        None => exec(c, "DELETE FROM ~.scene_states", vec![]).await?,
    };
    Ok(())
}

/// `st`'s instance counts (`alive`), its values added to `values`.
fn live_cond(alive: &Option<Vec<String>>, values: &mut Vec<Value>) -> String {
    match alive {
        None => "TRUE".into(),
        Some(ids) if ids.is_empty() => "FALSE".into(),
        Some(ids) => {
            values.extend(ids.iter().map(|id| v(id.as_str())));
            format!("st.instance_id IN ({})", vec!["?"; ids.len()].join(", "))
        }
    }
}

pub(super) async fn state_counts(c: &mut Conn, alive: Option<Vec<String>>) -> Result<StateCounts> {
    let mut values = vec![];
    let live = live_cond(&alive, &mut values);
    let sum = |cond: &str| {
        format!("CAST(COALESCE(SUM(CASE WHEN {cond} THEN 1 ELSE 0 END), 0) AS SIGNED)")
    };
    let sql = format!(
        "SELECT COUNT(*), {}, {}, {}, {}, {} \
         FROM ~.scenes s LEFT JOIN ~.scene_states st ON st.scene_id = s.id AND {live}",
        sum("st.state = 'RUNNING'"),
        sum("st.state = 'WAITING'"),
        sum("st.state = 'FAILED'"),
        sum("st.scene_id IS NULL AND s.enabled"),
        sum("st.scene_id IS NULL AND NOT s.enabled"),
    );
    one(c, &sql, values, |r| {
        Ok(StateCounts {
            total: at(r, 0)?,
            running: at(r, 1)?,
            waiting: at(r, 2)?,
            failed: at(r, 3)?,
            not_running: at(r, 4)?,
            disabled: at(r, 5)?,
        })
    })
    .await
}

/// The attention rows as one relation (scene_id, scene_name, level, reason,
/// instance_id), its values added to `values` (positional: the live
/// instances' ids twice).
fn attention_rows(alive: &Option<Vec<String>>, values: &mut Vec<Value>) -> String {
    let live = live_cond(alive, values);
    let live_again = live_cond(alive, values);
    format!(
        "SELECT c.scene_id, s.\"name\" AS scene_name, \
             CASE WHEN s.enabled THEN 'danger' ELSE 'warn' END AS level, \
             c.summary AS reason, CAST(NULL AS CHAR) AS instance_id \
           FROM ~.scene_checks c JOIN ~.scenes s ON s.id = c.scene_id WHERE c.problem_count > 0 \
         UNION ALL \
         SELECT st.scene_id, s.\"name\", st.level, st.reason, st.instance_id \
           FROM ~.scene_states st JOIN ~.scenes s ON s.id = st.scene_id \
           WHERE st.level IS NOT NULL AND {live} \
         UNION ALL \
         SELECT st.scene_id, s.\"name\", 'warn', 'no recent report from its instance', st.instance_id \
           FROM ~.scene_states st JOIN ~.scenes s ON s.id = st.scene_id \
           WHERE s.enabled AND NOT ({live_again}) \
         UNION ALL \
         SELECT s.id, s.\"name\", 'warn', 'enabled, but not running', NULL FROM ~.scenes s \
           WHERE s.enabled AND NOT EXISTS (SELECT 1 FROM ~.scene_states st WHERE st.scene_id = s.id)"
    )
}

pub(super) async fn attention_page(
    c: &mut Conn,
    q: &PageQuery,
    alive: Option<Vec<String>>,
) -> Result<(Vec<AttentionRow>, i64)> {
    let mut values = vec![];
    let rows = attention_rows(&alive, &mut values);
    let (cond, search) = search_cond(
        &[
            "scene_name",
            "reason",
            "CASE level WHEN 'danger' THEN 'error' ELSE 'warning' END",
        ],
        &q.like_patterns(),
    );
    values.extend(search);
    let from = format!("FROM ({rows}) a WHERE {cond}");
    let total: i64 = one(c, &format!("SELECT COUNT(*) {from}"), values.clone(), |r| {
        at(r, 0)
    })
    .await?;
    values.push(v(q.limit));
    values.push(v(q.offset));
    let page = all(
        c,
        &format!("SELECT * {from} ORDER BY level, scene_name, scene_id, reason LIMIT ? OFFSET ?"),
        values,
        |r| {
            Ok(AttentionRow {
                scene_id: col(r, "scene_id")?,
                scene_name: col(r, "scene_name")?,
                level: col(r, "level")?,
                reason: col::<Option<String>>(r, "reason")?.unwrap_or_default(),
                instance_id: col(r, "instance_id")?,
            })
        },
    )
    .await?;
    Ok((page, total))
}
