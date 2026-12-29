//! Rows of the main database's tables as the storage layer's types, read by
//! column name (so `SELECT *` and the draft tables' extra columns are fine).

use crate::modules::plugin::service::Plugin;
use crate::modules::scene::service::{EdgeRow, NodeRow, NodeUpload, PluginUse, Scene};
use crate::storage::{DraftRow, RowMeta, TunnelNodeRow};
use flwrs_core::postgres::JsonText;
use flwrs_core::postgres::tokio_postgres::Row;
use flwrs_core::store::StoreError;
use serde::de::DeserializeOwned;

type Result<T> = std::result::Result<T, StoreError>;

/// A JSON column (`jsonb`) as its text.
pub(super) fn json_str(r: &Row, column: &str) -> Result<String> {
    Ok(r.try_get::<_, JsonText>(column)?.0)
}

/// A nullable JSON column (`jsonb`) as its text.
pub(super) fn json_opt(r: &Row, column: &str) -> Result<Option<String>> {
    Ok(r.try_get::<_, Option<JsonText>>(column)?.map(|j| j.0))
}

/// A JSON column (`jsonb`), parsed.
fn json<T: DeserializeOwned>(r: &Row, column: &str) -> Result<T> {
    let text = json_str(r, column)?;
    serde_json::from_str(&text).map_err(|e| StoreError::other(format!("{column}: {e}")))
}

/// A hop limit (BIGINT) as the models keep it.
pub(super) fn hops(r: &Row, column: &str) -> Result<Option<u32>> {
    let n: Option<i64> = r.try_get(column)?;
    n.map(|n| u32::try_from(n).map_err(|_| StoreError::other(format!("{column}: {n}"))))
        .transpose()
}

pub(super) fn scene(r: &Row) -> Result<Scene> {
    Ok(Scene {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        enabled: r.try_get("enabled")?,
        max_hops: hops(r, "max_hops")?,
        defaults: json(r, "defaults")?,
        groups: json(r, "groups")?,
        revision: r.try_get("revision")?,
        managed_by: r.try_get("managed_by")?,
        create_time: r.try_get("create_time")?,
        update_time: r.try_get("update_time")?,
    })
}

pub(super) fn node(r: &Row) -> Result<NodeRow> {
    Ok(NodeRow {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        scene_id: r.try_get("scene_id")?,
        node_type: r.try_get("type")?,
        plugin_id: r.try_get("plugin_id")?,
        plugin_version: r.try_get("plugin_version")?,
        config: json_str(r, "config")?,
        ui: json_opt(r, "ui")?,
        create_time: r.try_get("create_time")?,
        update_time: r.try_get("update_time")?,
    })
}

pub(super) fn edge(r: &Row) -> Result<EdgeRow> {
    Ok(EdgeRow {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        scene_id: r.try_get("scene_id")?,
        source_node_id: r.try_get("source_node_id")?,
        target_node_id: r.try_get("target_node_id")?,
        mapping: json_opt(r, "mapping")?,
        ui: json_opt(r, "ui")?,
        create_time: r.try_get("create_time")?,
        update_time: r.try_get("update_time")?,
    })
}

pub(super) fn upload(r: &Row) -> Result<NodeUpload> {
    Ok(NodeUpload {
        node_id: r.try_get("node_id")?,
        name: r.try_get("name")?,
        sha256: r.try_get("sha256")?,
        size: r.try_get("size")?,
        create_time: r.try_get("create_time")?,
    })
}

pub(super) fn row_meta(r: &Row) -> Result<RowMeta> {
    Ok(RowMeta {
        id: r.try_get("id")?,
        base_hash: r.try_get("base_hash")?,
        removed: r.try_get("removed")?,
        conflict: r.try_get("conflict")?,
    })
}

pub(super) fn draft(r: &Row) -> Result<DraftRow> {
    Ok(DraftRow {
        scene_id: r.try_get("scene_id")?,
        base_revision: r.try_get("base_revision")?,
        name: r.try_get("name")?,
        max_hops: hops(r, "max_hops")?,
        defaults: json(r, "defaults")?,
        groups: json(r, "groups")?,
        base_hash: r.try_get("base_hash")?,
        conflict: r.try_get("conflict")?,
        create_time: r.try_get("create_time")?,
        update_time: r.try_get("update_time")?,
        submit_state: r.try_get("submit_state")?,
        submit_problems: json_opt(r, "submit_problems")?,
        submit_message: r.try_get("submit_message")?,
        submit_time: r.try_get("submit_time")?,
        submit_id: r.try_get("submit_id")?,
    })
}

pub(super) fn plugin(r: &Row) -> Result<Plugin> {
    Ok(Plugin {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        version: r.try_get("version")?,
        plugin_type: r.try_get("type")?,
        description: r.try_get("description")?,
        manifest: json_str(r, "manifest")?,
        launch_args_schema: json_opt(r, "launch_args_schema")?,
        in_schema: json_opt(r, "in_schema")?,
        out_schema: json_opt(r, "out_schema")?,
        install_path: r.try_get("install_path")?,
        archive_sha256: r.try_get("archive_sha256")?,
        create_time: r.try_get("create_time")?,
        update_time: r.try_get("update_time")?,
    })
}

pub(super) fn plugin_use(r: &Row) -> Result<PluginUse> {
    Ok(PluginUse {
        plugin_id: r.try_get("plugin_id")?,
        scene_id: r.try_get("scene_id")?,
        scene_name: r.try_get("scene_name")?,
        node_id: r.try_get("node_id")?,
        node_name: r.try_get("node_name")?,
        draft_only: r.try_get("draft_only")?,
    })
}

pub(super) fn tunnel_node(r: &Row) -> Result<TunnelNodeRow> {
    Ok(TunnelNodeRow {
        scene_id: r.try_get("scene_id")?,
        scene_name: r.try_get("scene_name")?,
        scene_enabled: r.try_get("scene_enabled")?,
        node_id: r.try_get("node_id")?,
        node_name: r.try_get("node_name")?,
        plugin_id: r.try_get("plugin_id")?,
        config: json_str(r, "config")?,
    })
}
