//! Stored checks: each scene's check is run when something it depends on
//! changes and written to the main database (`scene_checks`), so the
//! scenes list and the overview read it instead of checking.
//!
//! What a check compares across scenes (listen ports, reservations, tunnel
//! broadcast ids) goes through an index of keys per scene
//! (`scene_check_keys`): a scene's rules look up the scenes sharing a key,
//! and a change rechecks the scenes sharing a key with what changed.
//!
//! The checker (`watch_checks`) runs on a single server, or on a cluster's
//! assigner, so there's one writer. Each round rechecks the scenes whose
//! stored check is missing or was run on another revision or enabled state
//! (changes on any instance included), those using a plugin that changed,
//! every scene when the machines scenes run on changed (and at start), and
//! for each of those, the scenes sharing one of its keys (those that shared
//! one it lost are marked out of date when it loses it, `index_keys`).

use super::{Enabled, SceneCheck, Service, ServiceError};
use crate::modules::reservations::KEY_SEP;
use crate::modules::tunnel;
use crate::storage::{CheckRow, Ops, Store};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

/// How often the checker looks without being woken (a missed wake-up, a
/// change of the machines scenes run on).
const TICK: Duration = Duration::from_secs(5);
/// A burst of changes is taken in one round.
const COALESCE: Duration = Duration::from_millis(150);
/// Checks written per transaction.
const BATCH: usize = 50;

/// `listen:<port>` (`listen:<address>` when it isn't one); none for port 0.
pub(crate) fn listen_key(address: &str) -> Option<String> {
    match address.parse::<std::net::SocketAddr>() {
        Ok(a) if a.port() == 0 => None,
        Ok(a) => Some(format!("listen:{}", a.port())),
        Err(_) => Some(format!("listen:{address}")),
    }
}

pub(crate) fn tunnel_key(broadcast_id: &str) -> String {
    format!("tunnel:{broadcast_id}")
}

/// What finds the scenes sharing `keys` (`scenes_with_keys`): the keys
/// themselves and, for paths and locations, what contains them (exact),
/// and what they contain (prefixes).
pub(crate) fn key_matches(keys: &[String]) -> (Vec<String>, Vec<String>) {
    let mut exact = BTreeSet::new();
    let mut prefixes = BTreeSet::new();
    for key in keys {
        exact.insert(key.clone());
        let Some((kind, rest)) = key
            .split_once(':')
            .filter(|(kind, _)| matches!(*kind, "path" | "location"))
        else {
            continue;
        };
        prefixes.insert(key.clone());
        let mut parent = format!("{kind}:");
        let parts: Vec<&str> = rest.split(KEY_SEP).filter(|p| !p.is_empty()).collect();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            parent.push_str(part);
            parent.push(KEY_SEP);
            exact.insert(parent.clone());
        }
        if kind == "path" {
            exact.insert("path:".into());
        }
    }
    (exact.into_iter().collect(), prefixes.into_iter().collect())
}

/// `2 problems: <the first>`.
pub(crate) fn summary(problems: &[String]) -> Option<String> {
    let first = problems.first()?;
    let n = problems.len();
    Some(format!(
        "{n} problem{}: {first}",
        if n == 1 { "" } else { "s" }
    ))
}

/// Whether this server writes the stored checks: a single server, or a
/// cluster's assigner.
pub(super) fn may_check() -> bool {
    !crate::modules::cluster::enabled() || crate::modules::cluster::is_assigner()
}

/// Marks the stored checks of the scenes sharing one of `keys` with
/// `scene_id` out of date.
async fn stale_neighbours(
    tx: &mut (impl Ops + ?Sized),
    scene_id: &str,
    keys: &[String],
) -> Result<(), ServiceError> {
    if keys.is_empty() {
        return Ok(());
    }
    let (exact, prefixes) = key_matches(keys);
    let ids = tx
        .scenes_with_keys(scene_id, &exact, &prefixes, false)
        .await?;
    if !ids.is_empty() {
        tx.mark_checks_stale(&ids).await?;
    }
    Ok(())
}

/// Writes `batch` in one transaction (counted as a change to scenes, so a
/// cluster's other instances hear of it) and empties it.
async fn write(
    conn: &mut (impl Ops + ?Sized),
    batch: &mut Vec<CheckRow>,
) -> Result<usize, ServiceError> {
    if batch.is_empty() {
        return Ok(0);
    }
    let mut tx = conn.begin().await?;
    for row in batch.iter() {
        tx.put_check(row).await?;
    }
    tx.commit().await?;
    Ok(std::mem::take(batch).len())
}

impl Service {
    /// The keys of what the scene's live nodes hold that other scenes'
    /// checks compare with, sorted.
    pub(crate) async fn live_check_keys(
        &self,
        conn: &mut (impl Ops + ?Sized),
        scene_id: &str,
    ) -> Result<Vec<String>, ServiceError> {
        let mut keys = BTreeSet::new();
        for (_, _, address) in self.listeners(conn, Store::Live, scene_id).await? {
            keys.extend(listen_key(&address));
        }
        let (declared, _) = self.declared_resources(conn, Store::Live, scene_id).await?;
        for (_, _, d) in declared {
            keys.insert(d.resource.check_key());
        }
        for row in conn.list_nodes(Store::Live, scene_id).await? {
            if tunnel::is_tunnel(&row.plugin_id) {
                let node = super::Node::try_from(row)?;
                if let Some(id) = tunnel::broadcast_id(&node.config.launch_args) {
                    keys.insert(tunnel_key(id));
                }
            }
        }
        Ok(keys.into_iter().collect())
    }

    /// Brings the scene's keys in the index up to date, in the caller's
    /// transaction. The scenes sharing a key it no longer has get their
    /// stored checks marked out of date (the checker finds the ones
    /// sharing its current keys itself).
    pub(crate) async fn index_keys(
        &self,
        tx: &mut (impl Ops + ?Sized),
        scene_id: &str,
    ) -> Result<(), ServiceError> {
        let new = self.live_check_keys(&mut *tx, scene_id).await?;
        let old = tx.check_keys(scene_id).await?;
        if old == new {
            return Ok(());
        }
        tx.set_check_keys(scene_id, &new).await?;
        let gone: Vec<String> = old.into_iter().filter(|k| !new.contains(k)).collect();
        stale_neighbours(tx, scene_id, &gone).await
    }

    /// Before a scene is deleted (its keys go with it), in the delete's
    /// transaction: the scenes sharing a key with it are marked out of date.
    pub(crate) async fn unindex_keys(
        &self,
        tx: &mut (impl Ops + ?Sized),
        scene_id: &str,
    ) -> Result<(), ServiceError> {
        let keys = tx.check_keys(scene_id).await?;
        stale_neighbours(tx, scene_id, &keys).await
    }

    /// A live change to the scene's graph, in its write transaction: the
    /// revision bumped (its stored check is stale from now on) and its keys
    /// in the index brought up to date, so other scenes' checks find it at
    /// once.
    pub(crate) async fn revised(
        &self,
        tx: &mut (impl Ops + ?Sized),
        scene_id: &str,
    ) -> Result<(), ServiceError> {
        tx.bump_revision(scene_id).await?;
        self.index_keys(tx, scene_id).await?;
        Ok(())
    }

    /// Rechecks `roots` and the scenes sharing a key with one of them
    /// (before or after), and stores their checks and the roots' keys.
    /// Returns how many checks were written.
    pub(crate) async fn recheck(&self, roots: BTreeSet<String>) -> Result<usize, ServiceError> {
        if roots.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn().await?;
        let mut affected = BTreeSet::new();
        for id in &roots {
            let new = match self.live_check_keys(&mut *conn, id).await {
                Ok(keys) => keys,
                Err(ServiceError::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            // Usually written with the change already; a plugin's change
            // (its listen defaults, its resources) may move them too.
            if conn.check_keys(id).await? != new {
                let mut tx = conn.begin().await?;
                self.index_keys(&mut *tx, id).await?;
                tx.commit().await?;
            }
            let (exact, prefixes) = key_matches(&new);
            affected.extend(conn.scenes_with_keys(id, &exact, &prefixes, false).await?);
        }
        affected.extend(roots);
        let mut others = Enabled::default();
        let mut batch = vec![];
        let mut written = 0;
        for id in affected {
            let Ok(scene) = conn.get_scene(&id).await else {
                continue; // deleted meanwhile
            };
            let check = match self
                .check_store(
                    &mut *conn,
                    Store::Live,
                    &id,
                    &scene.defaults,
                    &scene.groups,
                    &mut others,
                )
                .await
            {
                Ok(check) => check,
                Err(ServiceError::NotFound(_)) => continue,
                Err(e) => {
                    // Left stale: the next round tries again.
                    log::warn!("Scene checks: couldn't check scene [{id}]: {e}");
                    continue;
                }
            };
            let SceneCheck {
                problems,
                warnings,
                mobility,
                ..
            } = check;
            batch.push(CheckRow {
                scene_id: id,
                revision: scene.revision,
                enabled: scene.enabled,
                summary: summary(&problems),
                problems,
                warnings,
                mobility: mobility.and_then(|m| serde_json::to_string(&m).ok()),
            });
            if batch.len() >= BATCH {
                written += write(&mut *conn, &mut batch).await?;
            }
        }
        written += write(&mut *conn, &mut batch).await?;
        if written > 0 {
            // The live views read them again.
            self.lock.bump();
        }
        Ok(written)
    }

    /// One round as the checker runs it: every scene (`full`), or the stale
    /// ones, plus the scenes using the plugins named.
    pub(crate) async fn recheck_round(
        &self,
        full: bool,
        plugins: &[String],
    ) -> Result<usize, ServiceError> {
        let mut roots = BTreeSet::new();
        {
            let mut conn = self.conn().await?;
            roots.extend(if full {
                conn.all_scene_ids().await?
            } else {
                conn.stale_checks().await?
            });
            if !plugins.is_empty() {
                roots.extend(
                    conn.plugin_usage(plugins)
                        .await?
                        .into_iter()
                        .map(|u| u.scene_id),
                );
            }
        }
        self.recheck(roots).await
    }

    /// Each plugin's id → version and archive: what its scenes' checks
    /// depend on.
    async fn plugin_stamps(&self) -> Result<HashMap<String, String>, ServiceError> {
        Ok(self
            .plugins
            .list()
            .await
            .map_err(|e| ServiceError::Unknown(e.to_string()))?
            .into_iter()
            .map(|p| (p.id, format!("{} {}", p.version, p.archive_sha256)))
            .collect())
    }

    /// What every check depends on beyond the scenes and plugins: this
    /// machine's capabilities, and in a cluster the kinds of machine among
    /// its live members (`kinds`).
    fn machines_stamp(&self, cluster: Option<&crate::modules::cluster::Placement>) -> String {
        let members = cluster.map(|p| kinds(p, &self.label_names.lock()));
        format!("{:?} {members:?}", self.plugins.host_capabilities())
    }

    /// Keeps the stored checks up to date (started once at start-up).
    pub(crate) fn watch_checks(&'static self) {
        let mut scenes = self.changes();
        let mut plugins = self.plugin_changes();
        tokio::spawn(async move {
            let mut stamps: Option<HashMap<String, String>> = None;
            let mut machines = String::new();
            let mut full = true;
            loop {
                scenes.borrow_and_update();
                plugins.borrow_and_update();
                if may_check() {
                    let cluster = crate::modules::cluster::placement();
                    full |= self.machines_stamp(cluster.as_ref()) != machines;
                    let round = async {
                        let now = self.plugin_stamps().await?;
                        let changed: Vec<String> = match &stamps {
                            Some(before) => now
                                .iter()
                                .filter(|(id, stamp)| before.get(*id) != Some(stamp))
                                .map(|(id, _)| id.clone())
                                .chain(before.keys().filter(|id| !now.contains_key(*id)).cloned())
                                .collect(),
                            None => vec![],
                        };
                        let written = self.recheck_round(full, &changed).await?;
                        Ok::<_, ServiceError>((now, written))
                    };
                    match crate::modules::cluster::as_assigner(round).await {
                        Ok((now, written)) => {
                            if full {
                                log::debug!("Scene checks: {written} checks written");
                            }
                            stamps = Some(now);
                            full = false;
                            // The same machines, by the labels the checks
                            // just asked for too.
                            machines = self.machines_stamp(cluster.as_ref());
                        }
                        Err(e) => log::warn!("Scene checks: a round failed: {e}"),
                    }
                } else {
                    // Another instance writes them; if this one becomes the
                    // assigner, it starts with every scene.
                    stamps = None;
                    full = true;
                }
                tokio::select! {
                    changed = scenes.changed() => if changed.is_err() { return },
                    _ = plugins.changed() => {}
                    () = tokio::time::sleep(TICK) => {}
                }
                tokio::time::sleep(COALESCE).await;
            }
        });
    }
}

/// The kinds of machine among the live members, each once: whether a scene
/// can run somewhere depends only on them, not on which members or how many
/// there are, so members that come and go beside others like them recheck
/// nothing. Labels count only where scenes ask for them (`names`: a pod's
/// name would make every member a kind of its own). A stored message may so
/// go on naming a member that left, until the scene's next check.
fn kinds(
    cluster: &crate::modules::cluster::Placement,
    names: &BTreeSet<String>,
) -> BTreeSet<String> {
    cluster
        .members
        .iter()
        .map(|(id, caps)| {
            let mut caps = caps.clone();
            caps.labels.retain(|name, _| names.contains(name));
            format!("{caps:?} {:?}", cluster.features.get(id))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_alike_are_one_kind() {
        use flwrs_plugin::package::Capabilities;
        let cluster = |members: &[(&str, &str)]| crate::modules::cluster::Placement {
            members: members
                .iter()
                .map(|(id, zone)| {
                    let mut caps = Capabilities::of_platform("linux", "x86_64");
                    caps.labels.insert("pod".into(), id.to_string());
                    caps.labels.insert("zone".into(), zone.to_string());
                    (id.to_string(), caps)
                })
                .collect(),
            features: members
                .iter()
                .map(|(id, _)| (id.to_string(), BTreeSet::new()))
                .collect(),
        };
        let names = BTreeSet::from(["zone".to_string()]);
        let two = kinds(&cluster(&[("a", "1"), ("b", "2")]), &names);
        assert_eq!(two.len(), 2);
        let more = cluster(&[("b", "2"), ("c", "1"), ("d", "1")]);
        assert_eq!(kinds(&more, &names), two);
        assert_ne!(kinds(&cluster(&[("a", "1")]), &names), two);
        assert_eq!(kinds(&more, &BTreeSet::new()).len(), 1);
    }

    #[test]
    fn paths_find_what_contains_them_and_what_they_contain() {
        let key = format!("path:/{KEY_SEP}data{KEY_SEP}in{KEY_SEP}");
        let (exact, prefixes) = key_matches(std::slice::from_ref(&key));
        assert!(exact.contains(&key));
        assert!(exact.contains(&format!("path:/{KEY_SEP}data{KEY_SEP}")));
        assert!(exact.contains(&format!("path:/{KEY_SEP}")));
        assert!(exact.contains(&"path:".to_string()));
        assert_eq!(prefixes, [key]);
        let (exact, prefixes) = key_matches(&["listen:8080".into()]);
        assert_eq!((exact, prefixes), (vec!["listen:8080".to_string()], vec![]));
    }

    #[test]
    fn listen_keys_go_by_port() {
        assert_eq!(listen_key("0.0.0.0:8080").as_deref(), Some("listen:8080"));
        assert_eq!(listen_key("[::1]:8080").as_deref(), Some("listen:8080"));
        assert_eq!(listen_key("127.0.0.1:0"), None);
        assert_eq!(listen_key("host:1").as_deref(), Some("listen:host:1"));
    }

    #[test]
    fn summaries_count_the_problems() {
        assert_eq!(summary(&[]), None);
        assert_eq!(summary(&["a".into()]).as_deref(), Some("1 problem: a"));
        assert_eq!(
            summary(&["a".into(), "b".into()]).as_deref(),
            Some("2 problems: a")
        );
    }
}
