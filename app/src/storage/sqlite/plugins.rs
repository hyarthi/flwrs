use crate::modules::plugin::service::{NewPlugin, Plugin};
use crate::storage::PageQuery;
use chrono::Local;
use flwrs_core::sqlite::SqlTime;
use flwrs_core::sqlite::rusqlite::types::Value;
use flwrs_core::sqlite::rusqlite::{Connection, Result, params, params_from_iter};

use super::rows::{self, all};

pub(super) fn get(c: &Connection, id: &str) -> Result<Plugin> {
    c.prepare_cached("SELECT * FROM plugins WHERE id = ?1")?
        .query_row([id], rows::plugin)
}

pub(super) fn list(c: &Connection) -> Result<Vec<Plugin>> {
    all(c, "SELECT * FROM plugins ORDER BY id", [], rows::plugin)
}

/// The search's condition (id, name, type) and its values, from `?1`.
fn search_where(query: &PageQuery) -> (String, Vec<Value>) {
    let patterns = query.like_patterns();
    let sql = rows::search_cond(&["id", "name", "\"type\""], patterns.len(), 1);
    (sql, patterns.into_iter().map(Value::Text).collect())
}

pub(super) fn page(c: &Connection, query: &PageQuery) -> Result<Vec<Plugin>> {
    let (cond, mut values) = search_where(query);
    let n = values.len();
    let sql = format!(
        "SELECT * FROM plugins WHERE {cond} ORDER BY id LIMIT ?{} OFFSET ?{}",
        n + 1,
        n + 2
    );
    values.push(Value::Integer(query.limit));
    values.push(Value::Integer(query.offset));
    all(c, &sql, params_from_iter(values), rows::plugin)
}

pub(super) fn count(c: &Connection, query: &PageQuery) -> Result<i64> {
    let (cond, values) = search_where(query);
    c.prepare_cached(&format!("SELECT COUNT(*) FROM plugins WHERE {cond}"))?
        .query_row(params_from_iter(values), |r| r.get(0))
}

pub(super) fn insert(c: &Connection, p: &NewPlugin) -> Result<Plugin> {
    c.prepare_cached(
        "INSERT INTO plugins (id, name, version, \"type\", description, manifest, launch_args_schema, \
             in_schema, out_schema, install_path, archive_sha256) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) RETURNING *",
    )?
    .query_row(
        params![
            p.id,
            p.name,
            p.version,
            p.plugin_type,
            p.description,
            p.manifest,
            p.launch_args_schema,
            p.in_schema,
            p.out_schema,
            p.install_path,
            p.archive_sha256
        ],
        rows::plugin,
    )
}

/// Replaces the package-derived columns of an existing plugin. `type` never
/// changes on upgrade; `install_path` follows the version (`<dir>/<id>/<version>`).
pub(super) fn update_package(c: &Connection, p: &NewPlugin) -> Result<Plugin> {
    c.prepare_cached(
        "UPDATE plugins SET name = ?1, version = ?2, description = ?3, manifest = ?4, \
             launch_args_schema = ?5, in_schema = ?6, out_schema = ?7, archive_sha256 = ?8, \
             update_time = ?9, install_path = ?11 \
         WHERE id = ?10 RETURNING *",
    )?
    .query_row(
        params![
            p.name,
            p.version,
            p.description,
            p.manifest,
            p.launch_args_schema,
            p.in_schema,
            p.out_schema,
            p.archive_sha256,
            SqlTime(Local::now()),
            p.id,
            p.install_path
        ],
        rows::plugin,
    )
}

pub(super) fn delete(c: &Connection, id: &str) -> Result<u64> {
    Ok(c.execute("DELETE FROM plugins WHERE id = ?1", [id])? as u64)
}

/// `(node id, node config JSON)` of every scene node that uses the plugin.
pub(super) fn nodes_using(c: &Connection, plugin_id: &str) -> Result<Vec<(String, String)>> {
    all(
        c,
        "SELECT id, config FROM scene_nodes WHERE plugin_id = ?1 ORDER BY id",
        [plugin_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

/// After an upgrade (which re-validated them): the nodes using the plugin are
/// now configured for the new version.
pub(super) fn set_nodes_plugin_version(
    c: &Connection,
    plugin_id: &str,
    version: &str,
) -> Result<()> {
    c.execute(
        "UPDATE scene_nodes SET plugin_version = ?1 WHERE plugin_id = ?2",
        [version, plugin_id],
    )?;
    Ok(())
}

/// A node's config, rewritten by an upgrade (its configurator's results).
pub(super) fn set_node_config(c: &Connection, node_id: &str, config: &str) -> Result<()> {
    c.execute(
        "UPDATE scene_nodes SET config = ?1 WHERE id = ?2",
        [config, node_id],
    )?;
    Ok(())
}

/// Ids of enabled scenes with at least one node using the plugin.
pub(super) fn enabled_scenes_using(c: &Connection, plugin_id: &str) -> Result<Vec<String>> {
    all(
        c,
        "SELECT DISTINCT s.id FROM scenes s JOIN scene_nodes n ON n.scene_id = s.id \
         WHERE n.plugin_id = ?1 AND s.enabled ORDER BY s.id",
        [plugin_id],
        |r| r.get(0),
    )
}
