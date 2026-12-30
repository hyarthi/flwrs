//! Rows of the main database's tables as the storage layer's types, read by
//! column name (so `SELECT *` and the draft tables' extra columns are fine).

use crate::modules::plugin::service::Plugin;
use crate::modules::scene::service::{EdgeRow, NodeRow, NodeUpload, PluginUse, Scene};
use crate::storage::{DraftRow, RowMeta, TunnelNodeRow};
use chrono::{DateTime, Local};
use flwrs_core::sqlite::rusqlite::{Connection, Params, Result, Row};
use flwrs_core::sqlite::{Json, SqlTime};

/// Every row `sql` answers, mapped by `f`.
/// `TRUE AND …`: each of `words` search patterns (`?first`, `?first + 1`, …)
/// in one of `columns` (lowercased), `!` escaping.
pub(super) fn search_cond(columns: &[&str], words: usize, first: usize) -> String {
    let mut sql = String::from("TRUE");
    for i in first..first + words {
        let any: Vec<String> = columns
            .iter()
            .map(|c| format!("LOWER({c}) LIKE ?{i} ESCAPE '!'"))
            .collect();
        sql.push_str(&format!(" AND ({})", any.join(" OR ")));
    }
    sql
}

pub(super) fn all<T>(
    c: &Connection,
    sql: &str,
    params: impl Params,
    f: impl FnMut(&Row<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    c.prepare_cached(sql)?.query_map(params, f)?.collect()
}

pub(super) fn time(r: &Row<'_>, column: &str) -> Result<DateTime<Local>> {
    Ok(r.get::<_, SqlTime>(column)?.0)
}

fn opt_time(r: &Row<'_>, column: &str) -> Result<Option<DateTime<Local>>> {
    Ok(r.get::<_, Option<SqlTime>>(column)?.map(|t| t.0))
}

pub(super) fn scene(r: &Row<'_>) -> Result<Scene> {
    Ok(Scene {
        id: r.get("id")?,
        name: r.get("name")?,
        enabled: r.get("enabled")?,
        max_hops: r.get("max_hops")?,
        defaults: r.get::<_, Json<_>>("defaults")?.0,
        groups: r.get::<_, Json<_>>("groups")?.0,
        revision: r.get("revision")?,
        managed_by: r.get("managed_by")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn node(r: &Row<'_>) -> Result<NodeRow> {
    Ok(NodeRow {
        id: r.get("id")?,
        name: r.get("name")?,
        scene_id: r.get("scene_id")?,
        node_type: r.get("type")?,
        plugin_id: r.get("plugin_id")?,
        plugin_version: r.get("plugin_version")?,
        config: r.get("config")?,
        ui: r.get("ui")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn edge(r: &Row<'_>) -> Result<EdgeRow> {
    Ok(EdgeRow {
        id: r.get("id")?,
        name: r.get("name")?,
        scene_id: r.get("scene_id")?,
        source_node_id: r.get("source_node_id")?,
        target_node_id: r.get("target_node_id")?,
        mapping: r.get("mapping")?,
        ui: r.get("ui")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn upload(r: &Row<'_>) -> Result<NodeUpload> {
    Ok(NodeUpload {
        node_id: r.get("node_id")?,
        name: r.get("name")?,
        sha256: r.get("sha256")?,
        size: r.get("size")?,
        create_time: time(r, "create_time")?,
    })
}

pub(super) fn row_meta(r: &Row<'_>) -> Result<RowMeta> {
    Ok(RowMeta {
        id: r.get("id")?,
        base_hash: r.get("base_hash")?,
        removed: r.get("removed")?,
        conflict: r.get("conflict")?,
    })
}

pub(super) fn draft(r: &Row<'_>) -> Result<DraftRow> {
    Ok(DraftRow {
        scene_id: r.get("scene_id")?,
        base_revision: r.get("base_revision")?,
        name: r.get("name")?,
        max_hops: r.get("max_hops")?,
        defaults: r.get::<_, Json<_>>("defaults")?.0,
        groups: r.get::<_, Json<_>>("groups")?.0,
        base_hash: r.get("base_hash")?,
        conflict: r.get("conflict")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
        submit_state: r.get("submit_state")?,
        submit_problems: r.get("submit_problems")?,
        submit_message: r.get("submit_message")?,
        submit_time: opt_time(r, "submit_time")?,
        submit_id: r.get("submit_id")?,
    })
}

pub(super) fn plugin(r: &Row<'_>) -> Result<Plugin> {
    Ok(Plugin {
        id: r.get("id")?,
        name: r.get("name")?,
        version: r.get("version")?,
        plugin_type: r.get("type")?,
        description: r.get("description")?,
        manifest: r.get("manifest")?,
        launch_args_schema: r.get("launch_args_schema")?,
        in_schema: r.get("in_schema")?,
        out_schema: r.get("out_schema")?,
        install_path: r.get("install_path")?,
        archive_sha256: r.get("archive_sha256")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn plugin_use(r: &Row<'_>) -> Result<PluginUse> {
    Ok(PluginUse {
        plugin_id: r.get("plugin_id")?,
        scene_id: r.get("scene_id")?,
        scene_name: r.get("scene_name")?,
        node_id: r.get("node_id")?,
        node_name: r.get("node_name")?,
        draft_only: r.get("draft_only")?,
    })
}

pub(super) fn tunnel_node(r: &Row<'_>) -> Result<TunnelNodeRow> {
    Ok(TunnelNodeRow {
        scene_id: r.get("scene_id")?,
        scene_name: r.get("scene_name")?,
        scene_enabled: r.get("scene_enabled")?,
        node_id: r.get("node_id")?,
        node_name: r.get("node_name")?,
        plugin_id: r.get("plugin_id")?,
        config: r.get("config")?,
    })
}
