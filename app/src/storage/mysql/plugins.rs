use crate::modules::plugin::service::{NewPlugin, Plugin};

use super::rows::{self, at};
use super::{Result, all, exec, now, one, v};
use crate::storage::PageQuery;
use flwrs_core::mysql::Conn;
use flwrs_core::store::StoreError;

pub(super) async fn get(c: &mut Conn, id: &str) -> Result<Plugin> {
    one(
        c,
        "SELECT * FROM ~.plugins WHERE id = ?",
        vec![v(id)],
        rows::plugin,
    )
    .await
}

pub(super) async fn list(c: &mut Conn) -> Result<Vec<Plugin>> {
    all(
        c,
        "SELECT * FROM ~.plugins ORDER BY id",
        vec![],
        rows::plugin,
    )
    .await
}

const SEARCHED: [&str; 3] = ["id", "\"name\"", "\"type\""];

pub(super) async fn page(c: &mut Conn, query: &PageQuery) -> Result<Vec<Plugin>> {
    let (cond, mut values) = super::search_cond(&SEARCHED, &query.like_patterns());
    values.push(v(query.limit));
    values.push(v(query.offset));
    all(
        c,
        &format!("SELECT * FROM ~.plugins WHERE {cond} ORDER BY id LIMIT ? OFFSET ?"),
        values,
        rows::plugin,
    )
    .await
}

pub(super) async fn count(c: &mut Conn, query: &PageQuery) -> Result<i64> {
    let (cond, values) = super::search_cond(&SEARCHED, &query.like_patterns());
    one(
        c,
        &format!("SELECT COUNT(*) FROM ~.plugins WHERE {cond}"),
        values,
        |r| at(r, 0),
    )
    .await
}

pub(super) async fn insert(c: &mut Conn, p: &NewPlugin) -> Result<Plugin> {
    let t = now();
    exec(
        c,
        "INSERT INTO ~.plugins (id, \"name\", \"version\", \"type\", description, manifest, launch_args_schema, \
             in_schema, out_schema, install_path, archive_sha256, create_time, update_time) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            v(p.id.as_str()),
            v(p.name.as_str()),
            v(p.version.as_str()),
            v(p.plugin_type),
            v(p.description.as_deref()),
            v(p.manifest.as_str()),
            v(p.launch_args_schema.as_deref()),
            v(p.in_schema.as_deref()),
            v(p.out_schema.as_deref()),
            v(p.install_path.as_str()),
            v(p.archive_sha256.as_str()),
            t.clone(),
            t,
        ],
    )
    .await?;
    get(c, &p.id).await
}

/// Replaces the package-derived columns of an existing plugin. `type` never
/// changes on upgrade; `install_path` follows the version.
pub(super) async fn update_package(c: &mut Conn, p: &NewPlugin) -> Result<Plugin> {
    let n = exec(
        c,
        "UPDATE ~.plugins SET \"name\" = ?, \"version\" = ?, description = ?, manifest = ?, \
             launch_args_schema = ?, in_schema = ?, out_schema = ?, archive_sha256 = ?, \
             update_time = ?, install_path = ? \
         WHERE id = ?",
        vec![
            v(p.name.as_str()),
            v(p.version.as_str()),
            v(p.description.as_deref()),
            v(p.manifest.as_str()),
            v(p.launch_args_schema.as_deref()),
            v(p.in_schema.as_deref()),
            v(p.out_schema.as_deref()),
            v(p.archive_sha256.as_str()),
            now(),
            v(p.install_path.as_str()),
            v(p.id.as_str()),
        ],
    )
    .await?;
    if n == 0 {
        return Err(StoreError::NotFound);
    }
    get(c, &p.id).await
}

pub(super) async fn delete(c: &mut Conn, id: &str) -> Result<u64> {
    exec(c, "DELETE FROM ~.plugins WHERE id = ?", vec![v(id)]).await
}

/// `(node id, node config JSON)` of every scene node that uses the plugin.
pub(super) async fn nodes_using(c: &mut Conn, plugin_id: &str) -> Result<Vec<(String, String)>> {
    all(
        c,
        "SELECT id, config FROM ~.scene_nodes WHERE plugin_id = ? ORDER BY id",
        vec![v(plugin_id)],
        |r| Ok((at(r, 0)?, at(r, 1)?)),
    )
    .await
}

/// After an upgrade: the nodes using the plugin are configured for the new
/// version.
pub(super) async fn set_nodes_plugin_version(
    c: &mut Conn,
    plugin_id: &str,
    version: &str,
) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_nodes SET plugin_version = ? WHERE plugin_id = ?",
        vec![v(version), v(plugin_id)],
    )
    .await?;
    Ok(())
}

/// A node's config, rewritten by an upgrade (its configurator's results).
pub(super) async fn set_node_config(c: &mut Conn, node_id: &str, config: &str) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scene_nodes SET config = ? WHERE id = ?",
        vec![v(config), v(node_id)],
    )
    .await?;
    Ok(())
}

/// Ids of enabled scenes with at least one node using the plugin.
pub(super) async fn enabled_scenes_using(c: &mut Conn, plugin_id: &str) -> Result<Vec<String>> {
    all(
        c,
        "SELECT DISTINCT s.id FROM ~.scenes s JOIN ~.scene_nodes n ON n.scene_id = s.id \
         WHERE n.plugin_id = ? AND s.enabled ORDER BY s.id",
        vec![v(plugin_id)],
        |r| at(r, 0),
    )
    .await
}
