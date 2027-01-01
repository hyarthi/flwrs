//! The backbone on Postgres (`[db.cluster]` in a Postgres store).

use super::{
    AbandonRow, Assignment, Backbone, ChangeRow, ChangeTail, Grant, Holder, IssueRow, Joined,
    LocationClash, LocationHolder, LocationRow, Member, MemberRow, MoveOrder, PinRow, Pinning,
    SceneLoadRow, SceneReports, SlotLeaseRow, SlotsPlan, StatusReport, TaintRow, assemble_reports,
    clashes, json, ms, not_holder, plan_slots, scene_leases, scene_lock, slot_lease,
};
use crate::modules::slots::SlotRange;
use async_trait::async_trait;
use flwrs_core::postgres::GenericClient;
use flwrs_core::postgres::Pool;
use flwrs_core::postgres::{JsonParam, JsonText};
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

/// Lease row `$a` is held: its owner's instance row is that incarnation's,
/// not left, and its heartbeat's expiry is ahead (leases ride on it).
macro_rules! live {
    ($a:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM ~.instances i WHERE i.id = ",
            $a,
            ".owner AND i.incarnation = ",
            $a,
            ".owner_incarnation AND i.\"state\" <> 'left' AND i.expire_time > now())"
        )
    };
}

/// The instances whose leases are held, joined to lease row `l`, for how
/// long a lease has left.
const LIVE_OWNER: &str =
    "JOIN ~.instances i ON i.id = l.owner AND i.incarnation = l.owner_incarnation
     AND i.\"state\" <> 'left' AND i.expire_time > now()";

/// Milliseconds since a time column, on the database's clock.
macro_rules! age {
    ($col:literal) => {
        concat!("(extract(epoch from (now() - ", $col, ")) * 1000)::bigint")
    };
}

/// Counts a change: the counter moved (its row lock held until the
/// transaction ends, so versions commit in order) and what it's about
/// logged with the new version (`super::Logged`).
async fn bump(c: &impl GenericClient, logged: &[super::Logged<'_>]) -> Result<i64, StoreError> {
    let row = c
        .query_one(
            "UPDATE ~.changes SET version = version + 1 WHERE id = 1 RETURNING version",
            &[],
        )
        .await?;
    let version: i64 = row.get(0);
    let (topics, items) = super::log_columns(logged);
    c.execute(
        "INSERT INTO ~.change_log (version, topic, item)
         SELECT $1, t, i FROM unnest($2::text[], $3::text[]) AS x(t, i)",
        &[&version, &topics, &items],
    )
    .await?;
    Ok(version)
}

impl PostgresBackbone {
    /// Every instance, or those with these ids.
    async fn members_where(
        &self,
        ids: Option<&[String]>,
        ttl: Duration,
    ) -> Result<Vec<MemberRow>, StoreError> {
        let c = self.pool.get().await?;
        let select = concat!(
            "SELECT id, incarnation, \"state\", addresses, labels, capabilities, ",
            t!("join_time"),
            ", ",
            t!("heartbeat_time"),
            ", ",
            age!("heartbeat_time"),
            " FROM ~.instances WHERE incarnation <> ''"
        );
        let rows = match ids {
            None => c.query(&format!("{select} ORDER BY id"), &[]).await?,
            Some(ids) => {
                c.query(&format!("{select} AND id = ANY($1) ORDER BY id"), &[&ids])
                    .await?
            }
        };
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
                    addresses: json(&r.get::<_, JsonText>(3).0),
                    labels: json(&r.get::<_, JsonText>(4).0),
                    capabilities: json(&r.get::<_, JsonText>(5).0),
                    join_time: r.get(6),
                    heartbeat_time: r.get(7),
                    heartbeat_age_ms: age,
                }
            })
            .collect())
    }

    /// Every assignment, or those of these scenes.
    async fn assignments_where(
        &self,
        scene_ids: Option<&[String]>,
    ) -> Result<Vec<Assignment>, StoreError> {
        let c = self.pool.get().await?;
        let select = concat!(
            "SELECT scene_id, instance_id, problem, ",
            t!("assign_time"),
            ", cause, abandonable, ",
            age!("assign_time"),
            ", hosts, replicas FROM ~.assignments"
        );
        let rows = match scene_ids {
            None => c.query(&format!("{select} ORDER BY scene_id"), &[]).await?,
            Some(ids) => {
                c.query(
                    &format!("{select} WHERE scene_id = ANY($1) ORDER BY scene_id"),
                    &[&ids],
                )
                .await?
            }
        };
        Ok(rows
            .iter()
            .map(|r| Assignment {
                scene_id: r.get(0),
                instance_id: r.get(1),
                problem: r.get(2),
                assign_time: Some(r.get(3)),
                cause: r.get(4),
                abandonable: r.get(5),
                age_ms: Some(r.get(6)),
                hosts: super::hosts_of(&r.get::<_, JsonText>(7).0),
                replicas: super::replicas_of(&r.get::<_, JsonText>(8).0),
            })
            .collect())
    }
}

#[async_trait]
impl Backbone for PostgresBackbone {
    async fn join(&self, m: &Member, ttl: Duration) -> Result<Joined, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        // A row to lock, so two newcomers with the same id take turns.
        tx.execute(
            "INSERT INTO ~.instances (id, incarnation, \"state\", heartbeat_time)
             VALUES ($1, '', 'left', 'epoch') ON CONFLICT (id) DO NOTHING",
            &[&m.id],
        )
        .await?;
        let row = tx
            .query_one(
                concat!(
                    "SELECT incarnation, \"state\", ",
                    age!("heartbeat_time"),
                    " FROM ~.instances WHERE id = $1 FOR UPDATE"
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
            concat!(
                "UPDATE ~.instances SET incarnation = $2, \"state\" = 'active', addresses = $3,
                     labels = $4, capabilities = $5, join_time = now(), heartbeat_time = now(),
                     expire_time = ",
                later!("6"),
                " WHERE id = $1"
            ),
            &[
                &m.id,
                &m.incarnation,
                &JsonParam(&m.addresses.to_string()),
                &JsonParam(&m.labels.to_string()),
                &JsonParam(&m.capabilities.to_string()),
                &ms(ttl),
            ],
        )
        .await?;
        let version = bump(&tx, &[("member", Some(m.id.as_str()))]).await?;
        tx.commit().await?;
        Ok(Joined::Joined { version })
    }

    async fn heartbeat(
        &self,
        id: &str,
        incarnation: &str,
        ttl: Duration,
    ) -> Result<bool, StoreError> {
        let c = self.pool.get().await?;
        let n = c
            .execute(
                concat!(
                    "UPDATE ~.instances SET heartbeat_time = now(), expire_time = ",
                    later!("3"),
                    " WHERE id = $1 AND incarnation = $2 AND \"state\" <> 'left'
                       AND expire_time > now()"
                ),
                &[&id, &incarnation, &ms(ttl)],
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
                "UPDATE ~.instances SET capabilities = $3
                 WHERE id = $1 AND incarnation = $2 AND \"state\" <> 'left'",
                &[&id, &incarnation, &JsonParam(&capabilities.to_string())],
            )
            .await?;
        if n != 1 {
            return Ok(None);
        }
        let version = bump(&tx, &[("member", Some(id))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn set_draining(&self, id: &str, draining: bool) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let state = if draining { "draining" } else { "active" };
        let n = tx
            .execute(
                "UPDATE ~.instances SET \"state\" = $2
                 WHERE id = $1 AND \"state\" IN ('active', 'draining')",
                &[&id, &state],
            )
            .await?;
        if n != 1 {
            return Ok(None);
        }
        let version = bump(&tx, &[("member", Some(id))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn leave(&self, id: &str, incarnation: &str) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        tx.execute(
            "UPDATE ~.instances SET \"state\" = 'left' WHERE id = $1 AND incarnation = $2",
            &[&id, &incarnation],
        )
        .await?;
        tx.execute(
            "UPDATE ~.leases SET owner = NULL, owner_incarnation = NULL, expire_time = now()
             WHERE owner = $1 AND owner_incarnation = $2",
            &[&id, &incarnation],
        )
        .await?;
        let reported = tx
            .execute(
                "DELETE FROM ~.status_reports WHERE instance_id = $1 AND incarnation = $2",
                &[&id, &incarnation],
            )
            .await?;
        if reported > 0 {
            tx.execute("DELETE FROM ~.scene_reports WHERE instance_id = $1", &[&id])
                .await?;
        }
        let version = bump(&tx, &[("member", Some(id))]).await?;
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
        self.members_where(Some(ids), ttl).await
    }

    async fn changes_since(&self, after: i64, limit: u32) -> Result<ChangeTail, StoreError> {
        let c = self.pool.get().await?;
        let head = c
            .query_one(
                "SELECT (SELECT version FROM ~.changes WHERE id = 1),
                        (SELECT min(version) FROM ~.change_log)",
                &[],
            )
            .await?;
        // Versions are dense (each logs a row at least): `limit` versions.
        let rows = c
            .query(
                "SELECT version, topic, item FROM ~.change_log
                 WHERE version > $1 AND version <= $2 ORDER BY version, id",
                &[&after, &(after + limit.max(1) as i64)],
            )
            .await?;
        Ok(ChangeTail {
            rows: rows
                .iter()
                .map(|r| ChangeRow {
                    version: r.get(0),
                    topic: r.get(1),
                    item: r.get(2),
                })
                .collect(),
            floor: head.get(1),
            version: head.get(0),
        })
    }

    async fn note(&self, logged: &[super::Logged<'_>]) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let version = bump(&tx, logged).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn prune_changes(&self, age: Duration) -> Result<u64, StoreError> {
        let c = self.pool.get().await?;
        Ok(c.execute(
            "DELETE FROM ~.change_log
             WHERE change_time < now() - $1 * interval '1 millisecond'
               AND version < (SELECT max(version) FROM ~.change_log)",
            &[&ms(age)],
        )
        .await?)
    }

    async fn version(&self) -> Result<i64, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_one("SELECT version FROM ~.changes WHERE id = 1", &[])
            .await?;
        Ok(row.get(0))
    }

    async fn feed(&self) -> Result<std::collections::BTreeMap<String, i64>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c.query("SELECT topic, version FROM ~.feed", &[]).await?;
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
                "SELECT 1 FROM ~.instances
                 WHERE id = $1 AND incarnation = $2 AND \"state\" <> 'left'
                   AND expire_time > now() FOR SHARE",
                &[&id, &incarnation],
            )
            .await?;
        if member.is_none() {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO ~.leases (resource) VALUES ($1) ON CONFLICT (resource) DO NOTHING",
            &[&resource],
        )
        .await?;
        let row = tx
            .query_one(
                concat!(
                    "SELECT owner, owner_incarnation, epoch, ",
                    live!("leases"),
                    " FROM ~.leases WHERE resource = $1 FOR UPDATE"
                ),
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
        // Held already: nothing to write (the heartbeat keeps it).
        let grant = if live && mine {
            Grant {
                epoch,
                version: None,
            }
        } else {
            tx.execute(
                concat!(
                    "UPDATE ~.leases SET owner = $2, owner_incarnation = $3, epoch = epoch + 1,
                         acquire_time = now(), expire_time = ",
                    later!("4"),
                    " WHERE resource = $1"
                ),
                &[&resource, &id, &incarnation, &ttl],
            )
            .await?;
            Grant {
                epoch: epoch + 1,
                version: Some(bump(&tx, &[("lease", Some(resource))]).await?),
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
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let member = tx
            .query_opt(
                "SELECT 1 FROM ~.instances
                 WHERE id = $1 AND incarnation = $2 AND \"state\" <> 'left'
                   AND expire_time > now() FOR SHARE",
                &[&id, &incarnation],
            )
            .await?;
        if member.is_none() {
            return Ok(None);
        }
        let lock = scene_lock(scene);
        tx.execute(
            "INSERT INTO ~.leases (resource) VALUES ($1) ON CONFLICT (resource) DO NOTHING",
            &[&lock],
        )
        .await?;
        tx.execute(
            "SELECT 1 FROM ~.leases WHERE resource = $1 FOR UPDATE",
            &[&lock],
        )
        .await?;
        let rows: Vec<SlotLeaseRow> = tx
            .query(
                concat!(
                    "SELECT resource, owner, owner_incarnation, epoch,
                            owner IS NOT NULL AND ",
                    live!("leases"),
                    " FROM ~.leases WHERE resource LIKE $1 ESCAPE '!' ORDER BY resource FOR UPDATE"
                ),
                &[&super::like_prefix(&scene_leases(scene))],
            )
            .await?
            .iter()
            .map(|r| SlotLeaseRow {
                resource: r.get(0),
                owner: r.get(1),
                incarnation: r.get(2),
                epoch: r.get(3),
                live: r.get(4),
            })
            .collect();
        let resource = slot_lease(scene, range);
        let ttl = ms(ttl);
        let floor = match super::unit_floor(scene) {
            Some((of, prefix)) => {
                let rows: Vec<(String, i64)> = tx
                    .query(
                        "SELECT resource, epoch FROM ~.leases WHERE resource LIKE $1 ESCAPE '!'",
                        &[&super::like_prefix(&prefix)],
                    )
                    .await?
                    .iter()
                    .map(|r| (r.get(0), r.get(1)))
                    .collect();
                super::floor_of(of, &rows)
            }
            None => 0,
        };
        let grant = match plan_slots(scene, &rows, range, id, incarnation, floor) {
            SlotsPlan::Refused => return Ok(None),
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
                    tx.execute(
                        "INSERT INTO ~.leases
                             (resource, owner, owner_incarnation, epoch, acquire_time, expire_time)
                         SELECT $2, owner, owner_incarnation, epoch, acquire_time, expire_time
                         FROM ~.leases WHERE resource = $1",
                        &[from, to],
                    )
                    .await?;
                }
                tx.execute("DELETE FROM ~.leases WHERE resource = ANY($1)", &[&deletes])
                    .await?;
                tx.execute(
                    concat!(
                        "INSERT INTO ~.leases
                             (resource, owner, owner_incarnation, epoch, acquire_time, expire_time)
                         VALUES ($1, $2, $3, $4, now(), ",
                        later!("5"),
                        ")"
                    ),
                    &[&resource, &id, &incarnation, &epoch, &ttl],
                )
                .await?;
                Grant {
                    epoch,
                    version: if fresh {
                        Some(bump(&tx, &[("lease", Some(resource.as_str()))]).await?)
                    } else {
                        None
                    },
                }
            }
        };
        tx.commit().await?;
        Ok(Some(grant))
    }

    async fn last_epoch_under(&self, prefix: &str) -> Result<Option<i64>, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_one(
                "SELECT max(epoch) FROM ~.leases WHERE resource LIKE $1 ESCAPE '!'",
                &[&super::like_prefix(prefix)],
            )
            .await?;
        Ok(row.get(0))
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
                concat!(
                    "UPDATE ~.leases SET owner = NULL, owner_incarnation = NULL, expire_time = now()
                     WHERE resource = $1 AND owner = $2 AND owner_incarnation = $3 AND epoch = $4
                       AND ",
                    live!("leases")
                ),
                &[&resource, &id, &incarnation, &epoch],
            )
            .await?;
        if n == 0 {
            return Ok(None);
        }
        let version = bump(&tx, &[("lease", Some(resource))]).await?;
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
        let tx = c.transaction().await?;
        let Some(target) = tx
            .query_opt(
                "SELECT incarnation FROM ~.instances
                 WHERE id = $1 AND \"state\" = 'active' AND expire_time > now() FOR SHARE",
                &[&to],
            )
            .await?
        else {
            return Ok(None);
        };
        let target: String = target.get(0);
        let n = tx
            .execute(
                concat!(
                    "UPDATE ~.leases SET owner = $5, owner_incarnation = $6, epoch = epoch + 1,
                         acquire_time = now()
                     WHERE resource = $1 AND owner = $2 AND owner_incarnation = $3 AND epoch = $4
                       AND ",
                    live!("leases")
                ),
                &[&resource, &id, &incarnation, &epoch, &to, &target],
            )
            .await?;
        if n == 0 {
            return Ok(None);
        }
        let version = bump(&tx, &[("lease", Some(resource))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn holder(&self, resource: &str) -> Result<Option<Holder>, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_opt(
                &format!(
                    "SELECT l.owner, l.owner_incarnation, l.epoch,
                            (extract(epoch from (i.expire_time - now())) * 1000)::bigint
                     FROM ~.leases l {LIVE_OWNER} WHERE l.resource = $1"
                ),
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
            .query_opt(
                "SELECT epoch FROM ~.leases WHERE resource = $1",
                &[&resource],
            )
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
                concat!(
                    "SELECT resource FROM ~.leases WHERE resource LIKE $1 ESCAPE '!'
                     AND expire_time < now() - $2::float8 * interval '1 millisecond' AND NOT ",
                    live!("leases")
                ),
                &[&super::like_prefix(prefix), &age],
            )
            .await?
            .iter()
            .map(|r| r.get(0))
            .filter(|r: &String| !super::kept(r, prefix, keep))
            .collect();
        if stale.is_empty() {
            return Ok(0);
        }
        Ok(c.execute(
            concat!(
                "DELETE FROM ~.leases WHERE resource = ANY($1)
                 AND expire_time < now() - $2::float8 * interval '1 millisecond' AND NOT ",
                live!("leases")
            ),
            &[&stale, &age],
        )
        .await?)
    }

    async fn holders(&self, prefix: &str) -> Result<Vec<(String, Holder)>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                &format!(
                    "SELECT l.resource, l.owner, l.owner_incarnation, l.epoch,
                            (extract(epoch from (i.expire_time - now())) * 1000)::bigint
                     FROM ~.leases l {LIVE_OWNER}
                     WHERE starts_with(l.resource, $1)
                     ORDER BY l.resource"
                ),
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
        self.assignments_where(None).await
    }

    async fn assignments_of(&self, scene_ids: &[String]) -> Result<Vec<Assignment>, StoreError> {
        self.assignments_where(Some(scene_ids)).await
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
        let tx = c.transaction().await?;
        // Held while this commits: a takeover waits for it.
        let held = tx
            .query_opt(
                concat!(
                    "SELECT 1 FROM ~.leases
                     WHERE resource = $1 AND owner = $2 AND owner_incarnation = $3 AND epoch = $4
                       AND ",
                    live!("leases"),
                    " FOR SHARE OF leases"
                ),
                &[&lease, &id, &incarnation, &epoch],
            )
            .await?;
        if held.is_none() {
            return Ok(None);
        }
        for a in set {
            tx.execute(
                "INSERT INTO ~.assignments
                     (scene_id, instance_id, problem, cause, abandonable, hosts, replicas)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (scene_id) DO UPDATE SET
                     instance_id = EXCLUDED.instance_id,
                     hosts = EXCLUDED.hosts,
                     replicas = EXCLUDED.replicas,
                     problem = EXCLUDED.problem,
                     cause = EXCLUDED.cause,
                     abandonable = EXCLUDED.abandonable,
                     assign_time = CASE
                         WHEN assignments.instance_id IS NOT DISTINCT FROM EXCLUDED.instance_id
                             AND assignments.hosts = EXCLUDED.hosts
                         THEN assignments.assign_time ELSE now() END",
                &[
                    &a.scene_id,
                    &a.instance_id,
                    &a.problem,
                    &a.cause,
                    &a.abandonable,
                    &JsonParam(&super::hosts_json(&a.hosts)),
                    &JsonParam(&super::replicas_json(&a.replicas)),
                ],
            )
            .await?;
        }
        for scene in remove {
            tx.execute("DELETE FROM ~.assignments WHERE scene_id = $1", &[scene])
                .await?;
        }
        let version = bump(&tx, &logged).await?;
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
        let lease = scene_leases(h.scene_id);
        let held = tx
            .query_opt(
                concat!(
                    "SELECT 1 FROM ~.leases
                     WHERE resource LIKE $1 ESCAPE '!' AND owner = $2 AND owner_incarnation = $3
                       AND epoch = $4 AND ",
                    live!("leases"),
                    " FOR SHARE OF leases"
                ),
                &[
                    &super::like_prefix(&lease),
                    &h.instance_id,
                    &h.incarnation,
                    &h.epoch,
                ],
            )
            .await?;
        if held.is_none() {
            return Err(not_holder(h));
        }
        tx.query_one(
            "SELECT id FROM ~.reservations_lock WHERE id = 1 FOR UPDATE",
            &[],
        )
        .await?;
        tx.execute(
            &*format!("DELETE FROM ~.reservations r WHERE NOT EXISTS ({LIVE})"),
            &[],
        )
        .await?;
        let others: Vec<LocationRow> = tx
            .query(
                "SELECT scene_id, node_id, location, requested, instance_id
                 FROM ~.reservations WHERE scene_id <> $1",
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
        let insert = "INSERT INTO ~.reservations
                (scene_id, node_id, location, requested, instance_id, epoch)
             VALUES ($1, $2, $3, $4, $5, $6)";
        match declare {
            Some(kept) => {
                tx.execute(
                    "DELETE FROM ~.reservations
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
                            "SELECT 1 FROM ~.reservations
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
                    "DELETE FROM ~.reservations WHERE scene_id = $1 AND instance_id = $2",
                    &[&scene_id, &instance_id],
                )
                .await?;
            }
            Some(node) => {
                c.execute(
                    "DELETE FROM ~.reservations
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
                     FROM ~.reservations r WHERE EXISTS ({LIVE})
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
                "UPDATE ~.issues SET last_time = now(), \"count\" = \"count\" + 1,
                     message = $4, incarnation = $2
                 WHERE instance_id = $1 AND kind = $3 AND resolve_time IS NULL",
                &[&id, &incarnation, &kind, &message],
            )
            .await?;
        if n == 0 {
            tx.execute(
                "INSERT INTO ~.issues (instance_id, incarnation, kind, message)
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
            "UPDATE ~.issues SET resolve_time = now()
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
                "UPDATE ~.issues SET resolve_time = now()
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
                    " END FROM ~.issues WHERE NOT $1 OR resolve_time IS NULL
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
            "DELETE FROM ~.instances WHERE heartbeat_time < now() - $1::float8 * interval '1 millisecond'",
            &[&keep],
        )
        .await?;
        c.execute(
            "DELETE FROM ~.issues WHERE resolve_time < now() - $1::float8 * interval '1 millisecond'",
            &[&keep],
        )
        .await?;
        // With their scenes, under the report's own lock.
        c.execute(
            "WITH gone AS (
                 DELETE FROM ~.status_reports
                 WHERE report_time < now() - $1::float8 * interval '1 millisecond'
                 RETURNING instance_id)
             DELETE FROM ~.scene_reports s USING gone WHERE s.instance_id = gone.instance_id",
            &[&keep],
        )
        .await?;
        c.execute(
            "DELETE FROM ~.move_abandons WHERE abandon_time < now() - $1::float8 * interval '1 millisecond'",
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
        scenes: &SceneReports,
    ) -> Result<bool, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let report = report.to_string();
        if scenes.whole {
            tx.execute(
                "INSERT INTO ~.status_reports (instance_id, incarnation, report, report_time)
                 VALUES ($1, $2, $3, now())
                 ON CONFLICT (instance_id) DO UPDATE
                 SET incarnation = EXCLUDED.incarnation, report = EXCLUDED.report,
                     report_time = EXCLUDED.report_time",
                &[&id, &incarnation, &JsonParam(&report)],
            )
            .await?;
            tx.execute("DELETE FROM ~.scene_reports WHERE instance_id = $1", &[&id])
                .await?;
        } else {
            let ours = tx
                .execute(
                    "UPDATE ~.status_reports SET report = $3, report_time = now()
                     WHERE instance_id = $1 AND incarnation = $2",
                    &[&id, &incarnation, &JsonParam(&report)],
                )
                .await?;
            if ours == 0 {
                return Ok(false);
            }
            if !scenes.remove.is_empty() {
                tx.execute(
                    "DELETE FROM ~.scene_reports WHERE instance_id = $1 AND scene_id = ANY($2)",
                    &[&id, &scenes.remove],
                )
                .await?;
            }
        }
        if !scenes.set.is_empty() {
            let ids: Vec<&str> = scenes.set.iter().map(|(id, _)| id.as_str()).collect();
            let reports: Vec<String> = scenes
                .set
                .iter()
                .map(|(_, r)| flwrs_core::postgres::without_nul(&r.to_string()).into_owned())
                .collect();
            tx.execute(
                "INSERT INTO ~.scene_reports (instance_id, scene_id, report)
                 SELECT $1, s, r::jsonb FROM unnest($2::text[], $3::text[]) AS t(s, r)
                 ON CONFLICT (instance_id, scene_id) DO UPDATE SET report = EXCLUDED.report",
                &[&id, &ids, &reports],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn put_loads(&self, loads: &[(String, serde_json::Value)]) -> Result<(), StoreError> {
        self.put_loads_impl(loads).await
    }

    async fn abandon_move(
        &self,
        scene_id: &str,
        id: &str,
        incarnation: &str,
        epoch: i64,
    ) -> Result<bool, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let lease = scene_leases(scene_id);
        let held = tx
            .query_opt(
                concat!(
                    "SELECT 1 FROM ~.leases
                     WHERE resource LIKE $1 ESCAPE '!' AND owner = $2 AND owner_incarnation = $3
                       AND epoch = $4 AND ",
                    live!("leases"),
                    " FOR SHARE OF leases"
                ),
                &[&super::like_prefix(&lease), &id, &incarnation, &epoch],
            )
            .await?;
        if held.is_none() {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO ~.move_abandons (scene_id, instance_id, epoch, abandon_time)
             VALUES ($1, $2, $3, now())
             ON CONFLICT (scene_id) DO UPDATE SET instance_id = EXCLUDED.instance_id,
                 epoch = EXCLUDED.epoch, abandon_time = EXCLUDED.abandon_time",
            &[&scene_id, &id, &epoch],
        )
        .await?;
        bump(&tx, &[("order", Some(scene_id))]).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn move_abandons(&self) -> Result<Vec<AbandonRow>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                concat!(
                    "SELECT scene_id, instance_id, epoch, ",
                    age!("abandon_time"),
                    " FROM ~.move_abandons ORDER BY scene_id"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| AbandonRow {
                scene_id: r.get(0),
                instance_id: r.get(1),
                epoch: r.get(2),
                age_ms: r.get(3),
            })
            .collect())
    }

    async fn clear_abandons(&self, scene_ids: &[String]) -> Result<(), StoreError> {
        if scene_ids.is_empty() {
            return Ok(());
        }
        let c = self.pool.get().await?;
        c.execute(
            "DELETE FROM ~.move_abandons WHERE scene_id = ANY($1)",
            &[&scene_ids],
        )
        .await?;
        Ok(())
    }

    async fn put_rebalance(&self, state: &serde_json::Value) -> Result<(), StoreError> {
        let c = self.pool.get().await?;
        c.execute(
            "INSERT INTO ~.rebalance_state (id, state, update_time) VALUES (1, $1, now())
             ON CONFLICT (id) DO UPDATE SET state = EXCLUDED.state,
                 update_time = EXCLUDED.update_time",
            &[&JsonParam(&state.to_string())],
        )
        .await?;
        Ok(())
    }

    async fn rebalance_state(&self) -> Result<Option<(serde_json::Value, i64)>, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_opt(
                concat!(
                    "SELECT state, ",
                    age!("update_time"),
                    " FROM ~.rebalance_state WHERE id = 1"
                ),
                &[],
            )
            .await?;
        Ok(row.map(|r| {
            (
                serde_json::from_str(&r.get::<_, JsonText>(0).0).unwrap_or_default(),
                r.get(1),
            )
        }))
    }

    async fn order_move(&self, order: &MoveOrder, pin: Pinning) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let target = order.target.to_string();
        tx.execute(
            "INSERT INTO ~.move_orders (scene_id, order_id, target, order_time)
             VALUES ($1, $2, $3, now())
             ON CONFLICT (scene_id) DO UPDATE SET order_id = EXCLUDED.order_id,
                 target = EXCLUDED.target, order_time = EXCLUDED.order_time",
            &[&order.scene_id, &order.order_id, &JsonParam(&target)],
        )
        .await?;
        if pin != Pinning::None {
            let hold = pin == Pinning::Held;
            tx.execute(
                "INSERT INTO ~.scene_pins (scene_id, target, hold, pin_time) VALUES ($1, $2, $3, now())
                 ON CONFLICT (scene_id) DO UPDATE SET target = EXCLUDED.target,
                     hold = EXCLUDED.hold, pin_time = EXCLUDED.pin_time",
                &[&order.scene_id, &JsonParam(&target), &hold],
            )
            .await?;
        } else {
            tx.execute(
                "DELETE FROM ~.scene_pins WHERE scene_id = $1",
                &[&order.scene_id],
            )
            .await?;
        }
        let version = bump(&tx, &[("order", Some(order.scene_id.as_str()))]).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn move_orders(&self) -> Result<Vec<MoveOrder>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                "SELECT order_id, scene_id, target FROM ~.move_orders ORDER BY scene_id",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| MoveOrder {
                order_id: r.get(0),
                scene_id: r.get(1),
                target: json(&r.get::<_, JsonText>(2).0),
            })
            .collect())
    }

    async fn clear_orders(&self, order_ids: &[String]) -> Result<(), StoreError> {
        if order_ids.is_empty() {
            return Ok(());
        }
        let c = self.pool.get().await?;
        c.execute(
            "DELETE FROM ~.move_orders WHERE order_id = ANY($1)",
            &[&order_ids],
        )
        .await?;
        Ok(())
    }

    async fn pins(&self) -> Result<Vec<PinRow>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                "SELECT scene_id, target, hold FROM ~.scene_pins ORDER BY scene_id",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| PinRow {
                scene_id: r.get(0),
                target: json(&r.get::<_, JsonText>(1).0),
                hold: r.get(2),
            })
            .collect())
    }

    async fn set_taints(
        &self,
        instance_id: &str,
        taints: Option<&serde_json::Value>,
    ) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        match taints {
            Some(t) => {
                tx.execute(
                    "INSERT INTO ~.instance_taints (instance_id, taints, update_time)
                     VALUES ($1, $2, now())
                     ON CONFLICT (instance_id) DO UPDATE SET taints = EXCLUDED.taints,
                         update_time = EXCLUDED.update_time",
                    &[&instance_id, &JsonParam(&t.to_string())],
                )
                .await?;
            }
            None => {
                tx.execute(
                    "DELETE FROM ~.instance_taints WHERE instance_id = $1",
                    &[&instance_id],
                )
                .await?;
            }
        }
        let version = bump(&tx, &[("member", Some(instance_id))]).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn taints(&self) -> Result<Vec<TaintRow>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                "SELECT instance_id, taints FROM ~.instance_taints ORDER BY instance_id",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| TaintRow {
                instance_id: r.get(0),
                taints: json(&r.get::<_, JsonText>(1).0),
            })
            .collect())
    }

    async fn unpin(&self, scene_id: &str) -> Result<Option<i64>, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        let gone = tx
            .execute("DELETE FROM ~.scene_pins WHERE scene_id = $1", &[&scene_id])
            .await?;
        if gone == 0 {
            return Ok(None);
        }
        let version = bump(&tx, &[("order", Some(scene_id))]).await?;
        tx.commit().await?;
        Ok(Some(version))
    }

    async fn prune_pins(
        &self,
        keep: &std::collections::HashSet<String>,
        age: Duration,
    ) -> Result<u64, StoreError> {
        let keep: Vec<&str> = keep.iter().map(String::as_str).collect();
        let c = self.pool.get().await?;
        Ok(c.execute(
            "DELETE FROM ~.scene_pins
             WHERE NOT (scene_id = ANY($1))
               AND pin_time <= now() - $2::float8 * interval '1 millisecond'",
            &[&keep, &ms(age)],
        )
        .await?)
    }

    async fn order_rebalance(&self, order_id: &str) -> Result<i64, StoreError> {
        let mut c = self.pool.get().await?;
        let tx = c.transaction().await?;
        tx.execute(
            "INSERT INTO ~.rebalance_orders (id, order_id, order_time) VALUES (1, $1, now())
             ON CONFLICT (id) DO UPDATE SET order_id = EXCLUDED.order_id,
                 order_time = EXCLUDED.order_time",
            &[&order_id],
        )
        .await?;
        let version = bump(&tx, &[("order", None)]).await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn rebalance_order(&self) -> Result<Option<String>, StoreError> {
        let c = self.pool.get().await?;
        let row = c
            .query_opt("SELECT order_id FROM ~.rebalance_orders WHERE id = 1", &[])
            .await?;
        Ok(row.map(|r| r.get(0)))
    }

    async fn clear_rebalance_order(&self, order_id: &str) -> Result<(), StoreError> {
        let c = self.pool.get().await?;
        c.execute(
            "DELETE FROM ~.rebalance_orders WHERE order_id = $1",
            &[&order_id],
        )
        .await?;
        Ok(())
    }

    async fn scene_loads(&self) -> Result<Vec<SceneLoadRow>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                concat!(
                    "SELECT scene_id, figures, ",
                    age!("update_time"),
                    " FROM ~.scene_loads ORDER BY scene_id"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| SceneLoadRow {
                scene_id: r.get(0),
                figures: serde_json::from_str(&r.get::<_, JsonText>(1).0).unwrap_or_default(),
                age_ms: r.get(2),
            })
            .collect())
    }

    async fn prune_loads(&self, age: Duration) -> Result<u64, StoreError> {
        let c = self.pool.get().await?;
        Ok(c.execute(
            "DELETE FROM ~.scene_loads WHERE update_time < now() - $1::float8 * interval '1 millisecond'",
            &[&ms(age)],
        )
        .await?)
    }

    async fn status_reports(&self) -> Result<Vec<StatusReport>, StoreError> {
        let c = self.pool.get().await?;
        let rows = c
            .query(
                concat!(
                    "SELECT instance_id, '' AS scene_id, incarnation, report, ",
                    age!("report_time"),
                    ", (extract(epoch from report_time) * 1000)::bigint
                     FROM ~.status_reports
                     UNION ALL
                     SELECT instance_id, scene_id, NULL, report, NULL, NULL FROM ~.scene_reports"
                ),
                &[],
            )
            .await?;
        Ok(assemble_reports(
            rows.iter()
                .map(|r| {
                    let json = r.get::<_, JsonText>(3).0;
                    (r.get(0), r.get(1), r.get(2), json, r.get(4), r.get(5))
                })
                .collect(),
        ))
    }
}

impl PostgresBackbone {
    async fn put_loads_impl(
        &self,
        loads: &[(String, serde_json::Value)],
    ) -> Result<(), StoreError> {
        if loads.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = loads.iter().map(|(id, _)| id.as_str()).collect();
        let figures: Vec<String> = loads
            .iter()
            .map(|(_, f)| flwrs_core::postgres::without_nul(&f.to_string()).into_owned())
            .collect();
        let c = self.pool.get().await?;
        c.execute(
            "INSERT INTO ~.scene_loads (scene_id, figures, update_time)
             SELECT id, f::jsonb, now() FROM unnest($1::text[], $2::text[]) AS t(id, f)
             ON CONFLICT (scene_id) DO UPDATE
             SET figures = EXCLUDED.figures, update_time = EXCLUDED.update_time",
            &[&ids, &figures],
        )
        .await?;
        Ok(())
    }
}

/// The lease that makes a reservation row `r` count.
const LIVE: &str = concat!(
    "SELECT 1 FROM ~.leases l
     WHERE starts_with(l.resource, 'scene/' || r.scene_id || '/') AND l.owner = r.instance_id
       AND l.epoch = r.epoch AND ",
    live!("l")
);

fn location_row(r: &flwrs_core::postgres::tokio_postgres::Row) -> LocationRow {
    LocationRow {
        scene_id: r.get(0),
        node_id: r.get(1),
        location: r.get(2),
        requested: r.get(3),
        instance_id: r.get(4),
    }
}
