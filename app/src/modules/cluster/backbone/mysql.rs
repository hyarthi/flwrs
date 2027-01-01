//! The backbone on MySQL / MariaDB (`[db.cluster]` in a MySQL store).
//! Sessions run in UTC with `ANSI_QUOTES` (`flwrs_core::mysql`).

use super::{
    AbandonRow, Assignment, Backbone, ChangeRow, ChangeTail, Grant, Holder, IssueRow, Joined,
    LocationClash, LocationHolder, LocationRow, Member, MemberRow, MoveOrder, PinRow, Pinning,
    SceneLoadRow, SceneReports, SlotLeaseRow, SlotsPlan, StatusReport, TaintRow, assemble_reports,
    clashes, json, ms, not_holder, plan_slots, scene_leases, scene_lock, slot_lease,
};
use crate::modules::slots::SlotRange;
use async_trait::async_trait;
use flwrs_core::mysql::Pool;
use flwrs_core::mysql::Queryable;
use flwrs_core::mysql::Transaction;
use flwrs_core::mysql::mysql_async;
use flwrs_core::store::StoreError;
use std::time::Duration;

pub(crate) struct MysqlBackbone {
    pool: Pool,
}

impl MysqlBackbone {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// A time column as RFC 3339 text in UTC.
macro_rules! t {
    ($col:literal) => {
        concat!("DATE_FORMAT(", $col, ", '%Y-%m-%dT%H:%i:%s.%fZ')")
    };
}

/// Milliseconds since a time column, on the database's clock.
macro_rules! age {
    ($col:literal) => {
        concat!("TIMESTAMPDIFF(MICROSECOND, ", $col, ", NOW(6)) DIV 1000")
    };
}

/// `NOW(6)` plus a parameter's microseconds.
const LATER: &str = "DATE_ADD(NOW(6), INTERVAL ? MICROSECOND)";

/// Lease row `$a` is held: its owner's instance row is that incarnation's,
/// not left, and its heartbeat's expiry is ahead (leases ride on it).
macro_rules! live {
    ($a:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM ~.instances i WHERE i.id = ",
            $a,
            ".owner AND i.incarnation = ",
            $a,
            ".owner_incarnation AND i.\"state\" <> 'left' AND i.expire_time > NOW(6))"
        )
    };
}

/// The instances whose leases are held, joined to lease row `l`.
const LIVE_OWNER: &str =
    "JOIN ~.instances i ON i.id = l.owner AND i.incarnation = l.owner_incarnation
     AND i.\"state\" <> 'left' AND i.expire_time > NOW(6)";

fn micros(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// Counts a change: the counter moved (its row lock held until the
/// transaction ends, so versions commit in order) and what it's about
/// logged with the new version (`super::Logged`).
async fn bump(tx: &mut Transaction<'_>, logged: &[super::Logged<'_>]) -> Result<i64, StoreError> {
    tx.query_drop("UPDATE ~.changes SET version = version + 1 WHERE id = 1")
        .await?;
    let version: Option<i64> = tx
        .query_first("SELECT version FROM ~.changes WHERE id = 1")
        .await?;
    let version = version.ok_or_else(|| StoreError::other("the changes row is missing"))?;
    let (topics, items) = super::log_columns(logged);
    let rows: Vec<(String, Option<String>)> = topics.into_iter().zip(items).collect();
    for chunk in rows.chunks(500) {
        let mut sql = String::from("INSERT INTO ~.change_log (version, topic, item) VALUES ");
        let mut params: Vec<mysql_async::Value> = Vec::with_capacity(chunk.len() * 3);
        for (n, (topic, item)) in chunk.iter().enumerate() {
            sql.push_str(if n == 0 { "(?, ?, ?)" } else { ", (?, ?, ?)" });
            params.push(version.into());
            params.push(topic.as_str().into());
            params.push(item.as_deref().into());
        }
        tx.exec_drop(sql, params).await?;
    }
    Ok(version)
}

impl MysqlBackbone {
    /// [`Backbone::acquire_slots`], once.
    async fn acquire_slots_once(
        &self,
        scene: &str,
        range: SlotRange,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<Option<Grant>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let member: Option<i64> = tx
            .exec_first(
                "SELECT 1 FROM ~.instances
                 WHERE id = ? AND incarnation = ? AND \"state\" <> 'left'
                   AND expire_time > NOW(6) LOCK IN SHARE MODE",
                (id, incarnation),
            )
            .await?;
        if member.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }
        let lock = scene_lock(scene);
        tx.exec_drop(
            "INSERT INTO ~.leases (resource) VALUES (?) ON DUPLICATE KEY UPDATE resource = resource",
            (&lock,),
        )
        .await?;
        let _: Option<i64> = tx
            .exec_first(
                "SELECT 1 FROM ~.leases WHERE resource = ? FOR UPDATE",
                (&lock,),
            )
            .await?;
        let prefix = scene_leases(scene);
        let read: Vec<SlotRead> = tx
            .exec(
                concat!(
                    "SELECT resource, owner, owner_incarnation, epoch, owner IS NOT NULL AND ",
                    live!("leases"),
                    " FROM ~.leases WHERE resource LIKE ? ESCAPE '!' ORDER BY resource FOR UPDATE"
                ),
                (super::like_prefix(&prefix),),
            )
            .await?;
        let rows: Vec<SlotLeaseRow> = read
            .into_iter()
            .map(|(resource, owner, incarnation, epoch, live)| SlotLeaseRow {
                resource,
                owner,
                incarnation,
                epoch,
                live: live != 0,
            })
            .collect();
        let resource = slot_lease(scene, range);
        let floor = match super::unit_floor(scene) {
            Some((of, prefix)) => {
                let rows: Vec<(String, i64)> = tx
                    .exec(
                        "SELECT resource, epoch FROM ~.leases WHERE resource LIKE ? ESCAPE '!'",
                        (super::like_prefix(&prefix),),
                    )
                    .await?;
                super::floor_of(of, &rows)
            }
            None => 0,
        };
        let grant = match plan_slots(scene, &rows, range, id, incarnation, floor) {
            SlotsPlan::Refused => {
                tx.rollback().await?;
                return Ok(None);
            }
            SlotsPlan::Renew => {
                let epoch = rows
                    .iter()
                    .find(|r| r.resource == resource)
                    .map_or(0, |r| r.epoch);
                Grant {
                    epoch,
                    version: None,
                }
            }
            SlotsPlan::Take {
                copies,
                deletes,
                epoch,
                fresh,
            } => {
                for (from, to) in &copies {
                    tx.exec_drop(
                        "INSERT INTO ~.leases
                             (resource, owner, owner_incarnation, epoch, acquire_time, expire_time)
                         SELECT ?, owner, owner_incarnation, epoch, acquire_time, expire_time
                         FROM ~.leases WHERE resource = ?",
                        (to, from),
                    )
                    .await?;
                }
                for gone in &deletes {
                    tx.exec_drop("DELETE FROM ~.leases WHERE resource = ?", (gone,))
                        .await?;
                }
                tx.exec_drop(
                    format!(
                        "INSERT INTO ~.leases
                             (resource, owner, owner_incarnation, epoch, acquire_time, expire_time)
                         VALUES (?, ?, ?, ?, NOW(6), {LATER})"
                    ),
                    (&resource, id, incarnation, epoch, micros(ttl)),
                )
                .await?;
                Grant {
                    epoch,
                    version: if fresh {
                        Some(bump(&mut tx, &[("lease", Some(resource.as_str()))]).await?)
                    } else {
                        None
                    },
                }
            }
        };
        tx.commit().await?;
        Ok(Some(grant))
    }
}

/// A slot lease as `acquire_slots` reads it: resource, owner, its
/// incarnation, epoch, live.
type SlotRead = (String, Option<String>, Option<String>, i64, i64);

/// A deadlock or a lock wait timed out: the statement (a deadlock: the
/// transaction) undone, worth another go.
fn is_lock_conflict(e: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    matches!(
        e.downcast_ref::<flwrs_core::mysql::mysql_async::Error>(),
        Some(flwrs_core::mysql::mysql_async::Error::Server(s)) if matches!(s.code, 1205 | 1213)
    )
}

impl MysqlBackbone {
    /// Every instance, or those with these ids.
    async fn members_where(
        &self,
        ids: Option<&[String]>,
        ttl: Duration,
    ) -> Result<Vec<MemberRow>, StoreError> {
        let mut c = self.pool.get().await?;
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
        )> = c
            .exec(
                format!(
                    "{}{} ORDER BY id",
                    concat!(
                        "SELECT id, incarnation, \"state\", addresses, labels, capabilities, ",
                        t!("join_time"),
                        ", ",
                        t!("heartbeat_time"),
                        ", ",
                        age!("heartbeat_time"),
                        " FROM ~.instances WHERE incarnation <> ''"
                    ),
                    in_list(" AND id", ids)
                ),
                ids.unwrap_or_default().to_vec(),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    id,
                    incarnation,
                    state,
                    addresses,
                    labels,
                    capabilities,
                    join,
                    heartbeat,
                    age,
                )| {
                    MemberRow {
                        id,
                        incarnation,
                        alive: state != "left" && (age as f64) < ms(ttl),
                        state,
                        addresses: json(&addresses),
                        labels: json(&labels),
                        capabilities: json(&capabilities),
                        join_time: join,
                        heartbeat_time: heartbeat,
                        heartbeat_age_ms: age,
                    }
                },
            )
            .collect())
    }

    async fn assignments_where(
        &self,
        scene_ids: Option<&[String]>,
    ) -> Result<Vec<Assignment>, StoreError> {
        let mut c = self.pool.get().await?;
        type Row = (
            String,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            bool,
            i64,
            String,
            String,
        );
        let rows: Vec<Row> = c
            .exec(
                format!(
                    "{}{} ORDER BY scene_id",
                    concat!(
                        "SELECT scene_id, instance_id, problem, ",
                        t!("assign_time"),
                        ", cause, abandonable, ",
                        age!("assign_time"),
                        ", hosts, replicas FROM ~.assignments WHERE TRUE"
                    ),
                    in_list(" AND scene_id", scene_ids)
                ),
                scene_ids.unwrap_or_default().to_vec(),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    scene_id,
                    instance_id,
                    problem,
                    time,
                    cause,
                    abandonable,
                    age,
                    hosts,
                    replicas,
                )| {
                    Assignment {
                        scene_id,
                        instance_id,
                        problem,
                        assign_time: Some(time),
                        cause,
                        abandonable,
                        age_ms: Some(age),
                        hosts: super::hosts_of(&hosts),
                        replicas: super::replicas_of(&replicas),
                    }
                },
            )
            .collect())
    }
}

/// ` <column> IN (?, …)` for `ids`, nothing for `None`.
fn in_list(column: &str, ids: Option<&[String]>) -> String {
    match ids {
        None => String::new(),
        Some(ids) => format!("{column} IN ({})", vec!["?"; ids.len()].join(", ")),
    }
}

#[async_trait]
impl Backbone for MysqlBackbone {
    async fn join(&self, m: &Member, ttl: Duration) -> Result<Joined, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        // A row to lock, so two newcomers with the same id take turns.
        tx.exec_drop(
            "INSERT INTO ~.instances (id, incarnation, \"state\", addresses, labels, capabilities, heartbeat_time)
             VALUES (?, '', 'left', '{}', '{}', '{}', '1970-01-02 00:00:00')
             ON DUPLICATE KEY UPDATE id = id",
            (&m.id,),
        )
        .await?;
        let row: Option<(String, String, i64)> = tx
            .exec_first(
                concat!(
                    "SELECT incarnation, \"state\", ",
                    age!("heartbeat_time"),
                    " FROM ~.instances WHERE id = ? FOR UPDATE"
                ),
                (&m.id,),
            )
            .await?;
        let (incarnation, state, age) =
            row.ok_or_else(|| StoreError::other("the instance row is missing"))?;
        if incarnation != m.incarnation && state != "left" && (age as f64) < ms(ttl) {
            tx.rollback().await?;
            return Ok(Joined::Held {
                incarnation,
                heartbeat_age: Duration::from_millis(age.max(0) as u64),
            });
        }
        tx.exec_drop(
            format!(
                "UPDATE ~.instances SET incarnation = ?, \"state\" = 'active', addresses = ?,
                     labels = ?, capabilities = ?, join_time = NOW(6), heartbeat_time = NOW(6),
                     expire_time = {LATER}
                 WHERE id = ?"
            ),
            (
                &m.incarnation,
                m.addresses.to_string(),
                m.labels.to_string(),
                m.capabilities.to_string(),
                micros(ttl),
                &m.id,
            ),
        )
        .await?;
        let version = bump(&mut tx, &[("member", Some(m.id.as_str()))]).await?;
        tx.commit().await?;
        Ok(Joined::Joined { version })
    }

    async fn heartbeat(
        &self,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<bool, StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            format!(
                "UPDATE ~.instances SET heartbeat_time = NOW(6), expire_time = {LATER}
                 WHERE id = ? AND incarnation = ? AND \"state\" <> 'left'
                   AND expire_time > NOW(6)"
            ),
            (micros(ttl), id, incarnation),
        )
        .await?;
        Ok(c.affected_rows() == 1)
    }

    async fn set_capabilities(
        &self,
        id: &str,
        incarnation: &str,
        capabilities: &serde_json::Value,
    ) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        // Matched rows, not changed ones: the same capabilities again still
        // count as this incarnation's row.
        let rows: Option<String> = tx
            .exec_first(
                "SELECT incarnation FROM ~.instances
                 WHERE id = ? AND incarnation = ? AND \"state\" <> 'left' FOR UPDATE",
                (id, incarnation),
            )
            .await?;
        if rows.is_none() {
            return Ok(None);
        }
        tx.exec_drop(
            "UPDATE ~.instances SET capabilities = ? WHERE id = ? AND incarnation = ?",
            (capabilities.to_string(), id, incarnation),
        )
        .await?;
        let version = bump(&mut tx, &[("member", Some(id))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn set_draining(&self, id: &str, draining: bool) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        // Matched rows, not changed ones: draining twice still finds it.
        let found: Option<String> = tx
            .exec_first(
                "SELECT id FROM ~.instances
                 WHERE id = ? AND \"state\" IN ('active', 'draining') FOR UPDATE",
                (id,),
            )
            .await?;
        if found.is_none() {
            return Ok(None);
        }
        tx.exec_drop(
            "UPDATE ~.instances SET \"state\" = ? WHERE id = ?",
            (if draining { "draining" } else { "active" }, id),
        )
        .await?;
        let version = bump(&mut tx, &[("member", Some(id))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn leave(&self, id: &str, incarnation: &str) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        tx.exec_drop(
            "UPDATE ~.instances SET \"state\" = 'left' WHERE id = ? AND incarnation = ?",
            (id, incarnation),
        )
        .await?;
        tx.exec_drop(
            "UPDATE ~.leases SET owner = NULL, owner_incarnation = NULL, expire_time = NOW(6)
             WHERE owner = ? AND owner_incarnation = ?",
            (id, incarnation),
        )
        .await?;
        tx.exec_drop(
            "DELETE FROM ~.status_reports WHERE instance_id = ? AND incarnation = ?",
            (id, incarnation),
        )
        .await?;
        if tx.affected_rows() > 0 {
            tx.exec_drop("DELETE FROM ~.scene_reports WHERE instance_id = ?", (id,))
                .await?;
        }
        let version = bump(&mut tx, &[("member", Some(id))]).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn members(&self, ttl: Duration) -> Result<Vec<MemberRow>, StoreError> {
        self.members_where(None, ttl).await
    }

    async fn members_of(
        &self,
        ids: &[String],
        ttl: Duration,
    ) -> Result<Vec<MemberRow>, StoreError> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        self.members_where(Some(ids), ttl).await
    }

    async fn changes_since(&self, after: i64, limit: u32) -> Result<ChangeTail, StoreError> {
        let mut c = self.pool.get().await?;
        let head: Option<(i64, Option<i64>)> = c
            .query_first(
                "SELECT (SELECT version FROM ~.changes WHERE id = 1),
                        (SELECT min(version) FROM ~.change_log)",
            )
            .await?;
        let (version, floor) =
            head.ok_or_else(|| StoreError::other("the changes row is missing"))?;
        // Versions are dense (each logs a row at least): `limit` versions.
        let rows: Vec<(i64, String, Option<String>)> = c
            .exec(
                "SELECT version, topic, item FROM ~.change_log
                 WHERE version > ? AND version <= ? ORDER BY version, id",
                (after, after + limit.max(1) as i64),
            )
            .await?;
        Ok(ChangeTail {
            rows: rows
                .into_iter()
                .map(|(version, topic, item)| ChangeRow {
                    version,
                    topic,
                    item,
                })
                .collect(),
            floor,
            version,
        })
    }

    async fn note(&self, logged: &[super::Logged<'_>]) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let version = bump(&mut tx, logged).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn prune_changes(&self, age: Duration) -> Result<u64, StoreError> {
        let mut c = self.pool.get().await?;
        let newest: Option<Option<i64>> = c
            .query_first("SELECT max(version) FROM ~.change_log")
            .await?;
        let Some(Some(newest)) = newest else {
            return Ok(0);
        };
        c.exec_drop(
            "DELETE FROM ~.change_log
             WHERE change_time < UTC_TIMESTAMP(6) - INTERVAL ? MICROSECOND AND version < ?",
            (age.as_micros() as i64, newest),
        )
        .await?;
        Ok(c.affected_rows())
    }

    async fn assignments_of(&self, scene_ids: &[String]) -> Result<Vec<Assignment>, StoreError> {
        if scene_ids.is_empty() {
            return Ok(vec![]);
        }
        self.assignments_where(Some(scene_ids)).await
    }
    async fn version(&self) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let version: Option<i64> = c
            .query_first("SELECT version FROM ~.changes WHERE id = 1")
            .await?;
        version.ok_or_else(|| StoreError::other("the changes row is missing"))
    }

    async fn feed(&self) -> Result<std::collections::BTreeMap<String, i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, i64)> = c.query("SELECT topic, version FROM ~.feed").await?;
        Ok(rows.into_iter().collect())
    }

    async fn acquire(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<Option<Grant>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let member: Option<i64> = tx
            .exec_first(
                "SELECT 1 FROM ~.instances
                 WHERE id = ? AND incarnation = ? AND \"state\" <> 'left'
                   AND expire_time > NOW(6) LOCK IN SHARE MODE",
                (id, incarnation),
            )
            .await?;
        if member.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.exec_drop(
            "INSERT INTO ~.leases (resource) VALUES (?) ON DUPLICATE KEY UPDATE resource = resource",
            (resource,),
        )
        .await?;
        let row: Option<(Option<String>, Option<String>, i64, i64)> = tx
            .exec_first(
                concat!(
                    "SELECT owner, owner_incarnation, epoch, ",
                    live!("leases"),
                    " FROM ~.leases WHERE resource = ? FOR UPDATE"
                ),
                (resource,),
            )
            .await?;
        let (owner, owner_inc, epoch, live) =
            row.ok_or_else(|| StoreError::other("the lease row is missing"))?;
        let live = live != 0;
        let mine = owner.as_deref() == Some(id) && owner_inc.as_deref() == Some(incarnation);
        if live && owner.is_some() && !mine {
            tx.rollback().await?;
            return Ok(None);
        }
        // Held already: nothing to write (the heartbeat keeps it).
        let grant = if live && mine {
            Grant {
                epoch,
                version: None,
            }
        } else {
            tx.exec_drop(
                format!(
                    "UPDATE ~.leases SET owner = ?, owner_incarnation = ?, epoch = epoch + 1,
                         acquire_time = NOW(6), expire_time = {LATER}
                     WHERE resource = ?"
                ),
                (id, incarnation, micros(ttl), resource),
            )
            .await?;
            Grant {
                epoch: epoch + 1,
                version: Some(bump(&mut tx, &[("lease", Some(resource))]).await?),
            }
        };
        tx.commit().await?;
        Ok(Some(grant))
    }

    async fn acquire_slots(
        &self,
        scene: &str,
        range: SlotRange,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<Option<Grant>, StoreError> {
        // Instances taking their scenes at once may deadlock on the leases'
        // rows: the loser's transaction is undone, so it's taken again.
        let mut tries = 0;
        loop {
            match self
                .acquire_slots_once(scene, range, id, incarnation, ttl)
                .await
            {
                Err(StoreError::Other(e)) if tries < 3 && is_lock_conflict(&*e) => tries += 1,
                done => return done,
            }
        }
    }

    async fn last_epoch_under(&self, prefix: &str) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let top: Option<Option<i64>> = c
            .exec_first(
                "SELECT MAX(epoch) FROM ~.leases WHERE resource LIKE ? ESCAPE '!'",
                (super::like_prefix(prefix),),
            )
            .await?;
        Ok(top.flatten())
    }

    async fn release(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
    ) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        tx.exec_drop(
            concat!(
                "UPDATE ~.leases SET owner = NULL, owner_incarnation = NULL, expire_time = NOW(6)
                 WHERE resource = ? AND owner = ? AND owner_incarnation = ? AND epoch = ? AND ",
                live!("leases")
            ),
            (resource, id, incarnation, epoch),
        )
        .await?;
        if tx.affected_rows() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
        let version = bump(&mut tx, &[("lease", Some(resource))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn hand_over(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
        to: &str,
    ) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let target: Option<String> = tx
            .exec_first(
                "SELECT incarnation FROM ~.instances
                 WHERE id = ? AND \"state\" = 'active' AND expire_time > NOW(6)
                 LOCK IN SHARE MODE",
                (to,),
            )
            .await?;
        let Some(target) = target else {
            tx.rollback().await?;
            return Ok(None);
        };
        // The holder checked first: MySQL's SET sees the columns it already
        // changed, and its `live` below must see the old ones.
        let held: Option<i64> = tx
            .exec_first(
                concat!(
                    "SELECT 1 FROM ~.leases
                     WHERE resource = ? AND owner = ? AND owner_incarnation = ? AND epoch = ? AND ",
                    live!("leases"),
                    " FOR UPDATE"
                ),
                (resource, id, incarnation, epoch),
            )
            .await?;
        if held.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.exec_drop(
            "UPDATE ~.leases SET owner = ?, owner_incarnation = ?, epoch = epoch + 1,
                 acquire_time = NOW(6)
             WHERE resource = ?",
            (to, target, resource),
        )
        .await?;
        let version = bump(&mut tx, &[("lease", Some(resource))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn holder(&self, resource: &str) -> Result<Option<Holder>, StoreError> {
        let mut c = self.pool.get().await?;
        let row: Option<(String, String, i64, i64)> = c
            .exec_first(
                format!(
                    "SELECT l.owner, l.owner_incarnation, l.epoch,
                            TIMESTAMPDIFF(MICROSECOND, NOW(6), i.expire_time) DIV 1000
                     FROM ~.leases l {LIVE_OWNER} WHERE l.resource = ?"
                ),
                (resource,),
            )
            .await?;
        Ok(row.map(|(owner, incarnation, epoch, expire_in_ms)| Holder {
            owner,
            incarnation,
            epoch,
            expire_in_ms,
        }))
    }

    async fn last_epoch(&self, resource: &str) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        Ok(
            c.exec_first("SELECT epoch FROM ~.leases WHERE resource = ?", (resource,))
                .await?,
        )
    }

    async fn prune_leases(
        &self,
        prefix: &str,
        keep: &std::collections::HashSet<String>,
        age: Duration,
    ) -> Result<u64, StoreError> {
        let mut c = self.pool.get().await?;
        let age = micros(age);
        let stale: Vec<String> = c
            .exec(
                concat!(
                    "SELECT resource FROM ~.leases WHERE resource LIKE ? ESCAPE '!'
                     AND expire_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND) AND NOT ",
                    live!("leases")
                ),
                (super::like_prefix(prefix), age),
            )
            .await?;
        let mut pruned = 0;
        for resource in stale.iter().filter(|r| !super::kept(r, prefix, keep)) {
            c.exec_drop(
                concat!(
                    "DELETE FROM ~.leases WHERE resource = ?
                     AND expire_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND) AND NOT ",
                    live!("leases")
                ),
                (resource, age),
            )
            .await?;
            pruned += c.affected_rows();
        }
        Ok(pruned)
    }

    async fn holders(&self, prefix: &str) -> Result<Vec<(String, Holder)>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, String, String, i64, i64)> = c
            .exec(
                format!(
                    "SELECT l.resource, l.owner, l.owner_incarnation, l.epoch,
                            TIMESTAMPDIFF(MICROSECOND, NOW(6), i.expire_time) DIV 1000
                     FROM ~.leases l {LIVE_OWNER}
                     WHERE l.resource LIKE ? ESCAPE '!'
                     ORDER BY l.resource"
                ),
                (super::like_prefix(prefix),),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(resource, owner, incarnation, epoch, expire_in_ms)| {
                (
                    resource,
                    Holder {
                        owner,
                        incarnation,
                        epoch,
                        expire_in_ms,
                    },
                )
            })
            .collect())
    }

    async fn assignments(&self) -> Result<Vec<Assignment>, StoreError> {
        self.assignments_where(None).await
    }

    async fn assign(
        &self,
        lease: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
        set: &[Assignment],
        remove: &[String],
    ) -> Result<Option<i64>, StoreError> {
        let logged: Vec<super::Logged<'_>> = set
            .iter()
            .map(|a| ("assignment", Some(a.scene_id.as_str())))
            .chain(remove.iter().map(|s| ("assignment", Some(s.as_str()))))
            .collect();
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        // Held while this commits: a takeover waits for it.
        let held: Option<i64> = tx
            .exec_first(
                concat!(
                    "SELECT 1 FROM ~.leases
                     WHERE resource = ? AND owner = ? AND owner_incarnation = ? AND epoch = ? AND ",
                    live!("leases"),
                    " LOCK IN SHARE MODE"
                ),
                (lease, id, incarnation, epoch),
            )
            .await?;
        if held.is_none() {
            return Ok(None);
        }
        for a in set {
            tx.exec_drop(
                "INSERT INTO ~.assignments
                     (scene_id, instance_id, problem, cause, abandonable, hosts, replicas, assign_time)
                 VALUES (?, ?, ?, ?, ?, ?, ?, NOW(6))
                 ON DUPLICATE KEY UPDATE
                     assign_time = IF(instance_id <=> VALUES(instance_id) AND hosts = VALUES(hosts),
                         assign_time, NOW(6)),
                     instance_id = VALUES(instance_id),
                     problem = VALUES(problem),
                     cause = VALUES(cause),
                     abandonable = VALUES(abandonable),
                     hosts = VALUES(hosts),
                     replicas = VALUES(replicas)",
                (
                    &a.scene_id,
                    &a.instance_id,
                    &a.problem,
                    &a.cause,
                    a.abandonable,
                    super::hosts_json(&a.hosts),
                    super::replicas_json(&a.replicas),
                ),
            )
            .await?;
        }
        for scene in remove {
            tx.exec_drop("DELETE FROM ~.assignments WHERE scene_id = ?", (scene,))
                .await?;
        }
        let version = bump(&mut tx, &logged).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn reserve_locations(
        &self,
        h: &LocationHolder<'_>,
        wanted: &[(String, String)],
        declare: Option<&[String]>,
    ) -> Result<Result<(), Vec<LocationClash>>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        // The scene's lease first (as a takeover takes it), then the lock.
        let lease = scene_leases(h.scene_id);
        let held: Option<i64> = tx
            .exec_first(
                concat!(
                    "SELECT 1 FROM ~.leases
                     WHERE resource LIKE ? ESCAPE '!' AND owner = ? AND owner_incarnation = ?
                       AND epoch = ? AND ",
                    live!("leases"),
                    " LOCK IN SHARE MODE"
                ),
                (
                    super::like_prefix(&lease),
                    h.instance_id,
                    h.incarnation,
                    h.epoch,
                ),
            )
            .await?;
        if held.is_none() {
            return Err(not_holder(h));
        }
        let _: Option<i64> = tx
            .query_first("SELECT id FROM ~.reservations_lock WHERE id = 1 FOR UPDATE")
            .await?;
        tx.query_drop(concat!(
            "DELETE FROM ~.reservations
                 WHERE NOT EXISTS (SELECT 1 FROM ~.leases l
                     WHERE l.resource LIKE CONCAT('scene/', reservations.scene_id, '/%')
                       AND l.owner = reservations.instance_id AND l.epoch = reservations.epoch AND ",
            live!("l"),
            ")"
        ))
        .await?;
        let others: Vec<LocationRow> = tx
            .exec(
                "SELECT scene_id, node_id, location, requested, instance_id
                 FROM ~.reservations WHERE scene_id <> ?",
                (h.scene_id,),
            )
            .await?
            .into_iter()
            .map(location_row)
            .collect();
        let clashes = clashes(wanted, &others);
        if !clashes.is_empty() {
            return Ok(Err(clashes));
        }
        let insert = "INSERT INTO ~.reservations
                (scene_id, node_id, location, requested, instance_id, epoch)
             VALUES (?, ?, ?, ?, ?, ?)";
        match declare {
            Some(kept) => {
                let asked: Vec<String> = tx
                    .exec(
                        "SELECT DISTINCT node_id FROM ~.reservations
                         WHERE scene_id = ? AND requested",
                        (h.scene_id,),
                    )
                    .await?;
                tx.exec_drop(
                    "DELETE FROM ~.reservations WHERE scene_id = ? AND NOT requested",
                    (h.scene_id,),
                )
                .await?;
                for node in asked.iter().filter(|n| !kept.contains(n)) {
                    tx.exec_drop(
                        "DELETE FROM ~.reservations WHERE scene_id = ? AND node_id = ?",
                        (h.scene_id, node),
                    )
                    .await?;
                }
                for (node, location) in wanted {
                    tx.exec_drop(
                        insert,
                        (h.scene_id, node, location, false, h.instance_id, h.epoch),
                    )
                    .await?;
                }
            }
            None => {
                for (node, location) in wanted {
                    let there: Option<i64> = tx
                        .exec_first(
                            "SELECT 1 FROM ~.reservations
                             WHERE scene_id = ? AND node_id = ? AND location = ? AND requested",
                            (h.scene_id, node, location),
                        )
                        .await?;
                    if there.is_none() {
                        tx.exec_drop(
                            insert,
                            (h.scene_id, node, location, true, h.instance_id, h.epoch),
                        )
                        .await?;
                    }
                }
            }
        }
        tx.commit().await?;
        Ok(Ok(()))
    }

    async fn release_locations(
        &self,
        scene_id: &str,
        instance_id: &str,
        node_id: Option<&str>,
        locations: &[String],
    ) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        match node_id {
            None => {
                c.exec_drop(
                    "DELETE FROM ~.reservations WHERE scene_id = ? AND instance_id = ?",
                    (scene_id, instance_id),
                )
                .await?
            }
            Some(node) if locations.is_empty() => {
                c.exec_drop(
                    "DELETE FROM ~.reservations
                     WHERE scene_id = ? AND instance_id = ? AND node_id = ? AND requested",
                    (scene_id, instance_id, node),
                )
                .await?
            }
            Some(node) => {
                for location in locations {
                    c.exec_drop(
                        "DELETE FROM ~.reservations
                         WHERE scene_id = ? AND instance_id = ? AND node_id = ? AND requested
                           AND location = ?",
                        (scene_id, instance_id, node, location),
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn locations(&self) -> Result<Vec<LocationRow>, StoreError> {
        let mut c = self.pool.get().await?;
        Ok(c.query(concat!(
            "SELECT r.scene_id, r.node_id, r.location, r.requested, r.instance_id
                 FROM ~.reservations r
                 WHERE EXISTS (SELECT 1 FROM ~.leases l
                     WHERE l.resource LIKE CONCAT('scene/', r.scene_id, '/%')
                       AND l.owner = r.instance_id AND l.epoch = r.epoch AND ",
            live!("l"),
            ") ORDER BY r.scene_id, r.node_id, r.location"
        ))
        .await?
        .into_iter()
        .map(location_row)
        .collect())
    }

    async fn report(
        &self,
        id: &str,
        incarnation: &str,
        kind: &str,
        message: &str,
    ) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        tx.exec_drop(
            "UPDATE ~.issues SET last_time = NOW(6), \"count\" = \"count\" + 1,
                 message = ?, incarnation = ?
             WHERE instance_id = ? AND kind = ? AND resolve_time IS NULL",
            (message, incarnation, id, kind),
        )
        .await?;
        if tx.affected_rows() == 0 {
            tx.exec_drop(
                "INSERT INTO ~.issues (instance_id, incarnation, kind, message) VALUES (?, ?, ?, ?)",
                (id, incarnation, kind, message),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn resolve(&self, id: &str, kind: &str) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            "UPDATE ~.issues SET resolve_time = NOW(6)
             WHERE instance_id = ? AND kind = ? AND resolve_time IS NULL",
            (id, kind),
        )
        .await?;
        Ok(())
    }

    async fn close_issue(&self, issue_id: i64) -> Result<bool, StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            "UPDATE ~.issues SET resolve_time = NOW(6)
             WHERE id = ? AND resolve_time IS NULL",
            (issue_id,),
        )
        .await?;
        Ok(c.affected_rows() == 1)
    }

    async fn issues(&self, open_only: bool, limit: u32) -> Result<Vec<IssueRow>, StoreError> {
        let mut c = self.pool.get().await?;
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            i64,
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
            Option<String>,
        )> = c
            .exec(
                concat!(
                    "SELECT id, instance_id, incarnation, kind, message, ",
                    t!("first_time"),
                    ", ",
                    t!("last_time"),
                    ", \"count\", ",
                    t!("resolve_time"),
                    " FROM ~.issues WHERE NOT ? OR resolve_time IS NULL
                     ORDER BY last_time DESC, id DESC LIMIT ?"
                ),
                (open_only, limit),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, instance_id, incarnation, kind, message, first, last, count, resolved)| {
                    IssueRow {
                        id,
                        instance_id,
                        incarnation,
                        kind,
                        message,
                        first_time: first,
                        last_time: last,
                        count,
                        resolve_time: resolved,
                    }
                },
            )
            .collect())
    }

    // Lease rows are never deleted: their epochs only go up, and the queue
    // stores' fences rely on it (a scene's next owner always has a higher one).
    async fn prune(&self, keep: Duration) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        let keep = micros(keep);
        c.exec_drop(
            "DELETE FROM ~.instances WHERE heartbeat_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND)",
            (keep,),
        )
        .await?;
        c.exec_drop(
            "DELETE FROM ~.issues WHERE resolve_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND)",
            (keep,),
        )
        .await?;
        // With their scenes, under the report's own lock.
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let gone: Vec<String> = tx
            .exec(
                "SELECT instance_id FROM ~.status_reports
                 WHERE report_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND) FOR UPDATE",
                (keep,),
            )
            .await?;
        for id in gone {
            tx.exec_drop("DELETE FROM ~.scene_reports WHERE instance_id = ?", (&id,))
                .await?;
            tx.exec_drop("DELETE FROM ~.status_reports WHERE instance_id = ?", (&id,))
                .await?;
        }
        tx.commit().await?;
        c.exec_drop(
            "DELETE FROM ~.move_abandons WHERE abandon_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND)",
            (keep,),
        )
        .await?;
        Ok(())
    }

    async fn report_status(
        &self,
        id: &str,
        incarnation: &str,
        report: &serde_json::Value,
        scenes: &SceneReports,
    ) -> Result<bool, StoreError> {
        use flwrs_core::mysql::mysql_async::Value;
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let report = report.to_string();
        if scenes.whole {
            tx.exec_drop(
                "INSERT INTO ~.status_reports (instance_id, incarnation, report, report_time)
                 VALUES (?, ?, ?, NOW(6))
                 ON DUPLICATE KEY UPDATE incarnation = VALUES(incarnation),
                     report = VALUES(report), report_time = VALUES(report_time)",
                (id, incarnation, report),
            )
            .await?;
            tx.exec_drop("DELETE FROM ~.scene_reports WHERE instance_id = ?", (id,))
                .await?;
        } else {
            let ours: Option<i64> = tx
                .exec_first(
                    "SELECT 1 FROM ~.status_reports
                     WHERE instance_id = ? AND incarnation = ? FOR UPDATE",
                    (id, incarnation),
                )
                .await?;
            if ours.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            tx.exec_drop(
                "UPDATE ~.status_reports SET report = ?, report_time = NOW(6)
                 WHERE instance_id = ?",
                (report, id),
            )
            .await?;
            for chunk in scenes.remove.chunks(500) {
                let marks = vec!["?"; chunk.len()].join(", ");
                let mut params: Vec<Value> = vec![id.into()];
                params.extend(chunk.iter().map(|s| Value::from(s.as_str())));
                tx.exec_drop(
                    format!(
                        "DELETE FROM ~.scene_reports WHERE instance_id = ? AND scene_id IN ({marks})"
                    ),
                    params,
                )
                .await?;
            }
        }
        for chunk in scenes.set.chunks(500) {
            let rows = vec!["(?, ?, ?)"; chunk.len()].join(", ");
            let params: Vec<Value> = chunk
                .iter()
                .flat_map(|(s, r)| [id.into(), s.as_str().into(), r.to_string().into()])
                .collect();
            tx.exec_drop(
                format!(
                    "INSERT INTO ~.scene_reports (instance_id, scene_id, report) VALUES {rows}
                     ON DUPLICATE KEY UPDATE report = VALUES(report)"
                ),
                params,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn put_loads(&self, loads: &[(String, serde_json::Value)]) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        for chunk in loads.chunks(500) {
            let rows = vec!["(?, ?, NOW(6))"; chunk.len()].join(", ");
            let params: Vec<flwrs_core::mysql::mysql_async::Value> = chunk
                .iter()
                .flat_map(|(id, f)| [id.as_str().into(), f.to_string().into()])
                .collect();
            c.exec_drop(
                format!(
                    "INSERT INTO ~.scene_loads (scene_id, figures, update_time) VALUES {rows}
                     ON DUPLICATE KEY UPDATE figures = VALUES(figures),
                         update_time = VALUES(update_time)"
                ),
                params,
            )
            .await?;
        }
        Ok(())
    }

    async fn abandon_move(
        &self,
        scene_id: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
    ) -> Result<bool, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let lease = scene_leases(scene_id);
        let held: Option<i64> = tx
            .exec_first(
                concat!(
                    "SELECT 1 FROM ~.leases
                     WHERE resource LIKE ? ESCAPE '!' AND owner = ? AND owner_incarnation = ?
                       AND epoch = ? AND ",
                    live!("leases"),
                    " LOCK IN SHARE MODE"
                ),
                (super::like_prefix(&lease), id, incarnation, epoch),
            )
            .await?;
        if held.is_none() {
            return Ok(false);
        }
        tx.exec_drop(
            "INSERT INTO ~.move_abandons (scene_id, instance_id, epoch, abandon_time)
             VALUES (?, ?, ?, NOW(6))
             ON DUPLICATE KEY UPDATE instance_id = VALUES(instance_id),
                 epoch = VALUES(epoch), abandon_time = VALUES(abandon_time)",
            (scene_id, id, epoch),
        )
        .await?;
        bump(&mut tx, &[("order", Some(scene_id))]).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn move_abandons(&self) -> Result<Vec<AbandonRow>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, String, i64, i64)> = c
            .query(concat!(
                "SELECT scene_id, instance_id, epoch, ",
                age!("abandon_time"),
                " FROM ~.move_abandons ORDER BY scene_id"
            ))
            .await?;
        Ok(rows
            .into_iter()
            .map(|(scene_id, instance_id, epoch, age_ms)| AbandonRow {
                scene_id,
                instance_id,
                epoch,
                age_ms,
            })
            .collect())
    }

    async fn clear_abandons(&self, scene_ids: &[String]) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        for id in scene_ids {
            c.exec_drop("DELETE FROM ~.move_abandons WHERE scene_id = ?", (id,))
                .await?;
        }
        Ok(())
    }

    async fn put_rebalance(&self, state: &serde_json::Value) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            "INSERT INTO ~.rebalance_state (id, state, update_time) VALUES (1, ?, NOW(6))
             ON DUPLICATE KEY UPDATE state = VALUES(state), update_time = VALUES(update_time)",
            (state.to_string(),),
        )
        .await?;
        Ok(())
    }

    async fn rebalance_state(&self) -> Result<Option<(serde_json::Value, i64)>, StoreError> {
        let mut c = self.pool.get().await?;
        let row: Option<(String, i64)> = c
            .query_first(concat!(
                "SELECT state, ",
                age!("update_time"),
                " FROM ~.rebalance_state WHERE id = 1"
            ))
            .await?;
        Ok(row.map(|(s, age)| (serde_json::from_str(&s).unwrap_or_default(), age)))
    }

    async fn order_move(&self, order: &MoveOrder, pin: Pinning) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        let target = order.target.to_string();
        tx.exec_drop(
            "INSERT INTO ~.move_orders (scene_id, order_id, target, order_time)
             VALUES (?, ?, ?, NOW(6))
             ON DUPLICATE KEY UPDATE order_id = VALUES(order_id),
                 target = VALUES(target), order_time = VALUES(order_time)",
            (&order.scene_id, &order.order_id, &target),
        )
        .await?;
        if pin != Pinning::None {
            let hold = pin == Pinning::Held;
            tx.exec_drop(
                "INSERT INTO ~.scene_pins (scene_id, target, hold, pin_time) VALUES (?, ?, ?, NOW(6))
                 ON DUPLICATE KEY UPDATE target = VALUES(target), hold = VALUES(hold),
                     pin_time = VALUES(pin_time)",
                (&order.scene_id, &target, hold),
            )
            .await?;
        } else {
            tx.exec_drop(
                "DELETE FROM ~.scene_pins WHERE scene_id = ?",
                (&order.scene_id,),
            )
            .await?;
        }
        let version = bump(&mut tx, &[("order", Some(order.scene_id.as_str()))]).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn move_orders(&self) -> Result<Vec<MoveOrder>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, String, String)> = c
            .query("SELECT order_id, scene_id, target FROM ~.move_orders ORDER BY scene_id")
            .await?;
        Ok(rows
            .into_iter()
            .map(|(order_id, scene_id, target)| MoveOrder {
                order_id,
                scene_id,
                target: json(&target),
            })
            .collect())
    }

    async fn clear_orders(&self, order_ids: &[String]) -> Result<(), StoreError> {
        if order_ids.is_empty() {
            return Ok(());
        }
        let mut c = self.pool.get().await?;
        for id in order_ids {
            c.exec_drop("DELETE FROM ~.move_orders WHERE order_id = ?", (id,))
                .await?;
        }
        Ok(())
    }

    async fn pins(&self) -> Result<Vec<PinRow>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, String, bool)> = c
            .query("SELECT scene_id, target, hold FROM ~.scene_pins ORDER BY scene_id")
            .await?;
        Ok(rows
            .into_iter()
            .map(|(scene_id, target, hold)| PinRow {
                scene_id,
                target: json(&target),
                hold,
            })
            .collect())
    }

    async fn set_taints(
        &self,
        instance_id: &str,
        taints: Option<&serde_json::Value>,
    ) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        match taints {
            Some(t) => {
                tx.exec_drop(
                    "INSERT INTO ~.instance_taints (instance_id, taints, update_time)
                     VALUES (?, ?, NOW(6))
                     ON DUPLICATE KEY UPDATE taints = VALUES(taints),
                         update_time = VALUES(update_time)",
                    (instance_id, t.to_string()),
                )
                .await?;
            }
            None => {
                tx.exec_drop(
                    "DELETE FROM ~.instance_taints WHERE instance_id = ?",
                    (instance_id,),
                )
                .await?;
            }
        }
        let version = bump(&mut tx, &[("member", Some(instance_id))]).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn taints(&self) -> Result<Vec<TaintRow>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, String)> = c
            .query("SELECT instance_id, taints FROM ~.instance_taints ORDER BY instance_id")
            .await?;
        Ok(rows
            .into_iter()
            .map(|(instance_id, taints)| TaintRow {
                instance_id,
                taints: json(&taints),
            })
            .collect())
    }

    async fn unpin(&self, scene_id: &str) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        tx.exec_drop("DELETE FROM ~.scene_pins WHERE scene_id = ?", (scene_id,))
            .await?;
        if tx.affected_rows() == 0 {
            return Ok(None);
        }
        let version = bump(&mut tx, &[("order", Some(scene_id))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn prune_pins(
        &self,
        keep: &std::collections::HashSet<String>,
        age: Duration,
    ) -> Result<u64, StoreError> {
        let mut c = self.pool.get().await?;
        let old: Vec<String> = c
            .exec(
                "SELECT scene_id FROM ~.scene_pins
                 WHERE pin_time <= DATE_SUB(NOW(6), INTERVAL ? MICROSECOND)",
                (age.as_micros() as i64,),
            )
            .await?;
        let mut gone = 0;
        for id in old.iter().filter(|id| !keep.contains(*id)) {
            c.exec_drop("DELETE FROM ~.scene_pins WHERE scene_id = ?", (id,))
                .await?;
            gone += c.affected_rows();
        }
        Ok(gone)
    }

    async fn order_rebalance(&self, order_id: &str) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = flwrs_core::mysql::begin(&mut c).await?;
        tx.exec_drop(
            "INSERT INTO ~.rebalance_orders (id, order_id, order_time) VALUES (1, ?, NOW(6))
             ON DUPLICATE KEY UPDATE order_id = VALUES(order_id), order_time = VALUES(order_time)",
            (order_id,),
        )
        .await?;
        let version = bump(&mut tx, &[("order", None)]).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn rebalance_order(&self) -> Result<Option<String>, StoreError> {
        let mut c = self.pool.get().await?;
        Ok(
            c.query_first("SELECT order_id FROM ~.rebalance_orders WHERE id = 1")
                .await?,
        )
    }

    async fn clear_rebalance_order(&self, order_id: &str) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            "DELETE FROM ~.rebalance_orders WHERE order_id = ?",
            (order_id,),
        )
        .await?;
        Ok(())
    }

    async fn scene_loads(&self) -> Result<Vec<SceneLoadRow>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, String, i64)> = c
            .query(concat!(
                "SELECT scene_id, figures, ",
                age!("update_time"),
                " FROM ~.scene_loads ORDER BY scene_id"
            ))
            .await?;
        Ok(rows
            .into_iter()
            .map(|(scene_id, figures, age_ms)| SceneLoadRow {
                scene_id,
                figures: serde_json::from_str(&figures).unwrap_or_default(),
                age_ms,
            })
            .collect())
    }

    async fn prune_loads(&self, age: Duration) -> Result<u64, StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            "DELETE FROM ~.scene_loads WHERE update_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND)",
            (age.as_micros() as i64,),
        )
        .await?;
        Ok(c.affected_rows())
    }

    async fn status_reports(&self) -> Result<Vec<StatusReport>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<super::ReportRow> = c
            .query(concat!(
                "SELECT instance_id, '' AS scene_id, incarnation, report, ",
                age!("report_time"),
                // Sessions run in UTC, and so do the columns.
                ", TIMESTAMPDIFF(MICROSECOND, '1970-01-01', report_time) DIV 1000
                 FROM ~.status_reports
                 UNION ALL
                 SELECT instance_id, scene_id, NULL, report, NULL, NULL FROM ~.scene_reports"
            ))
            .await?;
        Ok(assemble_reports(rows))
    }
}

fn location_row(
    (scene_id, node_id, location, requested, instance_id): (String, String, String, bool, String),
) -> LocationRow {
    LocationRow {
        scene_id,
        node_id,
        location,
        requested,
        instance_id,
    }
}
