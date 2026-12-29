use crate::modules::node_config::SceneDefaults;
use crate::modules::scene::service::{EdgeRow, ListFilters, NodeRow, NodeUpload, PluginUse, Scene};
use crate::storage::{EdgeValues, NodeValues, SceneNameRow, ScenePageRow, Store, TunnelNodeRow};

use super::rows::{self, at, col};
use super::{Result, TableNames, all, exec, json_text, now, one, opt, v};
use flwrs_core::mysql::Conn;
use flwrs_core::mysql::mysql_async;
use flwrs_core::store::StoreError;
use flwrs_types::groups::Group;

// --- uploaded node files ---

pub(super) async fn list_uploads(
    c: &mut Conn,
    store: Store,
    node_id: &str,
) -> Result<Vec<NodeUpload>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE node_id = ? ORDER BY \"name\"",
            store.uploads()
        ),
        vec![v(node_id)],
        rows::upload,
    )
    .await
}

pub(super) async fn list_scene_uploads(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
) -> Result<Vec<NodeUpload>> {
    all(
        c,
        &format!(
            "SELECT u.* FROM {} u JOIN {} n ON n.id = u.node_id \
             WHERE n.scene_id = ?{} ORDER BY u.node_id, u.\"name\"",
            store.uploads(),
            store.nodes(),
            store.present("n.")
        ),
        vec![v(scene_id)],
        rows::upload,
    )
    .await
}

pub(super) async fn get_upload(
    c: &mut Conn,
    store: Store,
    node_id: &str,
    name: &str,
) -> Result<NodeUpload> {
    one(
        c,
        &format!(
            "SELECT * FROM {} WHERE node_id = ? AND \"name\" = ?",
            store.uploads()
        ),
        vec![v(node_id), v(name)],
        rows::upload,
    )
    .await
}

/// Adds or replaces the node's upload named `name`.
pub(super) async fn put_upload(
    c: &mut Conn,
    store: Store,
    node_id: &str,
    name: &str,
    sha256: &str,
    size: i64,
) -> Result<NodeUpload> {
    exec(
        c,
        &format!(
            "INSERT INTO {} (node_id, \"name\", sha256, \"size\", create_time) \
             VALUES (?, ?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE sha256 = VALUES(sha256), \"size\" = VALUES(\"size\"), \
                 create_time = VALUES(create_time)",
            store.uploads()
        ),
        vec![v(node_id), v(name), v(sha256), v(size), now()],
    )
    .await?;
    get_upload(c, store, node_id, name).await
}

pub(super) async fn delete_upload(
    c: &mut Conn,
    store: Store,
    node_id: &str,
    name: &str,
) -> Result<u64> {
    exec(
        c,
        &format!(
            "DELETE FROM {} WHERE node_id = ? AND \"name\" = ?",
            store.uploads()
        ),
        vec![v(node_id), v(name)],
    )
    .await
}

/// Every stored file some node still has, live or in a draft (tombstones
/// included: a restore brings their files back): (name, sha256).
pub(super) async fn stored_files(c: &mut Conn) -> Result<Vec<(String, String)>> {
    all(
        c,
        "SELECT \"name\", sha256 FROM ~.scene_node_uploads \
         UNION SELECT \"name\", sha256 FROM ~.scene_draft_node_uploads \
         UNION SELECT \"name\", sha256 FROM ~.scene_draft_history_uploads",
        vec![],
        |r| Ok((at(r, 0)?, at(r, 1)?)),
    )
    .await
}

// --- scenes ---

pub(super) async fn get_scene(c: &mut Conn, id: &str) -> Result<Scene> {
    one(
        c,
        "SELECT * FROM ~.scenes WHERE id = ?",
        vec![v(id)],
        rows::scene,
    )
    .await
}

pub(super) async fn create_scene(
    c: &mut Conn,
    id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<Scene> {
    let t = now();
    exec(
        c,
        "INSERT INTO ~.scenes (id, \"name\", max_hops, defaults, \"groups\", create_time, update_time) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vec![
            v(id),
            v(name),
            v(max_hops.map(i64::from)),
            v(json_text(defaults)?),
            v(json_text(groups)?),
            t.clone(),
            t,
        ],
    )
    .await?;
    get_scene(c, id).await
}

/// `sql` (an UPDATE) changed the row, else it's `NotFound`.
async fn found(c: &mut Conn, sql: &str, params: super::Params) -> Result<()> {
    match exec(c, sql, params).await? {
        0 => Err(StoreError::NotFound),
        _ => Ok(()),
    }
}

pub(super) async fn update_scene(
    c: &mut Conn,
    id: &str,
    name: &str,
    max_hops: Option<u32>,
    defaults: &SceneDefaults,
    groups: &[Group],
) -> Result<Scene> {
    found(
        c,
        "UPDATE ~.scenes SET \"name\" = ?, max_hops = ?, defaults = ?, \"groups\" = ?, update_time = ? \
         WHERE id = ?",
        vec![
            v(name),
            v(max_hops.map(i64::from)),
            v(json_text(defaults)?),
            v(json_text(groups)?),
            now(),
            v(id),
        ],
    )
    .await?;
    get_scene(c, id).await
}

/// Counts a committed change to the scene's live graph.
pub(super) async fn bump_revision(c: &mut Conn, scene_id: &str) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scenes SET revision = revision + 1 WHERE id = ?",
        vec![v(scene_id)],
    )
    .await?;
    Ok(())
}

pub(super) async fn set_scene_enabled(c: &mut Conn, id: &str, enabled: bool) -> Result<Scene> {
    found(
        c,
        "UPDATE ~.scenes SET enabled = ?, update_time = ? WHERE id = ?",
        vec![v(enabled), now(), v(id)],
    )
    .await?;
    get_scene(c, id).await
}

pub(super) async fn delete_scene(c: &mut Conn, id: &str) -> Result<u64> {
    exec(c, "DELETE FROM ~.scenes WHERE id = ?", vec![v(id)]).await
}

/// Every scene, newest first.
pub(super) async fn all_scenes(c: &mut Conn) -> Result<Vec<Scene>> {
    all(
        c,
        "SELECT * FROM ~.scenes ORDER BY create_time DESC, id DESC",
        vec![],
        rows::scene,
    )
    .await
}

/// The search's condition on `s` (name, id) and its values.
fn search_where(filters: &ListFilters) -> (String, Vec<mysql_async::Value>) {
    let (mut sql, mut values) =
        super::search_cond(&["s.\"name\"", "s.id"], &filters.like_patterns());
    if let Some(enabled) = filters.enabled {
        sql.push_str(" AND s.enabled = ?");
        values.push(v(enabled));
    }
    (sql, values)
}

pub(super) async fn scene_page(c: &mut Conn, filters: &ListFilters) -> Result<Vec<ScenePageRow>> {
    let (cond, mut values) = search_where(filters);
    let sql = format!(
        "SELECT s.*, \
             (SELECT COUNT(*) FROM ~.scene_nodes n WHERE n.scene_id = s.id) AS node_count, \
             (SELECT COUNT(*) FROM ~.scene_edges e WHERE e.scene_id = s.id) AS edge_count, \
             c.problems AS check_problems, c.warnings AS check_warnings \
         FROM ~.scenes s LEFT JOIN ~.scene_checks c ON c.scene_id = s.id \
         WHERE {cond} ORDER BY s.create_time DESC, s.id DESC LIMIT ? OFFSET ?"
    );
    values.push(v(filters.limit));
    values.push(v(filters.offset));
    all(c, &sql, values, |r| {
        Ok(ScenePageRow {
            scene: rows::scene(r)?,
            nodes: col(r, "node_count")?,
            edges: col(r, "edge_count")?,
            check: super::checks::stored_check(r)?,
        })
    })
    .await
}

pub(super) async fn scene_names(c: &mut Conn, ids: &[String]) -> Result<Vec<SceneNameRow>> {
    let mut out = vec![];
    for chunk in ids.chunks(500) {
        let sql = format!(
            "SELECT s.id, s.\"name\", k.mobility, s.defaults FROM ~.scenes s \
             LEFT JOIN ~.scene_checks k ON k.scene_id = s.id WHERE s.id IN ({})",
            vec!["?"; chunk.len()].join(", ")
        );
        let values = chunk.iter().map(|id| v(id.clone())).collect();
        out.extend(
            all(c, &sql, values, |r| {
                Ok(SceneNameRow {
                    id: at(r, 0)?,
                    name: at(r, 1)?,
                    mobility: at(r, 2)?,
                    defaults: at(r, 3)?,
                })
            })
            .await?,
        );
    }
    Ok(out)
}

pub(super) async fn count_scenes(c: &mut Conn, filters: &ListFilters) -> Result<i64> {
    let (cond, values) = search_where(filters);
    one(
        c,
        &format!("SELECT COUNT(*) FROM ~.scenes s WHERE {cond}"),
        values,
        |r| at(r, 0),
    )
    .await
}

pub(super) async fn set_managed_by(c: &mut Conn, id: &str, managed_by: Option<&str>) -> Result<()> {
    exec(
        c,
        "UPDATE ~.scenes SET managed_by = ? WHERE id = ?",
        vec![v(managed_by), v(id)],
    )
    .await?;
    Ok(())
}

pub(super) async fn managed_scene_id(c: &mut Conn, managed_by: &str) -> Result<Option<String>> {
    let ids = all(
        c,
        "SELECT id FROM ~.scenes WHERE managed_by = ?",
        vec![v(managed_by)],
        |r| at(r, 0),
    );
    Ok(ids.await?.pop())
}

pub(super) async fn enabled_scene_ids(c: &mut Conn) -> Result<Vec<String>> {
    all(
        c,
        "SELECT id FROM ~.scenes WHERE enabled = TRUE ORDER BY create_time, id",
        vec![],
        |r| at(r, 0),
    )
    .await
}

// --- nodes ---

pub(super) async fn list_nodes(c: &mut Conn, store: Store, scene_id: &str) -> Result<Vec<NodeRow>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = ?{} ORDER BY create_time, id",
            store.nodes(),
            store.present("")
        ),
        vec![v(scene_id)],
        rows::node,
    )
    .await
}

pub(super) async fn get_node(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<NodeRow> {
    one(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = ? AND id = ?{}",
            store.nodes(),
            store.present("")
        ),
        vec![v(scene_id), v(id)],
        rows::node,
    )
    .await
}

pub(super) async fn insert_node(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
    n: &NodeValues<'_>,
) -> Result<NodeRow> {
    let t = now();
    exec(
        c,
        &format!(
            "INSERT INTO {} (id, \"name\", scene_id, \"type\", plugin_id, plugin_version, config, \
                 create_time, update_time) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            store.nodes()
        ),
        vec![
            v(id),
            v(n.name),
            v(scene_id),
            v(n.node_type),
            v(n.plugin_id),
            v(n.plugin_version),
            v(n.config),
            t.clone(),
            t,
        ],
    )
    .await?;
    get_node(c, store, scene_id, id).await
}

pub(super) async fn update_node(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
    n: &NodeValues<'_>,
) -> Result<NodeRow> {
    found(
        c,
        &format!(
            "UPDATE {} SET \"name\" = ?, \"type\" = ?, plugin_id = ?, plugin_version = ?, config = ?, \
                 update_time = ? \
             WHERE scene_id = ? AND id = ?{}",
            store.nodes(),
            store.present("")
        ),
        vec![
            v(n.name),
            v(n.node_type),
            v(n.plugin_id),
            v(n.plugin_version),
            v(n.config),
            now(),
            v(scene_id),
            v(id),
        ],
    )
    .await?;
    get_node(c, store, scene_id, id).await
}

/// A node's layout (`ui`), tombstones included: `None` = no such node.
pub(super) async fn get_ui(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<Option<Option<String>>> {
    opt(
        c,
        &format!(
            "SELECT ui FROM {} WHERE scene_id = ? AND id = ?",
            store.nodes()
        ),
        vec![v(scene_id), v(id)],
        |r| at(r, 0),
    )
    .await
}

/// Sets a node's layout (`ui`), tombstones included; no update time: layout
/// isn't content. Returns whether the node is there.
pub(super) async fn set_ui(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
    ui: Option<&str>,
) -> Result<bool> {
    let n = exec(
        c,
        &format!(
            "UPDATE {} SET ui = ? WHERE scene_id = ? AND id = ?",
            store.nodes()
        ),
        vec![v(ui), v(scene_id), v(id)],
    )
    .await?;
    Ok(n > 0)
}

/// As [`set_ui`], for an edge.
pub(super) async fn set_edge_ui(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
    ui: Option<&str>,
) -> Result<bool> {
    let n = exec(
        c,
        &format!(
            "UPDATE {} SET ui = ? WHERE scene_id = ? AND id = ?",
            store.edges()
        ),
        vec![v(ui), v(scene_id), v(id)],
    )
    .await?;
    Ok(n > 0)
}

/// Deletes the row (a draft's tombstone too).
pub(super) async fn delete_node(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<u64> {
    exec(
        c,
        &format!(
            "DELETE FROM {} WHERE scene_id = ? AND id = ?",
            store.nodes()
        ),
        vec![v(scene_id), v(id)],
    )
    .await
}

// --- edges ---

pub(super) async fn list_edges(c: &mut Conn, store: Store, scene_id: &str) -> Result<Vec<EdgeRow>> {
    all(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = ?{} ORDER BY create_time, id",
            store.edges(),
            store.present("")
        ),
        vec![v(scene_id)],
        rows::edge,
    )
    .await
}

pub(super) async fn get_edge(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<EdgeRow> {
    one(
        c,
        &format!(
            "SELECT * FROM {} WHERE scene_id = ? AND id = ?{}",
            store.edges(),
            store.present("")
        ),
        vec![v(scene_id), v(id)],
        rows::edge,
    )
    .await
}

pub(super) async fn insert_edge(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
    e: &EdgeValues<'_>,
) -> Result<EdgeRow> {
    let t = now();
    exec(
        c,
        &format!(
            "INSERT INTO {} (id, \"name\", scene_id, source_node_id, target_node_id, mapping, \
                 create_time, update_time) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            store.edges()
        ),
        vec![
            v(id),
            v(e.name),
            v(scene_id),
            v(e.source_node_id),
            v(e.target_node_id),
            v(e.mapping),
            t.clone(),
            t,
        ],
    )
    .await?;
    get_edge(c, store, scene_id, id).await
}

pub(super) async fn update_edge(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
    e: &EdgeValues<'_>,
) -> Result<EdgeRow> {
    found(
        c,
        &format!(
            "UPDATE {} SET \"name\" = ?, source_node_id = ?, target_node_id = ?, mapping = ?, \
                 update_time = ? \
             WHERE scene_id = ? AND id = ?{}",
            store.edges(),
            store.present("")
        ),
        vec![
            v(e.name),
            v(e.source_node_id),
            v(e.target_node_id),
            v(e.mapping),
            now(),
            v(scene_id),
            v(id),
        ],
    )
    .await?;
    get_edge(c, store, scene_id, id).await
}

pub(super) async fn delete_edge(
    c: &mut Conn,
    store: Store,
    scene_id: &str,
    id: &str,
) -> Result<u64> {
    exec(
        c,
        &format!(
            "DELETE FROM {} WHERE scene_id = ? AND id = ?",
            store.edges()
        ),
        vec![v(scene_id), v(id)],
    )
    .await
}

/// Which nodes use which plugins: live ones, and nodes only in a draft
/// (NULL names sort first in MySQL, as asked of the other backends).
pub(super) async fn plugin_usage(c: &mut Conn, plugin_ids: &[String]) -> Result<Vec<PluginUse>> {
    let among = |column: &str| {
        if plugin_ids.is_empty() {
            return "TRUE".to_string();
        }
        format!("{column} IN ({})", vec!["?"; plugin_ids.len()].join(", "))
    };
    let (live, draft) = (among("n.plugin_id"), among("d.plugin_id"));
    let values: Vec<mysql_async::Value> = plugin_ids
        .iter()
        .chain(plugin_ids)
        .map(|id| v(id.clone()))
        .collect();
    all(
        c,
        &format!(
            "SELECT n.plugin_id, n.scene_id, s.\"name\" AS scene_name, n.id AS node_id, n.\"name\" AS node_name, \
                 FALSE AS draft_only \
             FROM ~.scene_nodes n JOIN ~.scenes s ON s.id = n.scene_id WHERE {live} \
             UNION ALL \
             SELECT d.plugin_id, d.scene_id, s.\"name\", d.id, d.\"name\", TRUE \
             FROM ~.scene_draft_nodes d JOIN ~.scenes s ON s.id = d.scene_id \
             WHERE d.removed = FALSE AND NOT EXISTS (SELECT 1 FROM ~.scene_nodes n WHERE n.id = d.id) AND {draft} \
             ORDER BY 3, 2, 5, 4"
        ),
        values,
        rows::plugin_use,
    )
    .await
}

pub(super) async fn tunnel_nodes(c: &mut Conn) -> Result<Vec<TunnelNodeRow>> {
    all(
        c,
        "SELECT n.scene_id, s.\"name\" AS scene_name, s.enabled AS scene_enabled, n.id AS node_id, \
             n.\"name\" AS node_name, n.plugin_id, n.config \
         FROM ~.scene_nodes n JOIN ~.scenes s ON s.id = n.scene_id \
         WHERE n.plugin_id IN (?, ?) \
         ORDER BY s.\"name\", s.id, n.\"name\", n.id",
        vec![
            v(crate::modules::tunnel::SINK),
            v(crate::modules::tunnel::SOURCE),
        ],
        rows::tunnel_node,
    )
    .await
}
