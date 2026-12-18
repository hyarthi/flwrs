//! The backbone on Postgres (`[db.cluster]` in a Postgres store).

use super::{
    Assignment, Backbone, Grant, Holder, IssueRow, Joined, LocationClash, LocationHolder,
    LocationRow, Member, MemberRow, StatusReport, clashes, json, ms, not_holder,
};
use async_trait::async_trait;
use flwrs_core::postgres::deadpool_postgres::GenericClient;
use flwrs_core::postgres::deadpool_postgres::Pool;
use flwrs_core::store::StoreError;
use std::time::Duration;

pub(crate) struct PostgresBackbone {
    pool: Pool,
}

impl PostgresBackbone {
    pub(crate) fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// A time column as RFC 3339 text in UTC.
macro_rules! t {
    ($col:literal) => {
        concat!(
            "to_char(",
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')"
        )
    };
}

/// `now()` plus `$n` milliseconds (a float8 parameter).
macro_rules! later {
    ($n:literal) => {
        concat!("now() + $", $n, "::float8 * interval '1 millisecond'")
    };
}

/// Milliseconds since a time column, on the database's clock.
macro_rules! age {
    ($col:literal) => {
        concat!("(extract(epoch from (now() - ", $col, ")) * 1000)::bigint")
    };
}

async fn bump(c: &impl GenericClient) -> Result<i64, StoreError> {
    let row = c
        .query_one(
            "UPDATE changes SET version = version + 1 WHERE id = 1 RETURNING version",
            &[],
        )
        .await?;
    Ok(row.get(0))
}

#[async_trait]
impl Backbone for PostgresBackbone {
    async fn join(&self, m: &Member, ttl: Duration) -> Result<Joined, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        // A row to lock, so two newcomers with the same id take turns.
        tx.execute(
            "INSERT INTO instances (id, incarnation, \"state\", heartbeat_time)
             VALUES ($1, '', 'left', 'epoch') ON CONFLICT (id) DO NOTHING",
            &[&m.id],
        )
        .await?;
        let row = tx
            .query_one(
                concat!(
                    "SELECT incarnation, \"state\", ",
                    age!("heartbeat_time"),
                    " FROM instances WHERE id = $1 FOR UPDATE"
                ),
                &[&m.id],
            )
            .await?;
        let (incarnation, state, age): (String, String, i64) = (row.get(0), row.get(1), row.get(2));
        if incarnation != m.incarnation && state != "left" && (age as f64) < ms(ttl) {
            return Ok(Joined::Held {
                incarnation,
                heartbeat_age: Duration::from_millis(age.max(0) as u64),
            });
        }
        tx.execute(
            "UPDATE instances SET incarnation = $2, \"state\" = 'active', addresses = $3,
                 labels = $4, capabilities = $5, join_time = now(), heartbeat_time = now()
             WHERE id = $1",
            &[
                &m.id,
                &m.incarnation,
                &m.addresses.to_string(),
                &m.labels.to_string(),
                &m.capabilities.to_string(),
            ],
        )
        .await?;
        let version = bump(&tx).await?;
        tx.commit().await?;
        Ok(Joined::Joined { version })
    }

    async fn heartbeat(&self, id: &str, incarnation: &str) -> Result<bool, StoreError> {
        let c = self.pool.get().await?;
        let n = c
            .execute(
                "UPDATE instances SET heartbeat_time = now()
                 WHERE id = $1 AND incarnation = $2 AND \"state\" <> 'left'",
                &[&id, &incarnation],
            )
            .await?;
        Ok(n == 1)
    }

    async fn set_capabilities(
        &self,
        id: &str,
        incarnation: &str,
        capabilities: &serde_json::Value,
    ) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let n = tx
            .execute(
                "UPDATE instances SET capabilities = $3
                 WHERE id = $1 AND incarnation = $2 AND \"state\" <> 'left'",
                &[&id, &incarnation, &capabilities.to_string()],
            )
            .await?;
        if n != 1 {
            return Ok(None);
        }
        let version = bump(&tx).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn set_draining(&self, id: &str, draining: bool) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let state = if draining { "draining" } else { "active" };
        let n = tx
            .execute(
                "UPDATE instances SET \"state\" = $2
                 WHERE id = $1 AND \"state\" IN ('active', 'draining')",
                &[&id, &state],
            )
            .await?;
        if n != 1 {
            return Ok(None);
        }
        let version = bump(&tx).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn leave(&self, id: &str, incarnation: &str) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        tx.execute(
            "UPDATE instances SET \"state\" = 'left' WHERE id = $1 AND incarnation = $2",
            &[&id, &incarnation],
        )
        .await?;
        tx.execute(
            "UPDATE leases SET owner = NULL, owner_incarnation = NULL, expire_time = now()
             WHERE owner = $1 AND owner_incarnation = $2",
            &[&id, &incarnation],
        )
        .await?;
        tx.execute(
            "DELETE FROM status_reports WHERE instance_id = $1 AND incarnation = $2",
            &[&id, &incarnation],
        )
        .await?;
        let version = bump(&tx).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn members(&self, ttl: Duration) -> Result<Vec<MemberRow>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                concat!(
                    "SELECT id, incarnation, \"state\", addresses, labels, capabilities, ",
                    t!("join_time"),
                    ", ",
                    t!("heartbeat_time"),
                    ", ",
                    age!("heartbeat_time"),
                    " FROM instances WHERE incarnation <> '' ORDER BY id"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let state: String = r.get(2);
                let age: i64 = r.get(8);
                MemberRow {
                    id: r.get(0),
                    incarnation: r.get(1),
                    alive: state != "left" && (age as f64) < ms(ttl),
                    state,
                    addresses: json(r.get(3)),
                    labels: json(r.get(4)),
                    capabilities: json(r.get(5)),
                    join_time: r.get(6),
                    heartbeat_time: r.get(7),
                    heartbeat_age_ms: age,
                }
            })
            .collect())
    }

    async fn version(&self) -> Result<i64, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_one("SELECT version FROM changes WHERE id = 1", &[])
            .await?;
        Ok(row.get(0))
    }

    async fn feed(&self) -> Result<std::collections::BTreeMap<String, i64>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c.query("SELECT topic, version FROM feed", &[]).await?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    async fn acquire(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<Option<Grant>, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let member = tx
            .query_opt(
                "SELECT 1 FROM instances
                 WHERE id = $1 AND incarnation = $2 AND \"state\" <> 'left' FOR SHARE",
                &[&id, &incarnation],
            )
            .await?;
        if member.is_none() {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO leases (resource) VALUES ($1) ON CONFLICT (resource) DO NOTHING",
            &[&resource],
        )
        .await?;
        let row = tx
            .query_one(
                "SELECT owner, owner_incarnation, epoch, expire_time > now()
                 FROM leases WHERE resource = $1 FOR UPDATE",
                &[&resource],
            )
            .await?;
        let (owner, owner_inc, epoch, live): (Option<String>, Option<String>, i64, bool) =
            (row.get(0), row.get(1), row.get(2), row.get(3));
        let mine = owner.as_deref() == Some(id) && owner_inc.as_deref() == Some(incarnation);
        if live && owner.is_some() && !mine {
            return Ok(None);
        }
        let ttl = ms(ttl);
        let grant = if live && mine {
            tx.execute(
                concat!(
                    "UPDATE leases SET expire_time = ",
                    later!("2"),
                    " WHERE resource = $1"
                ),
                &[&resource, &ttl],
            )
            .await?;
            Grant {
                epoch,
                version: None,
            }
        } else {
            tx.execute(
                concat!(
                    "UPDATE leases SET owner = $2, owner_incarnation = $3, epoch = epoch + 1,
                         acquire_time = now(), expire_time = ",
                    later!("4"),
                    " WHERE resource = $1"
                ),
                &[&resource, &id, &incarnation, &ttl],
            )
            .await?;
            Grant {
                epoch: epoch + 1,
                version: Some(bump(&tx).await?),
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
        let c = self.pool.get().await?;
        let n = c
            .execute(
                concat!(
                    "UPDATE leases SET expire_time = ",
                    later!("5"),
                    " WHERE resource = $1 AND owner = $2 AND owner_incarnation = $3
                       AND epoch = $4 AND expire_time > now()
                       AND EXISTS (SELECT 1 FROM instances i WHERE i.id = $2
                                   AND i.incarnation = $3 AND i.\"state\" <> 'left')"
                ),
                &[&resource, &id, &incarnation, &epoch, &ms(ttl)],
            )
            .await?;
        Ok(n == 1)
    }

    async fn release(
        &self,
        resource: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
    ) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let n = tx
            .execute(
                "UPDATE leases SET owner = NULL, owner_incarnation = NULL, expire_time = now()
                 WHERE resource = $1 AND owner = $2 AND owner_incarnation = $3 AND epoch = $4
                   AND expire_time > now()",
                &[&resource, &id, &incarnation, &epoch],
            )
            .await?;
        if n == 0 {
            return Ok(None);
        }
        let version = bump(&tx).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn holder(&self, resource: &str) -> Result<Option<Holder>, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_opt(
                "SELECT owner, owner_incarnation, epoch,
                        (extract(epoch from (expire_time - now())) * 1000)::bigint
                 FROM leases WHERE resource = $1 AND owner IS NOT NULL AND expire_time > now()",
                &[&resource],
            )
            .await?;
        Ok(row.map(|r| Holder {
            owner: r.get(0),
            incarnation: r.get(1),
            epoch: r.get(2),
            expire_in_ms: r.get(3),
        }))
    }

    async fn last_epoch(&self, resource: &str) -> Result<Option<i64>, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_opt("SELECT epoch FROM leases WHERE resource = $1", &[&resource])
            .await?;
        Ok(row.map(|r| r.get(0)))
    }

    async fn prune_leases(
        &self,
        prefix: &str,
        keep: &std::collections::HashSet<String>,
        age: Duration,
    ) -> Result<u64, StoreError> {
        let c = self.pool.get().await?;
        let age = ms(age);
        let stale: Vec<String> = c
            .query(
                "SELECT resource FROM leases WHERE starts_with(resource, $1) \
                 AND expire_time < now() - $2::float8 * interval '1 millisecond'",
                &[&prefix, &age],
            )
            .await?
            .iter()
            .map(|r| r.get(0))
            .filter(|r: &String| !keep.contains(r))
            .collect();
        if stale.is_empty() {
            return Ok(0);
        }
        Ok(c.execute(
            "DELETE FROM leases WHERE resource = ANY($1) \
             AND expire_time < now() - $2::float8 * interval '1 millisecond'",
            &[&stale, &age],
        )
        .await?)
    }

    async fn holders(&self, prefix: &str) -> Result<Vec<(String, Holder)>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                "SELECT resource, owner, owner_incarnation, epoch,
                        (extract(epoch from (expire_time - now())) * 1000)::bigint
                 FROM leases
                 WHERE starts_with(resource, $1) AND owner IS NOT NULL AND expire_time > now()
                 ORDER BY resource",
                &[&prefix],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get(0),
                    Holder {
                        owner: r.get(1),
                        incarnation: r.get(2),
                        epoch: r.get(3),
                        expire_in_ms: r.get(4),
                    },
                )
            })
            .collect())
    }

    async fn assignments(&self) -> Result<Vec<Assignment>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                concat!(
                    "SELECT scene_id, instance_id, problem, ",
                    t!("assign_time"),
                    " FROM assignments ORDER BY scene_id"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| Assignment {
                scene_id: r.get(0),
                instance_id: r.get(1),
                problem: r.get(2),
                assign_time: Some(r.get(3)),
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
        let tx = c.transaction().await?;
        // Held while this commits: a takeover waits for it.
        let held = tx
            .query_opt(
                "SELECT 1 FROM leases
                 WHERE resource = $1 AND owner = $2 AND owner_incarnation = $3 AND epoch = $4
                   AND expire_time > now()
                 FOR SHARE",
                &[&lease, &id, &incarnation, &epoch],
            )
            .await?;
        if held.is_none() {
            return Ok(None);
        }
        for a in set {
            tx.execute(
                "INSERT INTO assignments (scene_id, instance_id, problem) VALUES ($1, $2, $3)
                 ON CONFLICT (scene_id) DO UPDATE SET
                     instance_id = EXCLUDED.instance_id,
                     problem = EXCLUDED.problem,
                     assign_time = CASE
                         WHEN assignments.instance_id IS NOT DISTINCT FROM EXCLUDED.instance_id
                         THEN assignments.assign_time ELSE now() END",
                &[&a.scene_id, &a.instance_id, &a.problem],
            )
            .await?;
        }
        for scene in remove {
            tx.execute("DELETE FROM assignments WHERE scene_id = $1", &[scene])
                .await?;
        }
        let version = bump(&tx).await?;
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
        let tx = c.transaction().await?;
        // The scene's lease first (as a takeover takes it), then the lock.
        let lease = format!("scene/{}", h.scene_id);
        let held = tx
            .query_opt(
                "SELECT 1 FROM leases
                 WHERE resource = $1 AND owner = $2 AND owner_incarnation = $3 AND epoch = $4
                   AND expire_time > now()
                 FOR SHARE",
                &[&lease, &h.instance_id, &h.incarnation, &h.epoch],
            )
            .await?;
        if held.is_none() {
            return Err(not_holder(h));
        }
        tx.query_one(
            "SELECT id FROM reservations_lock WHERE id = 1 FOR UPDATE",
            &[],
        )
        .await?;
        tx.execute(
            &*format!("DELETE FROM reservations r WHERE NOT EXISTS ({LIVE})"),
            &[],
        )
        .await?;
        let others: Vec<LocationRow> = tx
            .query(
                "SELECT scene_id, node_id, location, requested, instance_id
                 FROM reservations WHERE scene_id <> $1",
                &[&h.scene_id],
            )
            .await?
            .iter()
            .map(location_row)
            .collect();
        let clashes = clashes(wanted, &others);
        if !clashes.is_empty() {
            return Ok(Err(clashes));
        }
        let insert = "INSERT INTO reservations
                (scene_id, node_id, location, requested, instance_id, epoch)
             VALUES ($1, $2, $3, $4, $5, $6)";
        match declare {
            Some(kept) => {
                tx.execute(
                    "DELETE FROM reservations
                     WHERE scene_id = $1 AND (NOT requested OR NOT (node_id = ANY($2)))",
                    &[&h.scene_id, &kept],
                )
                .await?;
                for (node, location) in wanted {
                    tx.execute(
                        insert,
                        &[
                            &h.scene_id,
                            node,
                            location,
                            &false,
                            &h.instance_id,
                            &h.epoch,
                        ],
                    )
                    .await?;
                }
            }
            None => {
                for (node, location) in wanted {
                    let there = tx
                        .query_opt(
                            "SELECT 1 FROM reservations
                             WHERE scene_id = $1 AND node_id = $2 AND location = $3 AND requested",
                            &[&h.scene_id, node, location],
                        )
                        .await?;
                    if there.is_none() {
                        tx.execute(
                            insert,
                            &[&h.scene_id, node, location, &true, &h.instance_id, &h.epoch],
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
        let c = self.pool.get().await?;
        match node_id {
            None => {
                c.execute(
                    "DELETE FROM reservations WHERE scene_id = $1 AND instance_id = $2",
                    &[&scene_id, &instance_id],
                )
                .await?;
            }
            Some(node) => {
                c.execute(
                    "DELETE FROM reservations
                     WHERE scene_id = $1 AND instance_id = $2 AND node_id = $3 AND requested
                       AND (cardinality($4::text[]) = 0 OR location = ANY($4))",
                    &[&scene_id, &instance_id, &node, &locations],
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn locations(&self) -> Result<Vec<LocationRow>, StoreError> {
        let c = self.pool.get().await?;
        Ok(c.query(
            &*format!(
                "SELECT scene_id, node_id, location, requested, instance_id
                     FROM reservations r WHERE EXISTS ({LIVE})
                     ORDER BY scene_id, node_id, location"
            ),
            &[],
        )
        .await?
        .iter()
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
        let tx = c.transaction().await?;
        let n = tx
            .execute(
                "UPDATE issues SET last_time = now(), \"count\" = \"count\" + 1,
                     message = $4, incarnation = $2
                 WHERE instance_id = $1 AND kind = $3 AND resolve_time IS NULL",
                &[&id, &incarnation, &kind, &message],
            )
            .await?;
        if n == 0 {
            tx.execute(
                "INSERT INTO issues (instance_id, incarnation, kind, message)
                 VALUES ($1, $2, $3, $4)",
                &[&id, &incarnation, &kind, &message],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn resolve(&self, id: &str, kind: &str) -> Result<(), StoreError> {
        let c = self.pool.get().await?;
        c.execute(
            "UPDATE issues SET resolve_time = now()
             WHERE instance_id = $1 AND kind = $2 AND resolve_time IS NULL",
            &[&id, &kind],
        )
        .await?;
        Ok(())
    }

    async fn close_issue(&self, issue_id: i64) -> Result<bool, StoreError> {
        let c = self.pool.get().await?;
        let n = c
            .execute(
                "UPDATE issues SET resolve_time = now()
                 WHERE id = $1 AND resolve_time IS NULL",
                &[&issue_id],
            )
            .await?;
        Ok(n == 1)
    }

    async fn issues(&self, open_only: bool, limit: u32) -> Result<Vec<IssueRow>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                concat!(
                    "SELECT id, instance_id, incarnation, kind, message, ",
                    t!("first_time"),
                    ", ",
                    t!("last_time"),
                    ", \"count\", CASE WHEN resolve_time IS NULL THEN NULL ELSE ",
                    t!("resolve_time"),
                    " END FROM issues WHERE NOT $1 OR resolve_time IS NULL
                     ORDER BY last_time DESC, id DESC LIMIT $2"
                ),
                &[&open_only, &i64::from(limit)],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| IssueRow {
                id: r.get(0),
                instance_id: r.get(1),
                incarnation: r.get(2),
                kind: r.get(3),
                message: r.get(4),
                first_time: r.get(5),
                last_time: r.get(6),
                count: r.get(7),
                resolve_time: r.get(8),
            })
            .collect())
    }

    // Lease rows are never deleted: their epochs only go up, and the queue
    // stores' fences rely on it (a scene's next owner always has a higher one).
    async fn prune(&self, keep: Duration) -> Result<(), StoreError> {
        let c = self.pool.get().await?;
        let keep = ms(keep);
        c.execute(
            "DELETE FROM instances WHERE heartbeat_time < now() - $1::float8 * interval '1 millisecond'",
            &[&keep],
        )
        .await?;
        c.execute(
            "DELETE FROM issues WHERE resolve_time < now() - $1::float8 * interval '1 millisecond'",
            &[&keep],
        )
        .await?;
        c.execute(
            "DELETE FROM status_reports WHERE report_time < now() - $1::float8 * interval '1 millisecond'",
            &[&keep],
        )
        .await?;
        Ok(())
    }

    async fn report_status(
        &self,
        id: &str,
        incarnation: &str,
        report: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let c = self.pool.get().await?;
        c.execute(
            "INSERT INTO status_reports (instance_id, incarnation, report, report_time)
             VALUES ($1, $2, $3, now())
             ON CONFLICT (instance_id) DO UPDATE
             SET incarnation = EXCLUDED.incarnation, report = EXCLUDED.report,
                 report_time = EXCLUDED.report_time",
            &[&id, &incarnation, &report.to_string()],
        )
        .await?;
        Ok(())
    }

    async fn status_reports(&self) -> Result<Vec<StatusReport>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                concat!(
                    "SELECT instance_id, incarnation, report, ",
                    age!("report_time"),
                    " FROM status_reports ORDER BY instance_id"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| StatusReport {
                instance_id: r.get(0),
                incarnation: r.get(1),
                report: serde_json::from_str(r.get::<_, &str>(2)).unwrap_or_default(),
                age_ms: r.get(3),
            })
            .collect())
    }
}

/// The lease that makes a reservation row `r` count.
const LIVE: &str = "SELECT 1 FROM leases l
     WHERE l.resource = 'scene/' || r.scene_id AND l.owner = r.instance_id
       AND l.epoch = r.epoch AND l.expire_time > now()";

fn location_row(r: &flwrs_core::postgres::tokio_postgres::Row) -> LocationRow {
    LocationRow {
        scene_id: r.get(0),
        node_id: r.get(1),
        location: r.get(2),
        requested: r.get(3),
        instance_id: r.get(4),
    }
}
