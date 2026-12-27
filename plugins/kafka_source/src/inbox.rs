//! Records between the consumer and the hub: received ones wait in the
//! inbox, are taken one at a time to become events (and kept as
//! unconfirmed meanwhile, so nothing is lost when a run is cancelled), then
//! settled by their event's confirmation. Per partition it tracks the
//! offsets still outstanding, so the committed offset never passes a
//! record whose event wasn't confirmed (or finally refused).
//!
//! A partition taken away (a rebalance, a new session) starts a new
//! generation: its waiting records go, and what was still outstanding from
//! before is ignored when it settles (the partition's next owner reads it
//! again).

use flwrs_plugin_kit::kafka::krafka::ConsumerRecord;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Notify;

/// A partition: (topic, partition).
pub type Part = (Arc<str>, i32);

/// A record as received.
#[derive(Debug, Clone)]
pub struct Item {
    pub id: u64,
    pub record: ConsumerRecord,
    generation: u64,
}

impl Item {
    fn part(&self) -> Part {
        (self.record.topic.clone(), self.record.partition)
    }
}

/// How a record's event ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Confirmed by the hub (or nothing to send: dropped by the codec).
    Done,
    /// Refused for good by the hub: done anyway (share groups: rejected).
    Refused,
    /// Share groups: not sent after all, handed back to the group.
    Release,
}

/// A partition's offsets: received and not settled yet, and how far it
/// was received.
#[derive(Debug, Default)]
struct Tracker {
    outstanding: BTreeSet<i64>,
    high: i64,
    committed: i64,
}

impl Tracker {
    /// The offset to commit: the first outstanding one, else past the last
    /// received.
    fn position(&self) -> i64 {
        self.outstanding.first().copied().unwrap_or(self.high)
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<Item>,
    unconfirmed: BTreeMap<u64, Item>,
    /// Share groups: settled records for the reader to acknowledge.
    settled: Vec<(Item, Outcome)>,
    trackers: HashMap<Part, Tracker>,
    generations: HashMap<Part, u64>,
    next_id: u64,
    fatal: Option<String>,
}

pub struct Inbox {
    state: Mutex<State>,
    /// Records to take.
    ready: Notify,
    /// Records settled (or room made).
    changed: Notify,
    share: bool,
}

impl Inbox {
    pub fn new(share: bool) -> Inbox {
        Inbox {
            state: Mutex::new(State::default()),
            ready: Notify::new(),
            changed: Notify::new(),
            share,
        }
    }

    /// Records received and not settled.
    pub fn held(&self) -> usize {
        let s = self.state.lock();
        s.queue.len() + s.unconfirmed.len()
    }

    /// Records received (in order).
    pub fn push(&self, records: Vec<ConsumerRecord>) {
        if records.is_empty() {
            return;
        }
        let mut s = self.state.lock();
        for record in records {
            s.next_id += 1;
            let id = s.next_id;
            let part = (record.topic.clone(), record.partition);
            let generation = s.generations.get(&part).copied().unwrap_or(0);
            if !self.share {
                // Read from its committed offset (or later): nothing to
                // commit until it moves past its first record.
                let t = s.trackers.entry(part).or_insert_with(|| Tracker {
                    committed: record.offset,
                    ..Tracker::default()
                });
                t.outstanding.insert(record.offset);
                t.high = t.high.max(record.offset + 1);
            }
            s.queue.push_back(Item {
                id,
                record,
                generation,
            });
        }
        drop(s);
        self.ready.notify_one();
    }

    /// The next record to send (kept as unconfirmed until settled); an
    /// error once the consumer gave up for good.
    pub async fn next(&self) -> Result<Item, String> {
        loop {
            let ready = self.ready.notified();
            {
                let mut s = self.state.lock();
                if let Some(f) = &s.fatal {
                    return Err(f.clone());
                }
                if let Some(item) = s.queue.pop_front() {
                    s.unconfirmed.insert(item.id, item.clone());
                    return Ok(item);
                }
            }
            ready.await;
        }
    }

    /// A record's event ended.
    pub fn settle(&self, id: u64, outcome: Outcome) {
        let mut s = self.state.lock();
        let Some(item) = s.unconfirmed.remove(&id) else {
            return;
        };
        let part = item.part();
        if s.generations.get(&part).copied().unwrap_or(0) != item.generation {
            return;
        }
        if self.share {
            s.settled.push((item, outcome));
        } else if let Some(t) = s.trackers.get_mut(&part) {
            t.outstanding.remove(&item.record.offset);
        }
        drop(s);
        self.changed.notify_one();
    }

    /// A new run: what the last one took and didn't settle is sent again
    /// first (share groups: handed back to the group instead).
    pub fn requeue_unconfirmed(&self) {
        let mut s = self.state.lock();
        let items = std::mem::take(&mut s.unconfirmed);
        let current = |s: &State, i: &Item| s.generations.get(&i.part()).copied().unwrap_or(0);
        let mut back = vec![];
        for (_, item) in items {
            if current(&s, &item) != item.generation {
                continue;
            }
            if self.share {
                s.settled.push((item, Outcome::Release));
            } else {
                back.push(item);
            }
        }
        for item in back.into_iter().rev() {
            s.queue.push_front(item);
        }
        drop(s);
        self.changed.notify_one();
        self.ready.notify_one();
    }

    /// Share groups: the records settled since the last call.
    pub fn take_settled(&self) -> Vec<(Item, Outcome)> {
        std::mem::take(&mut self.state.lock().settled)
    }

    /// Waits until something settles (or room is made).
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    /// The offsets to commit: partitions that moved past their last commit.
    pub fn commits(&self) -> Vec<(Part, i64)> {
        let s = self.state.lock();
        s.trackers
            .iter()
            .filter(|(_, t)| t.high > 0 && t.position() > t.committed)
            .map(|(p, t)| (p.clone(), t.position()))
            .collect()
    }

    /// The commits went through.
    pub fn committed(&self, done: &[(Part, i64)]) {
        let mut s = self.state.lock();
        for (p, o) in done {
            if let Some(t) = s.trackers.get_mut(p) {
                t.committed = t.committed.max(*o);
            }
        }
    }

    /// Partitions taken away: a new generation each, their waiting records
    /// dropped; returns where each was (to commit, when the loss was clean).
    pub fn revoke(&self, parts: &[Part]) -> Vec<(Part, i64)> {
        let mut s = self.state.lock();
        let mut positions = vec![];
        for p in parts {
            *s.generations.entry(p.clone()).or_default() += 1;
            if let Some(t) = s.trackers.remove(p)
                && t.high > 0
                && t.position() > t.committed
            {
                positions.push((p.clone(), t.position()));
            }
        }
        s.queue.retain(|i| !parts.contains(&i.part()));
        drop(s);
        self.changed.notify_one();
        positions
    }

    /// Every partition taken away (a new session): nothing committed.
    pub fn reset(&self) {
        let parts: Vec<Part> = {
            let s = self.state.lock();
            let mut parts: Vec<Part> = s.trackers.keys().cloned().collect();
            parts.extend(s.queue.iter().map(Item::part));
            parts.extend(s.unconfirmed.values().map(Item::part));
            parts.sort_unstable();
            parts.dedup();
            parts
        };
        self.revoke(&parts);
        let mut s = self.state.lock();
        s.settled.clear();
    }

    /// The consumer gave up for good: runs fail with `message`.
    pub fn fail(&self, message: String) {
        self.state.lock().fatal = Some(message);
        self.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(partition: i32, offset: i64) -> ConsumerRecord {
        ConsumerRecord::new("t", partition, offset, None, None)
    }

    fn part(p: i32) -> Part {
        (Arc::from("t"), p)
    }

    #[tokio::test]
    async fn commits_follow_the_oldest_outstanding_record() {
        let inbox = Inbox::new(false);
        inbox.push(vec![record(0, 5), record(0, 6), record(0, 7), record(1, 0)]);
        let a = inbox.next().await.unwrap();
        let b = inbox.next().await.unwrap();
        let c = inbox.next().await.unwrap();
        inbox.settle(b.id, Outcome::Done);
        inbox.settle(c.id, Outcome::Refused);
        assert!(inbox.commits().is_empty(), "offset 5 is still out");
        inbox.settle(a.id, Outcome::Done);
        assert_eq!(inbox.commits(), [(part(0), 8)]);
        inbox.committed(&[(part(0), 8)]);
        assert!(inbox.commits().is_empty());
        assert_eq!(inbox.held(), 1);
    }

    #[tokio::test]
    async fn a_new_run_sends_the_unconfirmed_again_first() {
        let inbox = Inbox::new(false);
        inbox.push(vec![record(0, 1), record(0, 2), record(0, 3)]);
        let a = inbox.next().await.unwrap();
        let b = inbox.next().await.unwrap();
        inbox.requeue_unconfirmed();
        assert_eq!(inbox.next().await.unwrap().id, a.id);
        assert_eq!(inbox.next().await.unwrap().id, b.id);
        assert_eq!(inbox.next().await.unwrap().record.offset, 3);
    }

    #[tokio::test]
    async fn a_revoked_partition_forgets_its_records() {
        let inbox = Inbox::new(false);
        inbox.push(vec![record(0, 1), record(0, 2), record(1, 9)]);
        let a = inbox.next().await.unwrap();
        inbox.settle(a.id, Outcome::Done);
        let b = inbox.next().await.unwrap();
        assert_eq!(inbox.revoke(&[part(0)]), [(part(0), 2)]);
        inbox.settle(b.id, Outcome::Done);
        assert!(inbox.commits().is_empty());
        inbox.requeue_unconfirmed();
        assert_eq!(inbox.next().await.unwrap().record.partition, 1);
        assert_eq!(inbox.held(), 1);
    }

    #[tokio::test]
    async fn share_groups_hand_records_back() {
        let inbox = Inbox::new(true);
        inbox.push(vec![record(0, 1), record(0, 2)]);
        let a = inbox.next().await.unwrap();
        let _b = inbox.next().await.unwrap();
        inbox.settle(a.id, Outcome::Refused);
        inbox.requeue_unconfirmed();
        let settled: Vec<_> = inbox
            .take_settled()
            .into_iter()
            .map(|(i, o)| (i.record.offset, o))
            .collect();
        assert_eq!(settled, [(1, Outcome::Refused), (2, Outcome::Release)]);
        assert!(inbox.commits().is_empty());
    }

    #[tokio::test]
    async fn a_failure_ends_the_runs() {
        let inbox = Inbox::new(false);
        inbox.fail("no share groups".into());
        assert_eq!(inbox.next().await.unwrap_err(), "no share groups");
    }
}
