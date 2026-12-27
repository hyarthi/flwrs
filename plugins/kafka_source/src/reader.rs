//! The consumer: one task, started once and kept across hub reconnects,
//! reading records into the [`Inbox`] while there's room and committing
//! what it settled. A session (a client and its consumer) that fails is
//! started again with a backoff (1 s doubling to 30 s); what it held is
//! read again by the next one.

use crate::inbox::{Inbox, Outcome, Part};
use crate::settings::{GroupProtocolName, Isolation, Mode, Settings, Start, Topics};
use flwrs_plugin_kit::kafka::krafka::admin::{
    AlterConsumerGroupOffsetsOptions, ConfigOp, ConfigResource, IncrementalAlterConfigsOptions,
    ListConsumerGroupOffsetsOptions,
};
use flwrs_plugin_kit::kafka::krafka::consumer::{
    AutoOffsetReset, Consumer, ConsumerRebalanceListener, GroupProtocol, IsolationLevel,
    OffsetAndMetadata, TopicPartition, TopicPattern,
};
use flwrs_plugin_kit::kafka::krafka::share_consumer::{AcknowledgementMode, ShareConsumer};
use flwrs_plugin_kit::kafka::krafka::{self, Kafka, KrafkaError};
use flwrs_plugin_kit::kafka::{has_share_groups, is_unknown_topic};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// How long a poll waits for records.
const POLL: Duration = Duration::from_millis(200);
/// Commits at most this often (and when a session ends).
const COMMIT_EVERY: Duration = Duration::from_millis(500);

/// Why a session ended.
enum End {
    /// Asked to stop.
    Stopped,
    /// Won't work by trying again (no share groups, a missing topic in
    /// assign mode): runs fail with the message.
    Fatal(String),
    /// Try again after a delay.
    Retry(KrafkaError),
}

impl From<KrafkaError> for End {
    fn from(e: KrafkaError) -> End {
        if e.is_fatal() || e.is_authentication_error() || e.is_authorization_error() {
            // A new session may still work (credentials rotated, ACLs
            // fixed): keep trying, but say so loudly.
            log::error!("Kafka: {e}");
        }
        End::Retry(e)
    }
}

/// The running consumer task.
pub struct Reader {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl Reader {
    pub fn start(settings: Arc<Settings>, node: String, inbox: Arc<Inbox>) -> Reader {
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(run(settings, node, inbox, stopped));
        Reader {
            stop,
            task: Some(task),
        }
    }

    /// Stops reading: what's settled is committed, the consumer leaves its
    /// group.
    pub async fn stop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

async fn run(
    settings: Arc<Settings>,
    node: String,
    inbox: Arc<Inbox>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let end = session(&settings, &node, &inbox, &mut stopped).await;
        inbox.reset();
        match end {
            End::Stopped => return,
            End::Fatal(message) => {
                log::error!("{message}");
                inbox.fail(message);
                return;
            }
            End::Retry(e) => {
                if started.elapsed() > Duration::from_secs(60) {
                    delay = Duration::from_secs(1);
                }
                log::warn!(
                    "Kafka {}: {e}; again in {} s",
                    settings.connection.describe(),
                    delay.as_secs()
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = stopped.wait_for(|s| *s) => return,
                }
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }
}

async fn session(
    settings: &Settings,
    node: &str,
    inbox: &Arc<Inbox>,
    stopped: &mut watch::Receiver<bool>,
) -> End {
    let kafka = tokio::select! {
        k = settings.connection.connect(node) => match k {
            Ok(k) => k,
            Err(e) => return e.into(),
        },
        _ = stopped.wait_for(|s| *s) => return End::Stopped,
    };
    log::info!(
        "connected to Kafka {} ({:?} mode)",
        settings.connection.describe(),
        settings.mode
    );
    match settings.mode {
        Mode::Group => grouped(settings, node, &kafka, inbox, stopped).await,
        Mode::Assign => assigned(settings, node, &kafka, inbox, stopped).await,
        Mode::Share => shared(settings, node, &kafka, inbox, stopped).await,
    }
}

fn isolation(settings: &Settings) -> IsolationLevel {
    match settings.isolation {
        Isolation::ReadCommitted => IsolationLevel::ReadCommitted,
        Isolation::ReadUncommitted => IsolationLevel::ReadUncommitted,
    }
}

fn reset(start: Start) -> AutoOffsetReset {
    match start {
        Start::Earliest => AutoOffsetReset::Earliest,
        Start::Latest => AutoOffsetReset::Latest,
        Start::Time(ms) => {
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let ago = now.saturating_sub(u128::try_from(ms.max(0)).unwrap_or(0));
            AutoOffsetReset::ByDuration(Duration::from_millis(
                u64::try_from(ago).unwrap_or(u64::MAX),
            ))
        }
    }
}

/// Commits a consumer group's settled positions.
async fn commit_group(consumer: &Consumer, inbox: &Inbox, commits: Vec<(Part, i64)>) {
    if commits.is_empty() {
        return;
    }
    let offsets: Vec<(TopicPartition, OffsetAndMetadata)> = commits
        .iter()
        .map(|((t, p), o)| {
            (
                TopicPartition::new(t.to_string(), *p),
                OffsetAndMetadata::new(*o),
            )
        })
        .collect();
    match consumer.commit_offsets(offsets).await {
        Ok(()) => inbox.committed(&commits),
        Err(e) => log::warn!("committing offsets: {e}"),
    }
}

/// A consumer group's rebalances: the partitions going away commit where
/// they are and forget what they hold.
struct Listener {
    inbox: Arc<Inbox>,
    consumer: Arc<OnceLock<Weak<Consumer>>>,
}

fn parts(partitions: &[TopicPartition]) -> Vec<Part> {
    partitions
        .iter()
        .map(|tp| (Arc::from(tp.topic.as_str()), tp.partition))
        .collect()
}

impl ConsumerRebalanceListener for Listener {
    async fn on_partitions_assigned(&self, partitions: &[TopicPartition]) {
        if !partitions.is_empty() {
            log::info!("partitions assigned: {}", describe(partitions));
        }
    }

    async fn on_partitions_revoked(&self, partitions: &[TopicPartition]) {
        if partitions.is_empty() {
            return;
        }
        log::info!("partitions revoked: {}", describe(partitions));
        let positions = self.inbox.revoke(&parts(partitions));
        if let Some(consumer) = self.consumer.get().and_then(Weak::upgrade) {
            commit_group(&consumer, &self.inbox, positions).await;
        }
    }

    async fn on_partitions_lost(&self, partitions: &[TopicPartition]) {
        log::warn!("partitions lost: {}", describe(partitions));
        self.inbox.revoke(&parts(partitions));
    }
}

fn describe(partitions: &[TopicPartition]) -> String {
    partitions
        .iter()
        .map(|tp| format!("{}-{}", tp.topic, tp.partition))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reads records while there's room: past `max_in_flight` the assigned
/// partitions are paused (polls go on, so the consumer stays in its
/// group), and resumed once half of it is free.
async fn poll_with_room(
    consumer: &Consumer,
    settings: &Settings,
    inbox: &Inbox,
    paused: &mut bool,
) -> krafka::Result<()> {
    let held = inbox.held();
    if !*paused && held >= settings.max_in_flight {
        for (topic, partitions) in consumer.assignment().await {
            consumer.pause(&topic, &partitions).await;
        }
        *paused = true;
    } else if *paused && held <= settings.max_in_flight / 2 {
        for (topic, partitions) in consumer.assignment().await {
            consumer.resume(&topic, &partitions).await;
        }
        *paused = false;
    }
    let records = consumer.poll(POLL).await?;
    if *paused && !records.is_empty() {
        // Fetched before the pause took: kept, never dropped.
        log::debug!("{} records past max_in_flight", records.len());
    }
    inbox.push(records);
    Ok(())
}

async fn grouped(
    settings: &Settings,
    node: &str,
    kafka: &Kafka,
    inbox: &Arc<Inbox>,
    stopped: &mut watch::Receiver<bool>,
) -> End {
    let cell = Arc::new(OnceLock::new());
    let consumer = match kafka
        .consumer(settings.group_for(node))
        .group_protocol(match settings.group_protocol {
            GroupProtocolName::Auto => GroupProtocol::Auto,
            GroupProtocolName::Consumer => GroupProtocol::Consumer,
            GroupProtocolName::Classic => GroupProtocol::Classic,
        })
        .session_timeout(settings.session_timeout)
        .enable_auto_commit(false)
        .auto_offset_reset(reset(settings.start))
        .isolation_level(isolation(settings))
        .max_poll_records(settings.max_poll_records)
        .rebalance_listener(Listener {
            inbox: inbox.clone(),
            consumer: cell.clone(),
        })
        .build()
        .await
    {
        Ok(c) => Arc::new(c),
        Err(e) => return e.into(),
    };
    let _ = cell.set(Arc::downgrade(&consumer));
    let subscribed = match &settings.topics {
        Topics::Names(names) => consumer.subscribe(names).await,
        Topics::Pattern(p) => match TopicPattern::new(p) {
            Ok(p) => consumer.subscribe_pattern(p).await,
            Err(e) => return End::Fatal(format!("topic_pattern: {e}")),
        },
        Topics::Partitions(_) => unreachable!("assign mode"),
    };
    if let Err(e) = subscribed {
        return e.into();
    }
    let mut paused = false;
    let mut last_commit = Instant::now();
    let end = loop {
        if *stopped.borrow() {
            break End::Stopped;
        }
        let polled = tokio::select! {
            p = poll_with_room(&consumer, settings, inbox, &mut paused) => p,
            _ = stopped.wait_for(|s| *s) => Ok(()),
        };
        if let Err(e) = polled {
            break e.into();
        }
        if last_commit.elapsed() >= COMMIT_EVERY {
            commit_group(&consumer, inbox, inbox.commits()).await;
            last_commit = Instant::now();
        }
    };
    commit_group(&consumer, inbox, inbox.commits()).await;
    if let Err(e) = consumer.close().await {
        log::debug!("closing the consumer: {e}");
    }
    end
}

/// Assign mode: the partitions listed, no group membership; the offsets
/// are kept under the group id (written by the admin API).
async fn assigned(
    settings: &Settings,
    node: &str,
    kafka: &Kafka,
    inbox: &Arc<Inbox>,
    stopped: &mut watch::Receiver<bool>,
) -> End {
    let Topics::Partitions(assignments) = &settings.topics else {
        unreachable!("assign mode")
    };
    let group = settings.group_for(node);
    let admin = kafka.admin();
    let committed = match admin
        .list_consumer_group_offsets(group.clone(), ListConsumerGroupOffsetsOptions::default())
        .await
    {
        Ok(c) => c,
        Err(e) => return e.into(),
    };
    let consumer = match kafka
        .consumer_without_group()
        .enable_auto_commit(false)
        .auto_offset_reset(reset(settings.start))
        .isolation_level(isolation(settings))
        .max_poll_records(settings.max_poll_records)
        .build()
        .await
    {
        Ok(c) => c,
        Err(e) => return e.into(),
    };
    for a in assignments {
        if let Err(e) = consumer.assign(&a.topic, a.partitions.clone()).await {
            if is_unknown_topic(&e) {
                return End::Fatal(format!("topic {:?} doesn't exist", a.topic));
            }
            return e.into();
        }
        for p in &a.partitions {
            let at = committed
                .get(&TopicPartition::new(a.topic.clone(), *p))
                .and_then(|r| r.as_ref().ok())
                .and_then(|g| g.offset);
            let sought = match (at, settings.start) {
                (Some(o), _) => consumer.seek(&a.topic, *p, o).await,
                (None, Start::Earliest) => consumer.seek_to_beginning(&a.topic, *p).await,
                (None, Start::Latest) => consumer.seek_to_end(&a.topic, *p).await,
                (None, Start::Time(ms)) => consumer.seek_to_timestamp(&a.topic, *p, ms).await,
            };
            if let Err(e) = sought {
                return e.into();
            }
        }
    }
    let commit = |commits: Vec<(Part, i64)>| {
        let admin = &admin;
        let group = &group;
        async move {
            if commits.is_empty() {
                return;
            }
            let offsets = commits
                .iter()
                .map(|((t, p), o)| (TopicPartition::new(t.to_string(), *p), *o));
            match admin
                .alter_consumer_group_offsets(
                    group.clone(),
                    offsets,
                    AlterConsumerGroupOffsetsOptions::default(),
                )
                .await
            {
                Ok(results) => {
                    if let Some(e) = results.values().find_map(|r| r.as_ref().err()) {
                        log::warn!("committing offsets for {group}: {e}");
                    } else {
                        inbox.committed(&commits);
                    }
                }
                Err(e) => log::warn!("committing offsets for {group}: {e}"),
            }
        }
    };
    let mut paused = false;
    let mut last_commit = Instant::now();
    let end = loop {
        if *stopped.borrow() {
            break End::Stopped;
        }
        let polled = tokio::select! {
            p = poll_with_room(&consumer, settings, inbox, &mut paused) => p,
            _ = stopped.wait_for(|s| *s) => Ok(()),
        };
        if let Err(e) = polled {
            break e.into();
        }
        if last_commit.elapsed() >= COMMIT_EVERY {
            commit(inbox.commits()).await;
            last_commit = Instant::now();
        }
    };
    commit(inbox.commits()).await;
    let _ = consumer.close().await;
    end
}

/// Share groups: records handed out by the group, each acknowledged on its
/// own (accepted once confirmed, rejected when refused for good, released
/// when it couldn't be sent); a poll's records are all settled before the
/// next poll.
async fn shared(
    settings: &Settings,
    node: &str,
    kafka: &Kafka,
    inbox: &Arc<Inbox>,
    stopped: &mut watch::Receiver<bool>,
) -> End {
    match has_share_groups(kafka).await {
        Ok(true) => {}
        Ok(false) => {
            return End::Fatal(
                "mode share: the brokers have no share groups (share.version; Kafka 4.2+)".into(),
            );
        }
        Err(e) => return e.into(),
    }
    let group = settings.group_for(node);
    let start = match settings.start {
        Start::Earliest => "earliest",
        _ => "latest",
    };
    let isolation = match settings.isolation {
        Isolation::ReadCommitted => "read_committed",
        Isolation::ReadUncommitted => "read_uncommitted",
    };
    let configured = kafka
        .admin()
        .incremental_alter_configs(
            [(
                ConfigResource::group(group.clone()),
                vec![
                    ConfigOp::Set {
                        name: "share.auto.offset.reset".into(),
                        value: start.into(),
                    },
                    ConfigOp::Set {
                        name: "share.isolation.level".into(),
                        value: isolation.into(),
                    },
                ],
            )],
            IncrementalAlterConfigsOptions::default(),
        )
        .await;
    match configured {
        Ok(results) => {
            if let Some(e) = results.values().find_map(|r| r.as_ref().err()) {
                log::warn!("share group {group}: setting its start and isolation: {e}");
            }
        }
        Err(e) => log::warn!("share group {group}: setting its start and isolation: {e}"),
    }
    let consumer: ShareConsumer = match kafka
        .share_consumer(group)
        .acknowledgement_mode(AcknowledgementMode::Explicit)
        .max_poll_records(settings.max_poll_records.min(settings.max_in_flight))
        .build()
        .await
    {
        Ok(c) => c,
        Err(e) => return e.into(),
    };
    let Topics::Names(names) = &settings.topics else {
        unreachable!("share mode reads topics by name")
    };
    if let Err(e) = consumer.subscribe(names).await {
        return e.into();
    }
    let mut outstanding = 0usize;
    let end = loop {
        if *stopped.borrow() {
            break End::Stopped;
        }
        if outstanding == 0 {
            let records = tokio::select! {
                r = consumer.poll(POLL) => r,
                _ = stopped.wait_for(|s| *s) => Ok(vec![]),
            };
            match records {
                Ok(records) => {
                    outstanding = records.len();
                    inbox.push(records);
                }
                Err(e) => break e.into(),
            }
            continue;
        }
        tokio::select! {
            _ = inbox.changed() => {}
            _ = tokio::time::sleep(POLL) => {}
            _ = stopped.wait_for(|s| *s) => {}
        }
        let settled = inbox.take_settled();
        if settled.is_empty() {
            continue;
        }
        for (item, outcome) in &settled {
            let acked = match outcome {
                Outcome::Done => consumer.ack(&item.record),
                Outcome::Refused => consumer.reject(&item.record),
                Outcome::Release => consumer.release(&item.record),
            };
            if let Err(e) = acked {
                log::warn!(
                    "acknowledging {}-{}@{}: {e}",
                    item.record.topic,
                    item.record.partition,
                    item.record.offset
                );
            }
        }
        outstanding = outstanding.saturating_sub(settled.len());
        if outstanding == 0
            && let Err(e) = consumer.commit().await
        {
            log::warn!("committing acknowledgements: {e}");
        }
    };
    // Records not settled go back to the group.
    for (item, _) in inbox.take_settled() {
        let _ = consumer.release(&item.record);
    }
    let _ = consumer.commit().await;
    let _ = consumer.close().await;
    end
}
