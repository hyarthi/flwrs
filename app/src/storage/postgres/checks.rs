//! Stored checks, check keys and scene states (`CheckOps`).

use crate::storage::{AttentionRow, CheckRow, PageQuery, StateCounts, StateRow, StoredCheck};
use flwrs_core::postgres::JsonParam;
use flwrs_core::postgres::tokio_postgres::Row;
use flwrs_core::postgres::tokio_postgres::types::ToSql;

use super::{Client, Result, all, exec, json_text, one};

pub(super) async fn stale_checks(c: &impl Client) -> Result<Vec<String>> {
    all(
        c,
        "SELECT s.id FROM ~.scenes s LEFT JOIN ~.scene_checks c ON c.scene_id = s.id \
         WHERE c.scene_id IS NULL OR c.revision <> s.revision OR c.enabled <> s.enabled \
         ORDER BY s.id",
        &[],
        |r| Ok(r.try_get(0)?),
    )
    .await
}

pub(super) async fn all_scene_ids(c: &impl Client) -> Result<Vec<String>> {
    all(c, "SELECT id FROM ~.scenes ORDER BY id", &[], |r| {
        Ok(r.try_get(0)?)
    })
    .await
}

pub(super) async fn check_keys(c: &impl Client, scene_id: &str) -> Result<Vec<String>> {
    all(
        c,
        "SELECT check_key FROM ~.scene_check_keys WHERE scene_id = $1 ORDER BY check_key",
        &[&scene_id],
        |r| Ok(r.try_get(0)?),
    )
    .await
}

pub(super) async fn set_check_keys(c: &impl Client, scene_id: &str, keys: &[String]) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_check_keys WHERE scene_id = $1",
        &[&scene_id],
    )
    .await?;
    exec(
        c,
        "INSERT INTO ~.scene_check_keys (scene_id, check_key) \
         SELECT $1, k FROM unnest($2::text[]) AS k WHERE EXISTS (SELECT 1 FROM ~.scenes WHERE id = $1) \
         ON CONFLICT DO NOTHING",
        &[&scene_id, &keys],
    )
    .await?;
    Ok(())
}

pub(super) async fn scenes_with_keys(
    c: &impl Client,
    except: &str,
    exact: &[String],
    prefixes: &[String],
    enabled_only: bool,
) -> Result<Vec<String>> {
    if exact.is_empty() && prefixes.is_empty() {
        return Ok(vec![]);
    }
    let patterns: Vec<String> = prefixes
        .iter()
        .map(|p| crate::storage::like_prefix(p))
        .collect();
    let sql = format!(
        "SELECT DISTINCT k.scene_id FROM ~.scene_check_keys k JOIN ~.scenes s ON s.id = k.scene_id \
         WHERE k.scene_id <> $1{} \
           AND (k.check_key = ANY($2) OR EXISTS (SELECT 1 FROM unnest($3::text[]) AS p \
                WHERE k.check_key LIKE p ESCAPE '!')) \
         ORDER BY k.scene_id",
        if enabled_only { " AND s.enabled" } else { "" }
    );
    all(
        c,
        &sql,
        &[&except, &exact, &patterns],
        |r| Ok(r.try_get(0)?),
    )
    .await
}

pub(super) async fn mark_checks_stale(c: &impl Client, scene_ids: &[String]) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_checks SET revision = -1 WHERE scene_id = ANY($1)",
        &[&scene_ids],
    )
    .await?;
    Ok(())
}

pub(super) async fn put_check(c: &impl Client, row: &CheckRow) -> Result<()> {
    exec(
        c,
        "INSERT INTO ~.scene_checks (scene_id, revision, enabled, problem_count, warning_count, \
             problems, warnings, summary, mobility, check_time) \
         SELECT $1, $2, $3, $4, $5, $6::jsonb, $7::jsonb, $8, $9::jsonb, now() \
         WHERE EXISTS (SELECT 1 FROM ~.scenes WHERE id = $1) \
         ON CONFLICT (scene_id) DO UPDATE SET revision = excluded.revision, \
             enabled = excluded.enabled, problem_count = excluded.problem_count, \
             warning_count = excluded.warning_count, problems = excluded.problems, \
             warnings = excluded.warnings, summary = excluded.summary, \
             mobility = excluded.mobility, check_time = excluded.check_time",
        &[
            &row.scene_id,
            &row.revision,
            &row.enabled,
            &(row.problems.len() as i64),
            &(row.warnings.len() as i64),
            &json_text(&row.problems)?,
            &json_text(&row.warnings)?,
            &row.summary,
            &row.mobility.as_deref().map(JsonParam),
        ],
    )
    .await?;
    Ok(())
}

/// A stored check's lists, read from a row's `check_problems` /
/// `check_warnings` (NULL: none stored).
pub(super) fn stored_check(r: &Row) -> Result<Option<StoredCheck>> {
    let problems = super::rows::json_opt(r, "check_problems")?;
    let warnings = super::rows::json_opt(r, "check_warnings")?;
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

pub(super) async fn put_state(
    c: &impl Client,
    row: &StateRow,
    alive: &Option<Vec<String>>,
) -> Result<bool> {
    let n = exec(
        c,
        "INSERT INTO ~.scene_states (scene_id, instance_id, state, level, reason, update_time) \
         SELECT $1, $2, $3, $4, $5, now() WHERE EXISTS (SELECT 1 FROM ~.scenes WHERE id = $1) \
         ON CONFLICT (scene_id) DO UPDATE SET instance_id = excluded.instance_id, \
             state = excluded.state, level = excluded.level, reason = excluded.reason, \
             update_time = excluded.update_time \
         WHERE $6::text[] IS NULL OR scene_states.instance_id = excluded.instance_id \
             OR NOT (scene_states.instance_id = ANY($6::text[]))",
        &[
            &row.scene_id,
            &row.instance_id,
            &row.state,
            &row.level,
            &row.reason,
            alive,
        ],
    )
    .await?;
    Ok(n > 0)
}

pub(super) async fn delete_state(c: &impl Client, scene_id: &str, instance_id: &str) -> Result<()> {
    exec(
        c,
        "DELETE FROM ~.scene_states WHERE scene_id = $1 AND instance_id = $2",
        &[&scene_id, &instance_id],
    )
    .await?;
    Ok(())
}

pub(super) async fn states_of(c: &impl Client, instance_id: &str) -> Result<Vec<StateRow>> {
    all(c, "SELECT scene_id, instance_id, state, level, reason FROM ~.scene_states WHERE instance_id = $1", &[&instance_id], |r| {
        Ok(StateRow {
            scene_id: r.try_get(0)?,
            instance_id: r.try_get(1)?,
            state: r.try_get(2)?,
            level: r.try_get(3)?,
            reason: r.try_get(4)?,
        })
    })
    .await
}

pub(super) async fn clear_states(c: &impl Client, instance_id: Option<&str>) -> Result<()> {
    match instance_id {
        Some(id) => {
            exec(
                c,
                "DELETE FROM ~.scene_states WHERE instance_id = $1",
                &[&id],
            )
            .await?
        }
        None => exec(c, "DELETE FROM ~.scene_states", &[]).await?,
    };
    Ok(())
}

/// `st`'s instance counts: `$n` holds the live instances' ids.
fn live_cond(alive: &Option<Vec<String>>, n: usize) -> String {
    match alive {
        None => "TRUE".into(),
        Some(_) => format!("st.instance_id = ANY(${n})"),
    }
}

pub(super) async fn state_counts(
    c: &impl Client,
    alive: Option<Vec<String>>,
) -> Result<StateCounts> {
    let live = live_cond(&alive, 1);
    let sql = format!(
        "SELECT COUNT(*), \
             COALESCE(SUM(CASE WHEN st.state = 'RUNNING' THEN 1 ELSE 0 END), 0)::BIGINT, \
             COALESCE(SUM(CASE WHEN st.state = 'WAITING' THEN 1 ELSE 0 END), 0)::BIGINT, \
             COALESCE(SUM(CASE WHEN st.state = 'FAILED' THEN 1 ELSE 0 END), 0)::BIGINT, \
             COALESCE(SUM(CASE WHEN st.scene_id IS NULL AND s.enabled THEN 1 ELSE 0 END), 0)::BIGINT, \
             COALESCE(SUM(CASE WHEN st.scene_id IS NULL AND NOT s.enabled THEN 1 ELSE 0 END), 0)::BIGINT \
         FROM ~.scenes s LEFT JOIN ~.scene_states st ON st.scene_id = s.id AND {live}"
    );
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![];
    if let Some(ids) = &alive {
        params.push(ids);
    }
    one(c, &sql, &params, |r| {
        Ok(StateCounts {
            total: r.try_get(0)?,
            running: r.try_get(1)?,
            waiting: r.try_get(2)?,
            failed: r.try_get(3)?,
            not_running: r.try_get(4)?,
            disabled: r.try_get(5)?,
        })
    })
    .await
}

/// The attention rows as one relation (scene_id, scene_name, level, reason,
/// instance_id); `$n`: the live instances' ids.
fn attention_rows(alive: &Option<Vec<String>>, n: usize) -> String {
    let live = live_cond(alive, n);
    format!(
        "SELECT c.scene_id, s.\"name\" AS scene_name, \
             CASE WHEN s.enabled THEN 'danger' ELSE 'warn' END AS level, \
             c.summary AS reason, NULL::TEXT AS instance_id \
           FROM ~.scene_checks c JOIN ~.scenes s ON s.id = c.scene_id WHERE c.problem_count > 0 \
         UNION ALL \
         SELECT st.scene_id, s.\"name\", st.level, st.reason, st.instance_id \
           FROM ~.scene_states st JOIN ~.scenes s ON s.id = st.scene_id \
           WHERE st.level IS NOT NULL AND {live} \
         UNION ALL \
         SELECT st.scene_id, s.\"name\", 'warn', 'no recent report from its instance', st.instance_id \
           FROM ~.scene_states st JOIN ~.scenes s ON s.id = st.scene_id \
           WHERE s.enabled AND NOT ({live}) \
         UNION ALL \
         SELECT s.id, s.\"name\", 'warn', 'enabled, but not running', NULL FROM ~.scenes s \
           WHERE s.enabled AND NOT EXISTS (SELECT 1 FROM ~.scene_states st WHERE st.scene_id = s.id)"
    )
}

pub(super) async fn attention_page(
    c: &impl Client,
    q: &PageQuery,
    alive: Option<Vec<String>>,
) -> Result<(Vec<AttentionRow>, i64)> {
    let patterns = q.like_patterns();
    let cond = super::search_cond(
        &[
            "scene_name",
            "reason",
            "CASE level WHEN 'danger' THEN 'error' ELSE 'warning' END",
        ],
        patterns.len(),
        1,
    );
    let mut params: Vec<&(dyn ToSql + Sync)> = patterns.iter().map(|p| p as _).collect();
    let n = params.len() + 1;
    if let Some(ids) = &alive {
        params.push(ids);
    }
    let from = format!("FROM ({}) a WHERE {cond}", attention_rows(&alive, n));
    let total: i64 = one(c, &format!("SELECT COUNT(*) {from}"), &params, |r| {
        Ok(r.try_get(0)?)
    })
    .await?;
    let k = params.len();
    params.push(&q.limit);
    params.push(&q.offset);
    let page = all(
        c,
        &format!(
            "SELECT * {from} ORDER BY level, scene_name, scene_id, reason LIMIT ${} OFFSET ${}",
            k + 1,
            k + 2
        ),
        &params,
        |r| {
            Ok(AttentionRow {
                scene_id: r.try_get("scene_id")?,
                scene_name: r.try_get("scene_name")?,
                level: r.try_get("level")?,
                reason: r
                    .try_get::<_, Option<String>>("reason")?
                    .unwrap_or_default(),
                instance_id: r.try_get("instance_id")?,
            })
        },
    )
    .await?;
    Ok((page, total))
}
