//! The backbone on MySQL / MariaDB (`[db.cluster]` in a MySQL store).
//! Sessions run in UTC with `ANSI_QUOTES` (`flwrs_core::mysql`).

use super::{Assignment, Backbone, Grant, Holder, IssueRow, Joined, Member, MemberRow, json, ms};
use async_trait::async_trait;
use flwrs_core::mysql::Pool;
use flwrs_core::mysql::mysql_async::prelude::Queryable;
use flwrs_core::mysql::mysql_async::{Transaction, TxOpts};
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

fn micros(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

async fn bump(tx: &mut Transaction<'_>) -> Result<i64, StoreError> {
    tx.query_drop("UPDATE changes SET version = version + 1 WHERE id = 1")
        .await?;
    let version: Option<i64> = tx
        .query_first("SELECT version FROM changes WHERE id = 1")
        .await?;
    version.ok_or_else(|| StoreError::other("the changes row is missing"))
}

#[async_trait]
impl Backbone for MysqlBackbone {
    async fn join(&self, m: &Member, ttl: Duration) -> Result<Joined, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = c.start_transaction(TxOpts::default()).await?;
        // A row to lock, so two newcomers with the same id take turns.
        tx.exec_drop(
            "INSERT INTO instances (id, incarnation, \"state\", addresses, labels, capabilities, heartbeat_time)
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
                    " FROM instances WHERE id = ? FOR UPDATE"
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
            "UPDATE instances SET incarnation = ?, \"state\" = 'active', addresses = ?,
                 labels = ?, capabilities = ?, join_time = NOW(6), heartbeat_time = NOW(6)
             WHERE id = ?",
            (
                &m.incarnation,
                m.addresses.to_string(),
                m.labels.to_string(),
                m.capabilities.to_string(),
                &m.id,
            ),
        )
        .await?;
        let version = bump(&mut tx).await?;
        tx.commit().await?;
        Ok(Joined::Joined { version })
    }

    async fn heartbeat(&self, id: &str, incarnation: &str) -> Result<bool, StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            "UPDATE instances SET heartbeat_time = NOW(6)
             WHERE id = ? AND incarnation = ? AND \"state\" <> 'left'",
            (id, incarnation),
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
        let mut tx = c.start_transaction(TxOpts::default()).await?;
        // Matched rows, not changed ones: the same capabilities again still
        // count as this incarnation's row.
        let rows: Option<String> = tx
            .exec_first(
                "SELECT incarnation FROM instances
                 WHERE id = ? AND incarnation = ? AND \"state\" <> 'left' FOR UPDATE",
                (id, incarnation),
            )
            .await?;
        if rows.is_none() {
            return Ok(None);
        }
        tx.exec_drop(
            "UPDATE instances SET capabilities = ? WHERE id = ? AND incarnation = ?",
            (capabilities.to_string(), id, incarnation),
        )
        .await?;
        let version = bump(&mut tx).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn leave(&self, id: &str, incarnation: &str) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = c.start_transaction(TxOpts::default()).await?;
        tx.exec_drop(
            "UPDATE instances SET \"state\" = 'left' WHERE id = ? AND incarnation = ?",
            (id, incarnation),
        )
        .await?;
        tx.exec_drop(
            "UPDATE leases SET owner = NULL, owner_incarnation = NULL, expire_time = NOW(6)
             WHERE owner = ? AND owner_incarnation = ?",
            (id, incarnation),
        )
        .await?;
        let version = bump(&mut tx).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn members(&self, ttl: Duration) -> Result<Vec<MemberRow>, StoreError> {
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
            .query(concat!(
                "SELECT id, incarnation, \"state\", addresses, labels, capabilities, ",
                t!("join_time"),
                ", ",
                t!("heartbeat_time"),
                ", ",
                age!("heartbeat_time"),
                " FROM instances WHERE incarnation <> '' ORDER BY id"
            ))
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

    async fn version(&self) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let version: Option<i64> = c
            .query_first("SELECT version FROM changes WHERE id = 1")
            .await?;
        version.ok_or_else(|| StoreError::other("the changes row is missing"))
    }

    async fn feed(&self) -> Result<std::collections::BTreeMap<String, i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, i64)> = c.query("SELECT topic, version FROM feed").await?;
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
        let mut tx = c.start_transaction(TxOpts::default()).await?;
        let member: Option<i64> = tx
            .exec_first(
                "SELECT 1 FROM instances
                 WHERE id = ? AND incarnation = ? AND \"state\" <> 'left' LOCK IN SHARE MODE",
                (id, incarnation),
            )
            .await?;
        if member.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.exec_drop(
            "INSERT INTO leases (resource) VALUES (?) ON DUPLICATE KEY UPDATE resource = resource",
            (resource,),
        )
        .await?;
        let row: Option<(Option<String>, Option<String>, i64, i64)> = tx
            .exec_first(
                "SELECT owner, owner_incarnation, epoch, expire_time > NOW(6)
                 FROM leases WHERE resource = ? FOR UPDATE",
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
        let grant = if live && mine {
            tx.exec_drop(
                format!("UPDATE leases SET expire_time = {LATER} WHERE resource = ?"),
                (micros(ttl), resource),
            )
            .await?;
            Grant {
                epoch,
                version: None,
            }
        } else {
            tx.exec_drop(
                format!(
                    "UPDATE leases SET owner = ?, owner_incarnation = ?, epoch = epoch + 1,
                         acquire_time = NOW(6), expire_time = {LATER}
                     WHERE resource = ?"
                ),
                (id, incarnation, micros(ttl), resource),
            )
            .await?;
            Grant {
                epoch: epoch + 1,
                version: Some(bump(&mut tx).await?),
            }
        };
        tx.commit().await?;
        Ok(Some(grant))
    }

    async fn renew(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
        ttl: Duration,
    ) -> Result<bool, StoreError> {
        let mut c = self.pool.get().await?;
        c.exec_drop(
            format!(
                "UPDATE leases SET expire_time = {LATER}
                 WHERE resource = ? AND owner = ? AND owner_incarnation = ?
                   AND epoch = ? AND expire_time > NOW(6)
                   AND EXISTS (SELECT 1 FROM instances i WHERE i.id = ?
                               AND i.incarnation = ? AND i.\"state\" <> 'left')"
            ),
            (
                micros(ttl),
                resource,
                id,
                incarnation,
                epoch,
                id,
                incarnation,
            ),
        )
        .await?;
        Ok(c.affected_rows() == 1)
    }

    async fn release(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
    ) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = c.start_transaction(TxOpts::default()).await?;
        tx.exec_drop(
            "UPDATE leases SET owner = NULL, owner_incarnation = NULL, expire_time = NOW(6)
             WHERE resource = ? AND owner = ? AND owner_incarnation = ? AND epoch = ?
               AND expire_time > NOW(6)",
            (resource, id, incarnation, epoch),
        )
        .await?;
        if tx.affected_rows() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
        let version = bump(&mut tx).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn holder(&self, resource: &str) -> Result<Option<Holder>, StoreError> {
        let mut c = self.pool.get().await?;
        let row: Option<(String, String, i64, i64)> = c
            .exec_first(
                "SELECT owner, owner_incarnation, epoch,
                        TIMESTAMPDIFF(MICROSECOND, NOW(6), expire_time) DIV 1000
                 FROM leases WHERE resource = ? AND owner IS NOT NULL AND expire_time > NOW(6)",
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

    async fn holders(&self, prefix: &str) -> Result<Vec<(String, Holder)>, StoreError> {
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, String, String, i64, i64)> = c
            .exec(
                "SELECT resource, owner, owner_incarnation, epoch,
                        TIMESTAMPDIFF(MICROSECOND, NOW(6), expire_time) DIV 1000
                 FROM leases
                 WHERE LEFT(resource, CHAR_LENGTH(?)) = ? AND owner IS NOT NULL
                   AND expire_time > NOW(6)
                 ORDER BY resource",
                (prefix, prefix),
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
        let mut c = self.pool.get().await?;
        let rows: Vec<(String, Option<String>, Option<String>, String)> = c
            .query(concat!(
                "SELECT scene_id, instance_id, problem, ",
                t!("assign_time"),
                " FROM assignments ORDER BY scene_id"
            ))
            .await?;
        Ok(rows
            .into_iter()
            .map(|(scene_id, instance_id, problem, time)| Assignment {
                scene_id,
                instance_id,
                problem,
                assign_time: Some(time),
            })
            .collect())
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
        let mut c = self.pool.get().await?;
        let mut tx = c.start_transaction(TxOpts::default()).await?;
        // Held while this commits: a takeover waits for it.
        let held: Option<i64> = tx
            .exec_first(
                "SELECT 1 FROM leases
                 WHERE resource = ? AND owner = ? AND owner_incarnation = ? AND epoch = ?
                   AND expire_time > NOW(6)
                 LOCK IN SHARE MODE",
                (lease, id, incarnation, epoch),
            )
            .await?;
        if held.is_none() {
            return Ok(None);
        }
        for a in set {
            tx.exec_drop(
                "INSERT INTO assignments (scene_id, instance_id, problem, assign_time)
                 VALUES (?, ?, ?, NOW(6))
                 ON DUPLICATE KEY UPDATE
                     assign_time = IF(instance_id <=> VALUES(instance_id), assign_time, NOW(6)),
                     instance_id = VALUES(instance_id),
                     problem = VALUES(problem)",
                (&a.scene_id, &a.instance_id, &a.problem),
            )
            .await?;
        }
        for scene in remove {
            tx.exec_drop("DELETE FROM assignments WHERE scene_id = ?", (scene,))
                .await?;
        }
        let version = bump(&mut tx).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn report(
        &self,
        id: &str,
        incarnation: &str,
        kind: &str,
        message: &str,
    ) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        let mut tx = c.start_transaction(TxOpts::default()).await?;
        tx.exec_drop(
            "UPDATE issues SET last_time = NOW(6), \"count\" = \"count\" + 1,
                 message = ?, incarnation = ?
             WHERE instance_id = ? AND kind = ? AND resolve_time IS NULL",
            (message, incarnation, id, kind),
        )
        .await?;
        if tx.affected_rows() == 0 {
            tx.exec_drop(
                "INSERT INTO issues (instance_id, incarnation, kind, message) VALUES (?, ?, ?, ?)",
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
            "UPDATE issues SET resolve_time = NOW(6)
             WHERE instance_id = ? AND kind = ? AND resolve_time IS NULL",
            (id, kind),
        )
        .await?;
        Ok(())
    }

    async fn issues(&self, open_only: bool, limit: u32) -> Result<Vec<IssueRow>, StoreError> {
        let mut c = self.pool.get().await?;
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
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
                    "SELECT instance_id, incarnation, kind, message, ",
                    t!("first_time"),
                    ", ",
                    t!("last_time"),
                    ", \"count\", ",
                    t!("resolve_time"),
                    " FROM issues WHERE NOT ? OR resolve_time IS NULL
                     ORDER BY last_time DESC, id DESC LIMIT ?"
                ),
                (open_only, limit),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(
                |(instance_id, incarnation, kind, message, first, last, count, resolved)| {
                    IssueRow {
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

    async fn prune(&self, keep: Duration) -> Result<(), StoreError> {
        let mut c = self.pool.get().await?;
        let keep = micros(keep);
        c.exec_drop(
            "DELETE FROM instances WHERE heartbeat_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND)",
            (keep,),
        )
        .await?;
        c.exec_drop(
            "DELETE FROM issues WHERE resolve_time < DATE_SUB(NOW(6), INTERVAL ? MICROSECOND)",
            (keep,),
        )
        .await?;
        Ok(())
    }
}
