//! Rows of the main database's tables as the storage layer's types, read by
//! column name (so `SELECT *` and the draft tables' extra columns are fine).

use crate::modules::plugin::service::Plugin;
use crate::modules::scene::service::{EdgeRow, NodeRow, NodeUpload, PluginUse, Scene};
use crate::storage::{DraftRow, RowMeta, TunnelNodeRow};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use flwrs_core::mysql::mysql_async::Row;
use flwrs_core::mysql::mysql_async::prelude::FromValue;
use flwrs_core::store::StoreError;
use serde::de::DeserializeOwned;

type Result<T> = std::result::Result<T, StoreError>;

/// A column, by name (or by place: a number).
pub(super) fn col<T: FromValue>(r: &Row, column: &str) -> Result<T> {
    match r.get_opt::<T, &str>(column) {
        Some(Ok(v)) => Ok(v),
        Some(Err(e)) => Err(StoreError::other(format!("{column}: {e}"))),
        None => Err(StoreError::other(format!("no column {column}"))),
    }
}

/// A column, by place.
pub(super) fn at<T: FromValue>(r: &Row, i: usize) -> Result<T> {
    match r.get_opt::<T, usize>(i) {
        Some(Ok(v)) => Ok(v),
        Some(Err(e)) => Err(StoreError::other(format!("column {i}: {e}"))),
        None => Err(StoreError::other(format!("no column {i}"))),
    }
}

/// A time column (UTC in the table).
pub(super) fn time(r: &Row, column: &str) -> Result<DateTime<Local>> {
    let t: NaiveDateTime = col(r, column)?;
    Ok(Utc.from_utc_datetime(&t).with_timezone(&Local))
}

/// A time column that may be NULL.
pub(super) fn opt_time(r: &Row, column: &str) -> Result<Option<DateTime<Local>>> {
    let t: Option<NaiveDateTime> = col(r, column)?;
    Ok(t.map(|t| Utc.from_utc_datetime(&t).with_timezone(&Local)))
}

/// A JSON column (text), parsed.
fn json<T: DeserializeOwned>(r: &Row, column: &str) -> Result<T> {
    let text: String = col(r, column)?;
    serde_json::from_str(&text).map_err(|e| StoreError::other(format!("{column}: {e}")))
}

/// A hop limit (BIGINT) as the models keep it.
pub(super) fn hops(r: &Row, column: &str) -> Result<Option<u32>> {
    let n: Option<i64> = col(r, column)?;
    n.map(|n| u32::try_from(n).map_err(|_| StoreError::other(format!("{column}: {n}"))))
        .transpose()
}

pub(super) fn scene(r: &Row) -> Result<Scene> {
    Ok(Scene {
        id: col(r, "id")?,
        name: col(r, "name")?,
        enabled: col(r, "enabled")?,
        max_hops: hops(r, "max_hops")?,
        defaults: json(r, "defaults")?,
        groups: json(r, "groups")?,
        revision: col(r, "revision")?,
        managed_by: col(r, "managed_by")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn node(r: &Row) -> Result<NodeRow> {
    Ok(NodeRow {
        id: col(r, "id")?,
        name: col(r, "name")?,
        scene_id: col(r, "scene_id")?,
        node_type: col(r, "type")?,
        plugin_id: col(r, "plugin_id")?,
        plugin_version: col(r, "plugin_version")?,
        config: col(r, "config")?,
        ui: col(r, "ui")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn edge(r: &Row) -> Result<EdgeRow> {
    Ok(EdgeRow {
        id: col(r, "id")?,
        name: col(r, "name")?,
        scene_id: col(r, "scene_id")?,
        source_node_id: col(r, "source_node_id")?,
        target_node_id: col(r, "target_node_id")?,
        mapping: col(r, "mapping")?,
        ui: col(r, "ui")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn upload(r: &Row) -> Result<NodeUpload> {
    Ok(NodeUpload {
        node_id: col(r, "node_id")?,
        name: col(r, "name")?,
        sha256: col(r, "sha256")?,
        size: col(r, "size")?,
        create_time: time(r, "create_time")?,
    })
}

pub(super) fn row_meta(r: &Row) -> Result<RowMeta> {
    Ok(RowMeta {
        id: col(r, "id")?,
        base_hash: col(r, "base_hash")?,
        removed: col(r, "removed")?,
        conflict: col(r, "conflict")?,
    })
}

pub(super) fn draft(r: &Row) -> Result<DraftRow> {
    Ok(DraftRow {
        scene_id: col(r, "scene_id")?,
        base_revision: col(r, "base_revision")?,
        name: col(r, "name")?,
        max_hops: hops(r, "max_hops")?,
        defaults: json(r, "defaults")?,
        groups: json(r, "groups")?,
        base_hash: col(r, "base_hash")?,
        conflict: col(r, "conflict")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
        submit_state: col(r, "submit_state")?,
        submit_problems: col(r, "submit_problems")?,
        submit_message: col(r, "submit_message")?,
        submit_time: opt_time(r, "submit_time")?,
        submit_id: col(r, "submit_id")?,
    })
}

pub(super) fn plugin(r: &Row) -> Result<Plugin> {
    Ok(Plugin {
        id: col(r, "id")?,
        name: col(r, "name")?,
        version: col(r, "version")?,
        plugin_type: col(r, "type")?,
        description: col(r, "description")?,
        manifest: col(r, "manifest")?,
        launch_args_schema: col(r, "launch_args_schema")?,
        in_schema: col(r, "in_schema")?,
        out_schema: col(r, "out_schema")?,
        install_path: col(r, "install_path")?,
        archive_sha256: col(r, "archive_sha256")?,
        create_time: time(r, "create_time")?,
        update_time: time(r, "update_time")?,
    })
}

pub(super) fn plugin_use(r: &Row) -> Result<PluginUse> {
    Ok(PluginUse {
        plugin_id: col(r, "plugin_id")?,
        scene_id: col(r, "scene_id")?,
        scene_name: col(r, "scene_name")?,
        node_id: col(r, "node_id")?,
        node_name: col(r, "node_name")?,
        draft_only: col(r, "draft_only")?,
    })
}

pub(super) fn tunnel_node(r: &Row) -> Result<TunnelNodeRow> {
    Ok(TunnelNodeRow {
        scene_id: col(r, "scene_id")?,
        scene_name: col(r, "scene_name")?,
        scene_enabled: col(r, "scene_enabled")?,
        node_id: col(r, "node_id")?,
        node_name: col(r, "node_name")?,
        plugin_id: col(r, "plugin_id")?,
        config: col(r, "config")?,
    })
}
