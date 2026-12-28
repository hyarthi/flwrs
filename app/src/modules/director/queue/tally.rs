//! A queue's events counted by slot (a partitioned scene's), so a handover
//! can wait until the slots it hands over have nothing left here.
//!
//! An event is counted when it's pushed (before, so a fast delivery can't
//! uncount it first; a push that doesn't queue it takes it back), and
//! uncounted when its in-memory item is dropped for good: delivered,
//! dead-lettered, evicted, purged or closed. Items read back from disk carry
//! a mark without counting again; events waiting on disk stay counted.
//! Durable rows a queue adopted at its start weren't counted, so their
//! deliveries never take a count below zero; rows taken over with a slot
//! are (`add_stored`). Rows `drop_oldest` evicts
//! from disk stay counted (a handover then waits for its timeout).

use crate::modules::hub::wire::DataEvent;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
pub(crate) struct SlotTally {
    /// The scene's slot count; 0: nothing is counted.
    slots: AtomicU32,
    /// Counts of the current generation.
    counts: Mutex<HashMap<u32, i64>>,
    /// Bumped by a reset: marks of an earlier one count for nothing.
    generation: AtomicU64,
    /// A count went down (or the counts were reset).
    changed: Notify,
}

/// An in-memory item's share of its slot's count: uncounted when dropped.
pub(crate) struct Mark {
    tally: Arc<SlotTally>,
    slot: u32,
    generation: u64,
}

impl Drop for Mark {
    fn drop(&mut self) {
        if self.tally.generation.load(Ordering::Acquire) == self.generation {
            self.tally.add(self.slot, -1);
        }
    }
}

impl SlotTally {
    /// Counts by `slots` from now on (0: stops counting); starts over.
    pub(crate) fn track(&self, slots: u32) {
        if self.slots.swap(slots, Ordering::AcqRel) != slots {
            self.reset();
        }
    }

    /// Forgets every count (a purge): marks taken before count for nothing.
    pub(crate) fn reset(&self) {
        let mut counts = self.counts.lock();
        self.generation.fetch_add(1, Ordering::AcqRel);
        counts.clear();
        drop(counts);
        self.changed.notify_waiters();
    }

    fn slot_of(&self, event: &DataEvent) -> Option<u32> {
        let slots = self.slots.load(Ordering::Acquire);
        (slots > 0).then(|| {
            let hash = event
                .metadata
                .as_ref()
                .and_then(|m| m.partition_hash)
                .unwrap_or(0);
            (hash % u64::from(slots)) as u32
        })
    }

    fn add(&self, slot: u32, by: i64) {
        let mut counts = self.counts.lock();
        let n = counts.entry(slot).or_insert(0);
        *n = (*n + by).max(0);
        if *n == 0 {
            counts.remove(&slot);
        }
        drop(counts);
        if by < 0 {
            self.changed.notify_waiters();
        }
    }

    /// Counts `event` before it's pushed; the returned undo takes it back
    /// if the push doesn't queue it.
    pub(crate) fn count(&self, event: &DataEvent) -> Option<u32> {
        let slot = self.slot_of(event)?;
        self.add(slot, 1);
        Some(slot)
    }

    /// Counts `n` events of `slot` stored before (rows a queue took over
    /// with a slot).
    pub(crate) fn add_stored(&self, slot: u32, n: u64) {
        if self.slots.load(Ordering::Acquire) > 0 && n > 0 {
            self.add(slot, i64::try_from(n).unwrap_or(i64::MAX));
        }
    }

    /// Takes back a count (the push didn't queue the event).
    pub(crate) fn uncount(&self, slot: u32) {
        self.add(slot, -1);
    }

    /// The mark an in-memory item of `event` carries (its event counted
    /// already).
    pub(crate) fn mark(self: &Arc<Self>, event: &DataEvent) -> Option<Mark> {
        let slot = self.slot_of(event)?;
        Some(Mark {
            tally: self.clone(),
            slot,
            generation: self.generation.load(Ordering::Acquire),
        })
    }

    /// Every slot's events still here.
    pub(crate) fn counts(&self) -> Vec<(u32, u64)> {
        self.counts
            .lock()
            .iter()
            .map(|(slot, n)| (*slot, u64::try_from(*n).unwrap_or(0)))
            .collect()
    }

    /// The events of slots `which` picks still here.
    pub(crate) fn pending(&self, which: impl Fn(u32) -> bool) -> i64 {
        self.counts
            .lock()
            .iter()
            .filter(|(slot, _)| which(**slot))
            .map(|(_, n)| *n)
            .sum()
    }

    /// Waits until `which`'s slots have nothing left here (`true`), or until
    /// `deadline` (`false`).
    pub(crate) async fn drained(
        &self,
        which: impl Fn(u32) -> bool,
        deadline: tokio::time::Instant,
    ) -> bool {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.pending(&which) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return self.pending(&which) == 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::protocol::EventMetadata;

    fn event(hash: u64) -> DataEvent {
        DataEvent {
            body: Default::default(),
            metadata: Some(EventMetadata {
                partition_hash: Some(hash),
                ..Default::default()
            }),
            attempt: 1,
            blob: false,
        }
    }

    #[tokio::test]
    async fn counts_until_the_marks_go() {
        let tally = Arc::new(SlotTally::default());
        assert_eq!(tally.count(&event(5)), None, "not tracking yet");
        tally.track(4);
        let slot = tally.count(&event(5)).unwrap();
        assert_eq!(slot, 1);
        let mark = tally.mark(&event(5)).unwrap();
        tally.count(&event(2));
        tally.uncount(2); // not queued after all
        assert_eq!(tally.pending(|s| s == 1), 1);
        assert_eq!(tally.pending(|_| true), 1);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
        assert!(!tally.drained(|s| s == 1, deadline).await);
        let waiting = {
            let tally = tally.clone();
            tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                tally.drained(|s| s == 1, deadline).await
            })
        };
        drop(mark);
        assert!(waiting.await.unwrap());
        // A mark without a count (an adopted row) never goes below zero.
        drop(tally.mark(&event(9)).unwrap());
        assert_eq!(tally.pending(|_| true), 0);
        // A reset: earlier marks count for nothing.
        tally.count(&event(3));
        let old = tally.mark(&event(3)).unwrap();
        tally.reset();
        tally.count(&event(3));
        drop(old);
        assert_eq!(tally.pending(|s| s == 3), 1);
    }
}
