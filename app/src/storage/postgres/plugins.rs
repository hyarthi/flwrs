use crate::modules::plugin::service::{NewPlugin, Plugin};
use crate::storage::PageQuery;
use chrono::Local;
use flwrs_core::postgres::JsonParam;
use flwrs_core::postgres::tokio_postgres::types::ToSql;

use super::rows;
use super::{Client, Result, all, exec, one};

pub(super) async fn get(c: &impl Client, id: &str) -> Result<Plugin> {
    one(
        c,
        "SELECT * FROM ~.plugins WHERE id = $1",
        &[&id],
        rows::plugin,
    )
    .await
}

pub(super) async fn list(c: &impl Client) -> Result<Vec<Plugin>> {
    all(c, "SELECT * FROM ~.plugins ORDER BY id", &[], rows::plugin).await
}

const SEARCHED: [&str; 3] = ["id", "\"name\"", "\"type\""];

pub(super) async fn page(c: &impl Client, query: &PageQuery) -> Result<Vec<Plugin>> {
    let patterns = query.like_patterns();
    let n = patterns.len();
    let sql = format!(
        "SELECT * FROM ~.plugins WHERE {} ORDER BY id LIMIT ${} OFFSET ${}",
        super::search_cond(&SEARCHED, n, 1),
        n + 1,
        n + 2
    );
    let mut params: Vec<&(dyn ToSql + Sync)> = patterns.iter().map(|p| p as _).collect();
    params.push(&query.limit);
    params.push(&query.offset);
    all(c, &sql, &params, rows::plugin).await
}

pub(super) async fn count(c: &impl Client, query: &PageQuery) -> Result<i64> {
    let patterns = query.like_patterns();
    let sql = format!(
        "SELECT COUNT(*) FROM ~.plugins WHERE {}",
        super::search_cond(&SEARCHED, patterns.len(), 1)
    );
    let params: Vec<&(dyn ToSql + Sync)> = patterns.iter().map(|p| p as _).collect();
    one(c, &sql, &params, |r| Ok(r.try_get(0)?)).await
}

pub(super) async fn insert(c: &impl Client, p: &NewPlugin) -> Result<Plugin> {
    one(
        c,
        "INSERT INTO ~.plugins (id, \"name\", \"version\", \"type\", description, manifest, launch_args_schema, \
             in_schema, out_schema, install_path, archive_sha256) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING *",
        &[
            &p.id,
            &p.name,
            &p.version,
            &p.plugin_type,
            &p.description,
            &JsonParam(&p.manifest),
            &p.launch_args_schema.as_deref().map(JsonParam),
            &p.in_schema.as_deref().map(JsonParam),
            &p.out_schema.as_deref().map(JsonParam),
            &p.install_path,
            &p.archive_sha256,
        ],
        rows::plugin,
    )
    .await
}

/// Replaces the package-derived columns of an existing plugin. `type` never
/// changes on upgrade; `install_path` follows the version.
pub(super) async fn update_package(c: &impl Client, p: &NewPlugin) -> Result<Plugin> {
    one(
        c,
        "UPDATE ~.plugins SET \"name\" = $1, \"version\" = $2, description = $3, manifest = $4, \
             launch_args_schema = $5, in_schema = $6, out_schema = $7, archive_sha256 = $8, \
             update_time = $9, install_path = $11 \
         WHERE id = $10 RETURNING *",
        &[
            &p.name,
            &p.version,
            &p.description,
            &JsonParam(&p.manifest),
            &p.launch_args_schema.as_deref().map(JsonParam),
            &p.in_schema.as_deref().map(JsonParam),
            &p.out_schema.as_deref().map(JsonParam),
            &p.archive_sha256,
            &Local::now(),
            &p.id,
            &p.install_path,
        ],
        rows::plugin,
    )
    .await
}

pub(super) async fn delete(c: &impl Client, id: &str) -> Result<u64> {
    exec(c, "DELETE FROM ~.plugins WHERE id = $1", &[&id]).await
}

/// `(node id, node config JSON)` of every scene node that uses the plugin.
pub(super) async fn nodes_using(c: &impl Client, plugin_id: &str) -> Result<Vec<(String, String)>> {
    all(
        c,
        "SELECT id, config FROM ~.scene_nodes WHERE plugin_id = $1 ORDER BY id",
        &[&plugin_id],
        |r| Ok((r.try_get(0)?, rows::json_str(r, "config")?)),
    )
    .await
}

/// After an upgrade: the nodes using the plugin are configured for the new
/// version.
pub(super) async fn set_nodes_plugin_version(
    c: &impl Client,
    plugin_id: &str,
    version: &str,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_nodes SET plugin_version = $1 WHERE plugin_id = $2",
        &[&version, &plugin_id],
    )
    .await?;
    Ok(())
}

/// A node's config, rewritten by an upgrade (its configurator's results).
pub(super) async fn set_node_config(c: &impl Client, node_id: &str, config: &str) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_nodes SET config = $1 WHERE id = $2",
        &[&JsonParam(config), &node_id],
    )
    .await?;
    Ok(())
}

/// Ids of enabled scenes with at least one node using the plugin.
pub(super) async fn enabled_scenes_using(c: &impl Client, plugin_id: &str) -> Result<Vec<String>> {
    all(
        c,
        "SELECT DISTINCT s.id FROM ~.scenes s JOIN ~.scene_nodes n ON n.scene_id = s.id \
         WHERE n.plugin_id = $1 AND s.enabled ORDER BY s.id",
        &[&plugin_id],
        |r| Ok(r.try_get(0)?),
    )
    .await
}
