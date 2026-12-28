//! The runtime against an in-memory backbone, on a paused clock.

use super::*;
use crate::modules::cluster::backbone::{Assignment, Grant, Holder, IssueRow};
use flwrs_core::store::StoreError;
use parking_lot::Mutex;
use std::sync::atomic::AtomicBool;

#[derive(Default)]
struct Fake {
    /// Another live incarnation holds the id.
    held_by: Mutex<Option<String>>,
    /// Heartbeats (which keep the leases) and acquisitions never answer.
    hang_renew: AtomicBool,
    /// Heartbeats say the id was taken.
    replaced: AtomicBool,
    /// Every call fails.
    down: AtomicBool,
    version: AtomicU64,
    /// The change feed (topic → version).
    feed: Mutex<BTreeMap<String, i64>>,
    joins: Mutex<Vec<String>>,
    left: Mutex<Vec<String>>,
    drains: Mutex<Vec<bool>>,
    reports: Mutex<Vec<(String, String)>>,
    resolved: Mutex<Vec<String>>,
    /// Capabilities pushed after joining.
    capabilities: Mutex<Vec<serde_json::Value>>,
    /// Where the test changes this instance's capabilities.
    caps_tx: Mutex<Option<tokio::sync::watch::Sender<serde_json::Value>>>,
    /// The assignments the assigner wrote.
    assignments: Mutex<Vec<Assignment>>,
    /// Leases held elsewhere (acquisitions refused).
    taken: Mutex<BTreeSet<String>>,
    /// Members other than the one tested.
    others: Mutex<Vec<MemberRow>>,
    /// Whom leases were handed to.
    handed: Mutex<Vec<String>>,
    /// Leases released, in order.
    released: Mutex<Vec<String>>,
    /// A change log (`None`: none, so every read finds a gap).
    log: Mutex<Option<Vec<super::super::backbone::ChangeRow>>>,
    /// Whole reads of the assignments, and reads of some.
    assignment_reads: AtomicU64,
    some_assignment_reads: AtomicU64,
    /// Where the test opens and closes conditions.
    conditions_tx: Mutex<Option<tokio::sync::watch::Sender<BTreeMap<String, String>>>>,
}

impl Fake {
    fn check(&self) -> Result<(), StoreError> {
        if self.down.load(Ordering::SeqCst) {
            Err(StoreError::Unavailable("down".into()))
        } else {
            Ok(())
        }
    }

    fn bump(&self) -> i64 {
        self.version.fetch_add(1, Ordering::SeqCst) as i64 + 1
    }

    fn reported(&self, kind: &str) -> bool {
        self.reports.lock().iter().any(|(k, _)| k == kind)
    }
}

#[async_trait::async_trait]
impl Backbone for Fake {
    // No log: every read finds a gap, so everything is read each time.
    async fn changes_since(
        &self,
        after: i64,
        limit: u32,
    ) -> Result<super::super::backbone::ChangeTail, StoreError> {
        self.check()?;
        let version = self.version.load(Ordering::SeqCst) as i64;
        let Some(log) = &*self.log.lock() else {
            return Ok(super::super::backbone::ChangeTail {
                rows: vec![],
                floor: None,
                version,
            });
        };
        Ok(super::super::backbone::ChangeTail {
            rows: log
                .iter()
                .filter(|r| r.version > after && r.version <= after + limit as i64)
                .cloned()
                .collect(),
            floor: log.first().map(|r| r.version),
            version,
        })
    }
    async fn note(&self, _: &[super::super::backbone::Logged<'_>]) -> Result<i64, StoreError> {
        self.check()?;
        Ok(self.bump())
    }
    async fn prune_changes(&self, _: Duration) -> Result<u64, StoreError> {
        Ok(0)
    }
    async fn members_of(
        &self,
        ids: &[String],
        ttl: Duration,
    ) -> Result<Vec<MemberRow>, StoreError> {
        Ok(self
            .members(ttl)
            .await?
            .into_iter()
            .filter(|m| ids.contains(&m.id))
            .collect())
    }
    async fn assignments_of(&self, ids: &[String]) -> Result<Vec<Assignment>, StoreError> {
        self.some_assignment_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .assignments
            .lock()
            .clone()
            .into_iter()
            .filter(|a| ids.contains(&a.scene_id))
            .collect())
    }
    async fn join(&self, m: &Member, _: Duration) -> Result<Joined, StoreError> {
        self.check()?;
        if let Some(incarnation) = self.held_by.lock().clone() {
            return Ok(Joined::Held {
                incarnation,
                heartbeat_age: Duration::from_millis(5),
            });
        }
        self.joins.lock().push(m.incarnation.clone());
        Ok(Joined::Joined {
            version: self.bump(),
        })
    }
    async fn heartbeat(&self, _: &str, _: &str, _: Duration) -> Result<bool, StoreError> {
        if self.hang_renew.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.check()?;
        Ok(!self.replaced.swap(false, Ordering::SeqCst))
    }
    async fn set_capabilities(
        &self,
        _: &str,
        _: &str,
        caps: &serde_json::Value,
    ) -> Result<Option<i64>, StoreError> {
        self.check()?;
        self.capabilities.lock().push(caps.clone());
        Ok(Some(self.bump()))
    }
    async fn set_draining(&self, _: &str, draining: bool) -> Result<Option<i64>, StoreError> {
        self.check()?;
        self.drains.lock().push(draining);
        Ok(Some(self.bump()))
    }
    async fn leave(&self, _: &str, inc: &str) -> Result<i64, StoreError> {
        self.check()?;
        self.left.lock().push(inc.into());
        Ok(self.bump())
    }
    async fn members(&self, _: Duration) -> Result<Vec<MemberRow>, StoreError> {
        self.check()?;
        // Its own row once a test drains it (none before: nothing else
        // here reads them).
        let others = self.others.lock().clone();
        let draining = self.drains.lock().last().copied();
        if draining.is_none() && others.is_empty() {
            return Ok(vec![]);
        }
        let draining = draining.unwrap_or_default();
        let incarnation = self.joins.lock().last().cloned().unwrap_or_default();
        let capabilities = self.capabilities.lock().last().cloned();
        let mut members = vec![MemberRow {
            id: "me".into(),
            incarnation,
            state: if draining { "draining" } else { "active" }.into(),
            alive: true,
            addresses: serde_json::json!({}),
            labels: serde_json::json!({}),
            capabilities: capabilities.unwrap_or_else(|| serde_json::json!({})),
            join_time: String::new(),
            heartbeat_time: String::new(),
            heartbeat_age_ms: 0,
        }];
        members.extend(others);
        Ok(members)
    }
    async fn version(&self) -> Result<i64, StoreError> {
        self.check()?;
        Ok(self.version.load(Ordering::SeqCst) as i64)
    }
    async fn feed(&self) -> Result<BTreeMap<String, i64>, StoreError> {
        self.check()?;
        Ok(self.feed.lock().clone())
    }
    async fn acquire(
        &self,
        resource: &str,
        _: &str,
        _: &str,
        _: Duration,
    ) -> Result<Option<Grant>, StoreError> {
        if self.hang_renew.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.check()?;
        if self.taken.lock().contains(resource) {
            return Ok(None);
        }
        Ok(Some(Grant {
            epoch: 1,
            version: Some(self.bump()),
        }))
    }
    async fn acquire_slots(
        &self,
        scene: &str,
        range: crate::modules::slots::SlotRange,
        id: &str,
        inc: &str,
        ttl: Duration,
    ) -> Result<Option<Grant>, StoreError> {
        self.acquire(
            &super::super::backbone::slot_lease(scene, range),
            id,
            inc,
            ttl,
        )
        .await
    }
    async fn last_epoch_under(&self, _: &str) -> Result<Option<i64>, StoreError> {
        Ok(None)
    }
    async fn release(
        &self,
        resource: &str,
        _: &str,
        _: &str,
        _: i64,
    ) -> Result<Option<i64>, StoreError> {
        self.check()?;
        self.released.lock().push(resource.into());
        Ok(Some(self.bump()))
    }
    async fn holders(&self, _: &str) -> Result<Vec<(String, Holder)>, StoreError> {
        Ok(vec![])
    }
    async fn last_epoch(&self, _: &str) -> Result<Option<i64>, StoreError> {
        Ok(None)
    }
    async fn prune_leases(
        &self,
        _: &str,
        _: &std::collections::HashSet<String>,
        _: Duration,
    ) -> Result<u64, StoreError> {
        Ok(0)
    }
    async fn assignments(&self) -> Result<Vec<Assignment>, StoreError> {
        self.assignment_reads.fetch_add(1, Ordering::SeqCst);
        self.check()?;
        Ok(self.assignments.lock().clone())
    }
    async fn assign(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: i64,
        set: &[Assignment],
        remove: &[String],
    ) -> Result<Option<i64>, StoreError> {
        self.check()?;
        let mut rows = self.assignments.lock();
        rows.retain(|a| {
            !remove.contains(&a.scene_id) && !set.iter().any(|s| s.scene_id == a.scene_id)
        });
        rows.extend(set.iter().cloned());
        Ok(Some(self.bump()))
    }
    async fn holder(&self, _: &str) -> Result<Option<Holder>, StoreError> {
        self.check()?;
        Ok(None)
    }
    async fn hand_over(
        &self,
        resource: &str,
        _: &str,
        _: &str,
        _: i64,
        to: &str,
    ) -> Result<Option<i64>, StoreError> {
        self.check()?;
        self.taken.lock().insert(resource.into());
        self.handed.lock().push(to.into());
        Ok(Some(self.bump()))
    }
    async fn report(&self, _: &str, _: &str, kind: &str, message: &str) -> Result<(), StoreError> {
        self.check()?;
        self.reports.lock().push((kind.into(), message.into()));
        Ok(())
    }
    async fn resolve(&self, _: &str, kind: &str) -> Result<(), StoreError> {
        self.check()?;
        self.resolved.lock().push(kind.into());
        Ok(())
    }
    async fn close_issue(&self, _: i64) -> Result<bool, StoreError> {
        Ok(false)
    }
    async fn issues(&self, _: bool, _: u32) -> Result<Vec<IssueRow>, StoreError> {
        Ok(vec![])
    }
    async fn prune(&self, _: Duration) -> Result<(), StoreError> {
        Ok(())
    }
    async fn reserve_locations(
        &self,
        _: &super::super::backbone::LocationHolder<'_>,
        _: &[(String, String)],
        _: Option<&[String]>,
    ) -> Result<Result<(), Vec<super::super::backbone::LocationClash>>, StoreError> {
        Ok(Ok(()))
    }
    async fn release_locations(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: &[String],
    ) -> Result<(), StoreError> {
        Ok(())
    }
    async fn locations(&self) -> Result<Vec<super::super::backbone::LocationRow>, StoreError> {
        Ok(vec![])
    }
    async fn report_status(
        &self,
        _: &str,
        _: &str,
        _: &serde_json::Value,
        _: &super::super::backbone::SceneReports,
    ) -> Result<bool, StoreError> {
        Ok(true)
    }
    async fn status_reports(
        &self,
    ) -> Result<Vec<super::super::backbone::StatusReport>, StoreError> {
        Ok(vec![])
    }
    async fn abandon_move(&self, _: &str, _: &str, _: &str, _: i64) -> Result<bool, StoreError> {
        Ok(false)
    }
    async fn move_abandons(&self) -> Result<Vec<super::super::backbone::AbandonRow>, StoreError> {
        Ok(vec![])
    }
    async fn clear_abandons(&self, _: &[String]) -> Result<(), StoreError> {
        Ok(())
    }
    async fn order_move(
        &self,
        _: &super::super::backbone::MoveOrder,
        _: super::super::backbone::Pinning,
    ) -> Result<i64, StoreError> {
        Ok(0)
    }
    async fn set_taints(&self, _: &str, _: Option<&serde_json::Value>) -> Result<i64, StoreError> {
        Ok(0)
    }
    async fn taints(&self) -> Result<Vec<super::super::backbone::TaintRow>, StoreError> {
        Ok(vec![])
    }
    async fn move_orders(&self) -> Result<Vec<super::super::backbone::MoveOrder>, StoreError> {
        Ok(vec![])
    }
    async fn clear_orders(&self, _: &[String]) -> Result<(), StoreError> {
        Ok(())
    }
    async fn pins(&self) -> Result<Vec<super::super::backbone::PinRow>, StoreError> {
        Ok(vec![])
    }
    async fn unpin(&self, _: &str) -> Result<Option<i64>, StoreError> {
        Ok(None)
    }
    async fn prune_pins(
        &self,
        _: &std::collections::HashSet<String>,
        _: Duration,
    ) -> Result<u64, StoreError> {
        Ok(0)
    }
    async fn order_rebalance(&self, _: &str) -> Result<i64, StoreError> {
        Ok(0)
    }
    async fn rebalance_order(&self) -> Result<Option<String>, StoreError> {
        Ok(None)
    }
    async fn clear_rebalance_order(&self, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
    async fn put_rebalance(&self, _: &serde_json::Value) -> Result<(), StoreError> {
        Ok(())
    }
    async fn rebalance_state(&self) -> Result<Option<(serde_json::Value, i64)>, StoreError> {
        Ok(None)
    }
    async fn put_loads(&self, _: &[(String, serde_json::Value)]) -> Result<(), StoreError> {
        Ok(())
    }
    async fn scene_loads(&self) -> Result<Vec<super::super::backbone::SceneLoadRow>, StoreError> {
        Ok(vec![])
    }
    async fn prune_loads(&self, _: Duration) -> Result<u64, StoreError> {
        Ok(0)
    }
}

const TTL: Duration = Duration::from_secs(15);

async fn start(fake: Arc<Fake>) -> (Arc<Runtime>, CancellationToken, tokio::task::JoinHandle<()>) {
    start_as(fake, AssignerRole::Allow).await
}

async fn start_as(
    fake: Arc<Fake>,
    assigner: AssignerRole,
) -> (Arc<Runtime>, CancellationToken, tokio::task::JoinHandle<()>) {
    let settings = ClusterSettings {
        instance_id: "me".into(),
        secret: b"0123456789abcdef".to_vec(),
        labels: BTreeMap::new(),
        env_labels: BTreeMap::new(),
        labels_file: None,
        taints: vec![],
        lease_ttl: TTL,
        renew_every: Duration::from_secs(5),
        check_every: Duration::from_secs(5),
        drain_timeout: Duration::from_secs(60),
        internal: "127.0.0.1:0".parse().unwrap(),
        advertise: "127.0.0.1".into(),
        files: super::super::config::FilesSettings {
            location: serde_json::json!({"type": "local", "root": "files"}),
            secret: None,
            credentials: None,
            ca: None,
            grace: Duration::from_secs(3600),
            share_packages: true,
            max_package_cache_bytes: None,
            max_upload_cache_bytes: None,
        },
        remote_plugins: Default::default(),
        assigner,
        assigner_reserve: 0.0,
        capacity: Default::default(),
        rebalance: super::super::config::RebalanceConfig::default()
            .resolve(&mut vec![])
            .unwrap(),
        autoscale: super::super::config::AutoscaleConfig::default()
            .resolve(&mut vec![])
            .unwrap(),
    };
    let gossip = Gossip::bind(settings.internal, &settings.secret, "me")
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::watch::channel(serde_json::json!({}));
    *fake.caps_tx.lock() = Some(tx);
    let (cond_tx, conditions) = tokio::sync::watch::channel(BTreeMap::new());
    *fake.conditions_tx.lock() = Some(cond_tx);
    let rt = Arc::new(Runtime::new(settings, fake, gossip));
    let stop = CancellationToken::new();
    let task = tokio::spawn({
        let (rt, stop) = (rt.clone(), stop.clone());
        async move { rt.run(serde_json::json!({}), rx, conditions, stop).await }
    });
    (rt, stop, task)
}

/// Lets the paused clock run until `f` holds (at most a minute of it).
async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..600 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never: {what}");
}

#[test]
fn the_margin_is_small_against_the_lease() {
    assert_eq!(margin(Duration::from_secs(15)), Duration::from_secs(2));
    assert_eq!(margin(Duration::from_secs(3)), Duration::from_millis(600));
}

#[tokio::test(start_paused = true)]
async fn joins_takes_the_assigner_role_and_leaves() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("active", || rt.ready()).await;
    until("assigner", || rt.status().assigner).await;
    // Renewals keep it far past a lease.
    tokio::time::sleep(TTL * 3).await;
    assert!(rt.status().assigner);
    assert_eq!(rt.counters.leases_lost.load(Ordering::Relaxed), 0);
    stop.cancel();
    task.await.unwrap();
    assert_eq!(rt.status().state, MemberState::Left);
    assert_eq!(*fake.left.lock(), vec![rt.status().incarnation]);
    // Drained before leaving.
    assert_eq!(*fake.drains.lock(), vec![true]);
}

fn other(id: &str, capabilities: serde_json::Value) -> MemberRow {
    MemberRow {
        id: id.into(),
        incarnation: format!("{id}1"),
        state: "active".into(),
        alive: true,
        addresses: serde_json::json!({}),
        labels: serde_json::json!({}),
        capabilities,
        join_time: String::new(),
        heartbeat_time: String::new(),
        heartbeat_age_ms: 0,
    }
}

/// The role goes to a plainer instance once that has been live for five
/// minutes, and not before.
#[tokio::test(start_paused = true)]
async fn the_role_is_handed_to_a_plainer_instance() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("assigner", || rt.status().assigner).await;
    let gpu = serde_json::json!({"os": "linux", "arch": "x86_64", "accelerators": {"cuda": "12"}});
    let caps = fake.caps_tx.lock().clone().unwrap();
    caps.send(gpu).unwrap();
    let plain = serde_json::json!({"os": "linux", "arch": "x86_64"});
    fake.others.lock().push(other("plain", plain));
    tokio::time::sleep(Duration::from_secs(280)).await;
    assert!(rt.status().assigner, "not live long enough");
    until("handed over", || !rt.status().assigner).await;
    assert_eq!(*fake.handed.lock(), vec!["plain".to_string()]);
    assert_eq!(rt.counters.leases_lost.load(Ordering::Relaxed), 0);
    stop.cancel();
    task.await.unwrap();
}

/// `avoid` leaves a free role to an instance that allows it, and takes it
/// when there's none; `never` never does.
#[tokio::test(start_paused = true)]
async fn the_role_is_avoided_or_refused() {
    let plain = serde_json::json!({"os": "linux", "arch": "x86_64"});
    let fake = Arc::new(Fake::default());
    fake.others.lock().push(other("plain", plain));
    let (rt, stop, task) = start_as(fake.clone(), AssignerRole::Avoid).await;
    until("active", || rt.ready()).await;
    tokio::time::sleep(TTL * 2).await;
    assert!(!rt.status().assigner);
    fake.others.lock()[0].alive = false;
    until("assigner", || rt.status().assigner).await;
    stop.cancel();
    task.await.unwrap();

    let (rt, stop, task) = start_as(Arc::new(Fake::default()), AssignerRole::Never).await;
    until("active", || rt.ready()).await;
    tokio::time::sleep(TTL * 2).await;
    assert!(!rt.status().assigner);
    stop.cancel();
    task.await.unwrap();
}

/// Its row drained (by any instance's API) and undrained: its status
/// follows, and it stays ready throughout.
#[tokio::test(start_paused = true)]
async fn follows_its_row_draining() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("active", || rt.ready()).await;
    fake.set_draining("me", true).await.unwrap();
    until("draining", || rt.status().state == MemberState::Draining).await;
    assert!(rt.ready());
    fake.set_draining("me", false).await.unwrap();
    until("active again", || rt.status().state == MemberState::Active).await;
    stop.cancel();
    task.await.unwrap();
}

/// A schema moved past this build's floor: it drains itself, gives up the
/// assigner role (and doesn't take it again) and isn't ready; once it may go
/// on, it's ready again (still drained: undrained by hand).
#[tokio::test(start_paused = true)]
async fn an_incompatible_build_stands_aside() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("assigner", || rt.status().assigner).await;
    rt.set_incompatible(Some("the main database's schema is past this build".into()));
    assert!(!rt.ready());
    until("off the assigner role", || !rt.status().assigner).await;
    until("draining", || rt.status().state == MemberState::Draining).await;
    assert!(fake.released.lock().iter().any(|r| r == ASSIGNER));
    assert_eq!(*fake.drains.lock(), vec![true]);
    tokio::time::sleep(TTL * 2).await;
    assert!(
        !rt.status().assigner,
        "never takes the role again meanwhile"
    );
    assert!(!rt.ready());
    rt.set_incompatible(None);
    assert!(rt.ready());
    until("assigner again", || rt.status().assigner).await;
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn conditions_are_reported_and_resolved() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("active", || rt.ready()).await;
    // Joined with none open: a stale one from an earlier run is resolved.
    until("resolved at start", || {
        fake.resolved
            .lock()
            .iter()
            .any(|k| k == kind::PLUGIN_UNRUNNABLE)
    })
    .await;
    let set = |open: &[(&str, &str)]| {
        fake.conditions_tx.lock().as_ref().unwrap().send_replace(
            open.iter()
                .map(|(k, m)| (k.to_string(), m.to_string()))
                .collect(),
        );
    };
    set(&[(kind::PLUGIN_UNRUNNABLE, "can't run cv-source")]);
    until("reported", || fake.reported(kind::PLUGIN_UNRUNNABLE)).await;
    // Unchanged: not reported again; down while it closes: resolved later.
    let unrunnable = || {
        fake.reports
            .lock()
            .iter()
            .filter(|(k, _)| k == kind::PLUGIN_UNRUNNABLE)
            .count()
    };
    let reports = unrunnable();
    fake.down.store(true, Ordering::SeqCst);
    set(&[]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    fake.down.store(false, Ordering::SeqCst);
    until("resolved", || {
        fake.resolved
            .lock()
            .iter()
            .filter(|k| *k == kind::PLUGIN_UNRUNNABLE)
            .count()
            == 2
    })
    .await;
    assert_eq!(unrunnable(), reports, "reported once");
    rt.view(); // the members as read (none in the fake)
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn changed_capabilities_are_pushed() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("active", || rt.ready()).await;
    let before = fake.version.load(Ordering::SeqCst);
    let caps = serde_json::json!({"labels": {"gpu": "yes"}});
    fake.caps_tx
        .lock()
        .as_ref()
        .unwrap()
        .send_replace(caps.clone());
    until("pushed", || fake.capabilities.lock().last() == Some(&caps)).await;
    assert!(fake.version.load(Ordering::SeqCst) > before);
    // Down while it changes: pushed once the database answers.
    fake.down.store(true, Ordering::SeqCst);
    let later = serde_json::json!({"labels": {"gpu": "no"}});
    fake.caps_tx
        .lock()
        .as_ref()
        .unwrap()
        .send_replace(later.clone());
    tokio::time::sleep(Duration::from_secs(1)).await;
    fake.down.store(false, Ordering::SeqCst);
    until("pushed later", || {
        fake.capabilities.lock().last() == Some(&later)
    })
    .await;
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_hanging_renewal_loses_the_lease_by_its_deadline() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("assigner", || rt.status().assigner).await;
    fake.hang_renew.store(true, Ordering::SeqCst);
    let hung = Instant::now();
    until("lost", || !rt.status().assigner).await;
    assert!(
        hung.elapsed() <= TTL - margin(TTL),
        "dropped by the local deadline, before the database's expiry: {:?}",
        hung.elapsed()
    );
    assert_eq!(rt.counters.leases_lost.load(Ordering::Relaxed), 1);
    assert!(!rt.ready(), "the database didn't answer");
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_held_id_waits_and_is_reported() {
    let fake = Arc::new(Fake::default());
    *fake.held_by.lock() = Some("other".into());
    let (rt, stop, task) = start(fake.clone()).await;
    until("waiting", || rt.status().state == MemberState::Waiting).await;
    assert_eq!(rt.status().waiting_on.as_deref(), Some("other"));
    assert!(!rt.ready());
    assert!(fake.reported(kind::DUPLICATE_ID));
    // The other one stops: this one joins, and the issue is resolved.
    *fake.held_by.lock() = None;
    until("active", || rt.ready()).await;
    assert!(fake.resolved.lock().iter().any(|k| k == kind::DUPLICATE_ID));
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_replaced_instance_joins_again_as_a_new_incarnation() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("assigner", || rt.status().assigner).await;
    let first = rt.status().incarnation;
    fake.replaced.store(true, Ordering::SeqCst);
    until("rejoined", || fake.joins.lock().len() == 2).await;
    assert_ne!(rt.status().incarnation, first);
    assert!(fake.reported(kind::REPLACED));
    assert_eq!(rt.counters.leases_lost.load(Ordering::Relaxed), 1);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_outage_is_recorded_once_the_database_is_back() {
    let fake = Arc::new(Fake::default());
    let (rt, stop, task) = start(fake.clone()).await;
    until("active", || rt.ready()).await;
    fake.down.store(true, Ordering::SeqCst);
    until("not ready", || !rt.ready()).await;
    assert_eq!(rt.status().state, MemberState::Active, "still a member");
    until("lease lost", || !rt.status().assigner).await;
    fake.down.store(false, Ordering::SeqCst);
    until("ready", || rt.ready()).await;
    until("recorded", || fake.reported(kind::DATABASE_UNREACHABLE)).await;
    assert!(
        fake.resolved
            .lock()
            .iter()
            .any(|k| k == kind::DATABASE_UNREACHABLE)
    );
    until("assigner again", || rt.status().assigner).await;
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_local_commit_reads_only_what_the_log_names_at_once() {
    let fake = Arc::new(Fake::default());
    // Not the assigner (which reads everything every time).
    fake.taken.lock().insert(ASSIGNER.into());
    *fake.log.lock() = Some(vec![]);
    assign_to(&fake, &[("s1", "other"), ("s2", "other")]);
    let (rt, stop, task) = start(fake.clone()).await;
    until("active", || rt.ready()).await;
    until("read", || rt.assignments().len() == 2).await;
    let whole = fake.assignment_reads.load(Ordering::SeqCst);
    // A change logged: s1 moves here.
    assign_to(&fake, &[("s1", "me"), ("s2", "other")]);
    let version = fake.bump();
    fake.log
        .lock()
        .as_mut()
        .unwrap()
        .push(super::super::backbone::ChangeRow {
            version,
            topic: "assignment".into(),
            item: Some("s1".into()),
        });
    let mut assignments = rt.assignments_watch();
    assignments.borrow_and_update();
    rt.committed();
    tokio::time::timeout(Duration::from_secs(1), assignments.changed())
        .await
        .expect("read at once")
        .unwrap();
    let s1 = rt
        .assignments()
        .into_iter()
        .find(|a| a.scene_id == "s1")
        .unwrap();
    assert_eq!(s1.instance_id.as_deref(), Some("me"));
    assert_eq!(
        fake.assignment_reads.load(Ordering::SeqCst),
        whole,
        "only the logged scene is read"
    );
    assert!(fake.some_assignment_reads.load(Ordering::SeqCst) >= 1);
    stop.cancel();
    task.await.unwrap();
}

fn assign_to(fake: &Fake, scenes: &[(&str, &str)]) {
    *fake.assignments.lock() = scenes
        .iter()
        .map(|(scene, to)| Assignment {
            scene_id: scene.to_string(),
            instance_id: Some(to.to_string()),
            problem: None,
            assign_time: None,
            ..Default::default()
        })
        .collect();
}

#[tokio::test(start_paused = true)]
async fn assigned_scenes_are_owned_and_given_up_once_stopped() {
    let fake = Arc::new(Fake::default());
    // s2's lease is still held by its previous owner.
    fake.taken.lock().insert("scene/s2/0-1".into());
    assign_to(&fake, &[("s1", "me"), ("s2", "me"), ("s3", "other")]);
    let (rt, stop, task) = start(fake.clone()).await;
    let owned = rt.owned();
    let ids = || owned.borrow().keys().cloned().collect::<Vec<_>>();
    until("s1 owned", || ids() == ["s1"]).await;
    // The previous owner lets go: taken at a later tick.
    fake.taken.lock().clear();
    until("s2 owned", || ids() == ["s1", "s2"]).await;
    assert_eq!(rt.status().scenes, 2);
    // s1 moves away: no longer owned at once, its lease kept until the
    // director says it stopped.
    assign_to(&fake, &[("s1", "other"), ("s2", "me")]);
    rt.committed();
    until("s1 given up", || ids() == ["s2"]).await;
    tokio::time::sleep(TTL).await;
    assert!(fake.released.lock().is_empty(), "released before stopping");
    rt.stopped("s1");
    until("s1 released", || *fake.released.lock() == ["scene/s1/0-1"]).await;
    // A scene stopped while still assigned here (a reload) keeps its lease.
    rt.stopped("s2");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(*fake.released.lock(), ["scene/s1/0-1"]);
    // Shutting down: nothing owned, the lease released once stopped, then
    // it leaves.
    stop.cancel();
    until("nothing owned", || ids().is_empty()).await;
    assert!(
        fake.left.lock().is_empty(),
        "left before its scenes stopped"
    );
    rt.stopped("s2");
    task.await.unwrap();
    assert_eq!(*fake.released.lock(), ["scene/s1/0-1", "scene/s2/0-1"]);
    assert_eq!(fake.left.lock().len(), 1);
}

fn spread_to(fake: &Fake, scene: &str, hosts: &[(&str, u32, u32)]) {
    *fake.assignments.lock() = vec![Assignment {
        scene_id: scene.to_string(),
        instance_id: Some(hosts[0].0.to_string()),
        hosts: hosts
            .iter()
            .map(|(id, from, to)| crate::modules::slots::HostSlots {
                instance_id: id.to_string(),
                slots: vec![SlotRange {
                    from: *from,
                    to: *to,
                }],
            })
            .collect(),
        ..Default::default()
    }];
}

/// Part of a held range moving away: the new assignment is published
/// before the lease is split, and the scene stays owned throughout (it
/// isn't stopped and started again), with what it keeps of the range.
#[tokio::test(start_paused = true)]
async fn a_scene_keeping_part_of_its_slots_stays_owned() {
    let fake = Arc::new(Fake::default());
    spread_to(&fake, "s", &[("me", 0, 2), ("other", 2, 4)]);
    let (rt, stop, task) = start(fake.clone()).await;
    let (owned, slots) = (rt.owned(), rt.slots());
    let ranges = || {
        slots
            .borrow()
            .get("s")
            .map(|r| r.iter().map(|(r, _)| r.to_string()).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    until("s owned", || ranges() == ["0-2"]).await;
    // Slot 0 goes; the lease of what's left can't be taken yet.
    fake.taken.lock().insert("scene/s/1-2".into());
    let mut watching = rt.owned();
    watching.borrow_and_update();
    spread_to(
        &fake,
        "s",
        &[("other", 0, 1), ("me", 1, 2), ("other", 2, 4)],
    );
    rt.committed();
    until("slot 0 not held", || ranges() == ["1-2"]).await;
    assert!(owned.borrow().contains_key("s"), "given up meanwhile");
    // Taken at a later tick: still owned, at the same epoch.
    fake.taken.lock().clear();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(ranges(), ["1-2"]);
    assert!(
        !watching.has_changed().unwrap(),
        "ownership changed: {:?}",
        owned.borrow()
    );
    stop.cancel();
    rt.stopped(super::ALL_STOPPED);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn at_shutdown_every_scene_lease_goes_once_the_director_has_stopped() {
    let fake = Arc::new(Fake::default());
    assign_to(&fake, &[("s1", "me"), ("s2", "me")]);
    let (rt, stop, task) = start(fake.clone()).await;
    let owned = rt.owned();
    until("both owned", || owned.borrow().len() == 2).await;
    let started = tokio::time::Instant::now();
    // The director, cancelled with the runtime, may report a stop before
    // the runtime has seen the cancellation: it still counts.
    stop.cancel();
    rt.stopped("s1");
    // s2 never had a worker: the director's last report lets it go.
    rt.stopped(super::ALL_STOPPED);
    task.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "waited {:?} for stops already reported",
        started.elapsed()
    );
    let mut released = fake.released.lock().clone();
    released.sort();
    assert_eq!(released, ["scene/s1/0-1", "scene/s2/0-1"]);
    assert_eq!(fake.left.lock().len(), 1);
}

/// Leases and assignments are looked up by name: in whatever order the
/// database lists them, and never another scene's whose id starts alike.
#[tokio::test(start_paused = true)]
async fn scenes_with_similar_ids_are_told_apart() {
    let fake = Arc::new(Fake::default());
    assign_to(&fake, &[("s2", "other"), ("s10", "me"), ("s1", "me")]);
    // s1's lease is still another's; s10's isn't.
    fake.taken.lock().insert("scene/s1/0-1".into());
    let (rt, stop, task) = start(fake.clone()).await;
    let owned = rt.owned();
    let ids = || owned.borrow().keys().cloned().collect::<Vec<_>>();
    until("s10 owned", || ids() == ["s10"]).await;
    let host = |id: &str| rt.assignment_of(id).and_then(|a| a.instance_id);
    assert_eq!(host("s1").as_deref(), Some("me"));
    assert_eq!(host("s10").as_deref(), Some("me"));
    assert_eq!(host("s2").as_deref(), Some("other"));
    assert_eq!(host("s"), None);
    fake.taken.lock().clear();
    until("both owned", || ids() == ["s1", "s10"]).await;
    // One stopping leaves the other's lease alone.
    assign_to(&fake, &[("s2", "other"), ("s10", "me"), ("s1", "other")]);
    rt.committed();
    until("s1 given up", || ids() == ["s10"]).await;
    rt.stopped("s1");
    until("s1 released", || *fake.released.lock() == ["scene/s1/0-1"]).await;
    assert_eq!(ids(), ["s10"]);
    stop.cancel();
    rt.stopped(super::ALL_STOPPED);
    task.await.unwrap();
}
