//! Credit given to producers (capability `CREDITS`, and with `CREDIT_BYTES`
//! a byte balance next to it): what each connection was granted, what it
//! used, and what came back to be granted again.
//!
//! Event credit returns as the director finishes routing events; it goes
//! back to the producer in batches (a quarter of the window, or at once when
//! the producer has none left). Byte credit works the same way, by the body
//! length of each event, with one difference: grants are held back while the
//! hub is short of room ([`ByteBudget`]) from producers holding more than an
//! even share of it. A held producer always has events of its own in flight
//! (else it would have balance left to send with), so its own returns bring
//! the grant up again: nothing waits for good.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Event credit of one connection.
pub(super) struct Credits {
    pub window: u64,
    granted: AtomicU64,
    received: AtomicU64,
    /// Returned by the director, not yet granted again.
    pending: AtomicU64,
    /// With `CREDIT_BYTES`.
    pub bytes: Option<ByteCredit>,
}

impl Credits {
    /// A connection's credit: `window` events granted at the start.
    pub fn new(window: u64, bytes: Option<ByteCredit>) -> Self {
        Self {
            window,
            granted: AtomicU64::new(window),
            received: AtomicU64::new(0),
            pending: AtomicU64::new(0),
            bytes,
        }
    }

    /// An event of `size` body bytes arrived with seq `seq`. An error when
    /// the producer had no credit for it.
    pub fn received(&self, seq: u64, size: u64) -> Result<(), String> {
        let received = self.received.fetch_add(1, Ordering::AcqRel) + 1;
        if received > self.granted.load(Ordering::Acquire) {
            return Err("event sent without credit".into());
        }
        match &self.bytes {
            Some(bytes) => bytes.received(seq, size),
            None => Ok(()),
        }
    }

    /// Event `seq` was routed: its credit comes back. Returns what to grant
    /// now (events, bytes), if anything.
    pub fn returned(&self, seq: u64) -> Option<(u32, u64)> {
        self.pending.fetch_add(1, Ordering::AcqRel);
        let events = self.take_grant();
        let bytes = self.bytes.as_ref().and_then(|b| b.returned(seq));
        (events.is_some() || bytes.is_some()).then(|| (events.unwrap_or(0), bytes.unwrap_or(0)))
    }

    /// Event credit to grant now, if any: when a quarter of the window has
    /// come back, or the producer has none left.
    pub(super) fn take_grant(&self) -> Option<u32> {
        let pending = self.pending.load(Ordering::Acquire);
        let balance = self
            .granted
            .load(Ordering::Acquire)
            .saturating_sub(self.received.load(Ordering::Acquire));
        if pending == 0 || (pending < (self.window / 4).max(1) && balance > 0) {
            return None;
        }
        let n = self.pending.swap(0, Ordering::AcqRel);
        self.granted.fetch_add(n, Ordering::AcqRel);
        u32::try_from(n).ok()
    }

    #[cfg(test)]
    pub(super) fn test_set(&self, pending: u64, received: u64) {
        self.pending.store(pending, Ordering::Release);
        self.received.store(received, Ordering::Release);
    }
}

/// The room the hub has for byte grants, shared by every producer with
/// `CREDIT_BYTES`: `[hub] max_inflight_bytes`, less what node queues hold.
pub(crate) struct ByteBudget {
    total: u64,
    /// Bytes granted to producers and not back yet, all of them together.
    outstanding: AtomicU64,
    /// Producers counting bytes.
    producers: AtomicU64,
    /// What the node queues hold of the same budget (set by the director).
    queued: OnceLock<Box<dyn Fn() -> u64 + Send + Sync>>,
}

impl ByteBudget {
    pub fn new(total: u64) -> Arc<Self> {
        Arc::new(Self {
            total,
            outstanding: AtomicU64::new(0),
            producers: AtomicU64::new(0),
            queued: OnceLock::new(),
        })
    }

    /// How the director's queues report what they hold.
    pub fn set_queued(&self, queued: impl Fn() -> u64 + Send + Sync + 'static) {
        let _ = self.queued.set(Box::new(queued));
    }

    /// Whether a producer holding `holds` bytes may be granted `more`.
    fn allows(&self, holds: u64, more: u64) -> bool {
        let queued = self.queued.get().map_or(0, |f| f());
        let outstanding = self.outstanding.load(Ordering::Acquire);
        if queued.saturating_add(outstanding).saturating_add(more) <= self.total {
            return true;
        }
        // Short of room: an even share each.
        let producers = self.producers.load(Ordering::Acquire).max(1);
        holds <= self.total / producers
    }

    /// Bytes granted and not back, every producer's.
    #[cfg(test)]
    pub fn outstanding(&self) -> u64 {
        self.outstanding.load(Ordering::Acquire)
    }
}

/// Byte credit of one connection.
pub(super) struct ByteCredit {
    pub window: u64,
    budget: Arc<ByteBudget>,
    state: Mutex<ByteState>,
}

#[derive(Default)]
struct ByteState {
    granted: u64,
    received: u64,
    /// Received and back from the director.
    returned: u64,
    /// Returned, not yet granted again.
    pending: u64,
    /// Body length of each event not back yet, by seq.
    sizes: HashMap<u64, u64>,
}

impl ByteCredit {
    /// A connection's byte credit: `window` granted at the start (always:
    /// any legal event must be able to go).
    pub fn new(window: u64, budget: Arc<ByteBudget>) -> Self {
        budget.producers.fetch_add(1, Ordering::AcqRel);
        budget.outstanding.fetch_add(window, Ordering::AcqRel);
        Self {
            window,
            budget,
            state: Mutex::new(ByteState {
                granted: window,
                ..ByteState::default()
            }),
        }
    }

    fn received(&self, seq: u64, size: u64) -> Result<(), String> {
        let mut state = self.state.lock();
        if state.granted <= state.received {
            return Err(format!(
                "event sent with a byte balance of {}",
                i128::from(state.granted) - i128::from(state.received)
            ));
        }
        state.received = state.received.saturating_add(size);
        state.sizes.insert(seq, size);
        Ok(())
    }

    /// Bytes to grant now, if any.
    fn returned(&self, seq: u64) -> Option<u64> {
        let mut state = self.state.lock();
        let size = state.sizes.remove(&seq).unwrap_or(0);
        state.returned = state.returned.saturating_add(size);
        state.pending = state.pending.saturating_add(size);
        self.budget.outstanding.fetch_sub(
            size.min(self.budget.outstanding.load(Ordering::Acquire)),
            Ordering::AcqRel,
        );
        let n = state.pending;
        let has_balance = state.granted > state.received;
        if n == 0 || (n < (self.window / 4).max(1) && has_balance) {
            return None;
        }
        let holds = state.granted - state.returned;
        if !self.budget.allows(holds, n) {
            return None;
        }
        state.pending = 0;
        state.granted = state.granted.saturating_add(n);
        self.budget.outstanding.fetch_add(n, Ordering::AcqRel);
        Some(n)
    }
}

impl Drop for ByteCredit {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        let holds = state.granted.saturating_sub(state.returned);
        let outstanding = &self.budget.outstanding;
        outstanding.fetch_sub(
            holds.min(outstanding.load(Ordering::Acquire)),
            Ordering::AcqRel,
        );
        self.budget.producers.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_byte_balance_may_be_overdrawn_once() {
        let budget = ByteBudget::new(1 << 30);
        let c = Credits::new(10, Some(ByteCredit::new(100, budget)));
        c.received(1, 250).unwrap();
        assert!(c.received(2, 1).is_err(), "-150: nothing more");
    }

    #[test]
    fn bytes_come_back_in_batches() {
        let budget = ByteBudget::new(1 << 30);
        let c = Credits::new(100, Some(ByteCredit::new(1000, budget.clone())));
        c.received(1, 100).unwrap();
        c.received(2, 200).unwrap();
        // Less than a quarter back, balance left: nothing yet.
        assert_eq!(c.returned(1), None);
        assert_eq!(c.returned(2), Some((0, 300)));
        assert_eq!(budget.outstanding(), 1000);
    }

    #[test]
    fn short_of_room_the_largest_holder_waits() {
        let budget = ByteBudget::new(1000);
        budget.set_queued(|| 300);
        let big = Credits::new(100, Some(ByteCredit::new(900, budget.clone())));
        let small = Credits::new(100, Some(ByteCredit::new(100, budget.clone())));
        for seq in 1..=3 {
            big.received(seq, 300).unwrap();
        }
        small.received(1, 100).unwrap();
        // Short of room, and the big one holds 600, over an even share
        // (500): held back.
        assert_eq!(big.returned(1), None);
        // The small one is under its share: granted.
        assert_eq!(small.returned(1), Some((0, 100)));
        // The big one's next return brings it under its share: everything
        // that came back goes.
        assert_eq!(big.returned(2), Some((0, 600)));
    }

    #[test]
    fn a_closed_connection_gives_its_bytes_back() {
        let budget = ByteBudget::new(1 << 20);
        let c = ByteCredit::new(4096, budget.clone());
        assert_eq!(budget.outstanding(), 4096);
        drop(c);
        assert_eq!(budget.outstanding(), 0);
        assert_eq!(budget.producers.load(Ordering::Acquire), 0);
    }
}
