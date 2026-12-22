//! Credit for sending events (capability `CREDITS`), handed out in order.
//!
//! Senders that find no credit wait in a queue; a grant from the hub goes to
//! the longest-waiting ones first, one credit each, reserved for them, so a
//! newcomer can't take it from a sender that was woken for it (only when
//! nobody waits does a sender take free credit at once). A reserved credit
//! that isn't used (the sender gave up, or its write failed before the
//! event went out) passes to the next waiter, or back to the pool.
//!
//! With `CREDIT_BYTES` there's a byte balance too: a sender also needs it
//! positive, and its event's body length comes off it when it's handed the
//! credit (so the balance may go negative: one event may overdraw it). The
//! waiters are served in order: one that can't go yet holds up those behind.
//!
//! The state is per connection: a new connection starts from zero, and the
//! senders still waiting are woken to look again.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::oneshot;

#[derive(Default)]
struct State {
    /// The connection the credit belongs to (0: none).
    conn: u64,
    /// Whether the hub enabled `CREDITS` on it.
    enabled: bool,
    available: u64,
    /// With `CREDIT_BYTES`: the byte balance (may be negative).
    bytes: Option<i64>,
    /// Each waiter with its event's body length.
    waiting: VecDeque<(oneshot::Sender<Grant>, u64)>,
}

impl State {
    /// Whether a sender may be handed credit now (event credit, and a
    /// positive byte balance when bytes are counted).
    fn may_send(&self) -> bool {
        self.available > 0 && self.bytes.is_none_or(|b| b > 0)
    }

    /// Takes the credit for an event of `size` body bytes.
    fn take(&mut self, size: u64) {
        self.available -= 1;
        if let Some(b) = &mut self.bytes {
            *b = b.saturating_sub(i64::try_from(size).unwrap_or(i64::MAX));
        }
    }

    /// Gives back the credit of an event of `size` body bytes.
    fn give_back(&mut self, size: u64) {
        self.available += 1;
        if let Some(b) = &mut self.bytes {
            *b = b.saturating_add(i64::try_from(size).unwrap_or(i64::MAX));
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Credits(Arc<Mutex<State>>);

/// The right to send one event on connection `conn`. Dropped unused, its
/// credit goes to the next waiter (or back).
pub(crate) struct Grant {
    credits: Option<Credits>,
    pub(crate) conn: u64,
    /// The body bytes taken with it.
    size: u64,
}

impl Grant {
    /// The event went out: the credit is spent.
    pub(crate) fn spend(mut self) {
        self.credits = None;
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        if let Some(credits) = self.credits.take() {
            let mut state = credits.0.lock();
            if state.conn == self.conn && state.enabled {
                state.give_back(self.size);
                credits.hand_out(&mut state);
            }
        }
    }
}

/// What [`Credits::try_acquire`] found.
pub(crate) enum Acquire {
    Granted(Grant),
    /// Wait for this (an error: the connection changed; look again).
    Wait(oneshot::Receiver<Grant>),
}

impl Credits {
    /// Passes available credit to waiters, longest-waiting first.
    fn hand_out(&self, state: &mut State) {
        while state.may_send() {
            let Some((tx, size)) = state.waiting.pop_front() else {
                return;
            };
            state.take(size);
            let grant = Grant {
                credits: Some(self.clone()),
                conn: state.conn,
                size,
            };
            if let Err(mut unwanted) = tx.send(grant) {
                // That waiter is gone: the credit stays here (no recursion).
                unwanted.credits = None;
                state.give_back(size);
            }
        }
    }

    /// A connection's start (`enabled` once the hub has answered; `bytes`:
    /// with `CREDIT_BYTES` too), or none (`conn` 0). Waiting senders are
    /// woken to look again.
    pub(crate) fn reset(&self, conn: u64, enabled: bool, bytes: bool) {
        let mut state = self.0.lock();
        *state = State {
            conn,
            enabled,
            bytes: (enabled && bytes).then_some(0),
            ..State::default()
        };
    }

    /// Credit from the hub for connection `conn`: events, and bytes (counted
    /// only with `CREDIT_BYTES`).
    pub(crate) fn add(&self, conn: u64, events: u32, bytes: u64) {
        let mut state = self.0.lock();
        if state.conn == conn && state.enabled {
            state.available = state.available.saturating_add(u64::from(events));
            if let Some(b) = &mut state.bytes {
                *b = b.saturating_add(i64::try_from(bytes).unwrap_or(i64::MAX));
            }
            self.hand_out(&mut state);
        }
    }

    /// Credit for connection `conn` to send an event of `size` body bytes
    /// now, or a place in the queue.
    pub(crate) fn try_acquire(&self, conn: u64, size: u64) -> Acquire {
        let mut state = self.0.lock();
        if state.conn != conn || !state.enabled {
            // No flow control (or a stale connection: the caller checks it).
            return Acquire::Granted(Grant {
                credits: None,
                conn,
                size,
            });
        }
        if state.may_send() && state.waiting.is_empty() {
            state.take(size);
            return Acquire::Granted(Grant {
                credits: Some(self.clone()),
                conn,
                size,
            });
        }
        let (tx, rx) = oneshot::channel();
        state.waiting.push_back((tx, size));
        Acquire::Wait(rx)
    }

    /// Whether a send would go out now without waiting.
    pub(crate) fn would_send(&self, conn: u64) -> bool {
        let state = self.0.lock();
        state.conn != conn || !state.enabled || (state.may_send() && state.waiting.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn granted(a: Acquire) -> Grant {
        match a {
            Acquire::Granted(g) => g,
            Acquire::Wait(_) => panic!("expected credit"),
        }
    }

    fn waiting(a: Acquire) -> oneshot::Receiver<Grant> {
        match a {
            Acquire::Wait(rx) => rx,
            Acquire::Granted(_) => panic!("expected to wait"),
        }
    }

    #[test]
    fn grants_go_to_the_longest_waiting_first() {
        let c = Credits::default();
        c.reset(1, true, false);
        let mut first = waiting(c.try_acquire(1, 0));
        let mut second = waiting(c.try_acquire(1, 0));
        let mut third = waiting(c.try_acquire(1, 0));
        c.add(1, 2, 0);
        first.try_recv().unwrap().spend();
        second.try_recv().unwrap().spend();
        assert!(third.try_recv().is_err(), "no credit left for the third");
        // A newcomer can't jump the queue, even with credit available to the queue.
        c.add(1, 1, 0);
        assert!(matches!(c.try_acquire(1, 0), Acquire::Wait(_)));
        third.try_recv().unwrap().spend();
    }

    #[test]
    fn unused_credit_passes_on_and_gone_waiters_are_skipped() {
        let c = Credits::default();
        c.reset(1, true, false);
        let gone = waiting(c.try_acquire(1, 0));
        let mut next = waiting(c.try_acquire(1, 0));
        drop(gone);
        c.add(1, 1, 0);
        // The gone waiter is skipped; the next one gets the credit.
        let grant = next.try_recv().unwrap();
        let mut after = waiting(c.try_acquire(1, 0));
        // Dropped unused (e.g. a timeout after it was woken): to the next one.
        drop(grant);
        let grant = after.try_recv().unwrap();
        drop(grant);
        // Nobody waiting: back to the pool, and taken at once.
        assert!(c.would_send(1));
        granted(c.try_acquire(1, 0)).spend();
        assert!(!c.would_send(1));
    }

    #[test]
    fn a_new_connection_starts_over() {
        let c = Credits::default();
        c.reset(1, true, false);
        c.add(1, 5, 0);
        let mut rx = {
            let _ = granted(c.try_acquire(1, 0));
            c.reset(2, true, false);
            waiting(c.try_acquire(2, 0))
        };
        // Credit for the old connection is ignored.
        c.add(1, 3, 0);
        assert!(rx.try_recv().is_err());
        // Waiters of the old connection see their channel close.
        c.reset(3, false, false);
        assert!(rx.try_recv().is_err());
        // Without CREDITS, everything goes at once.
        granted(c.try_acquire(3, 0)).spend();
    }

    #[test]
    fn byte_credit_may_be_overdrawn_by_one_event() {
        let c = Credits::default();
        c.reset(1, true, true);
        // Event credit alone isn't enough.
        c.add(1, 10, 0);
        assert!(!c.would_send(1));
        let mut big = waiting(c.try_acquire(1, 500));
        let mut small = waiting(c.try_acquire(1, 10));
        // A positive balance lets the first go, larger than it.
        c.add(1, 0, 100);
        big.try_recv().unwrap().spend();
        // Overdrawn: the next waits for bytes.
        assert!(small.try_recv().is_err());
        c.add(1, 0, 400);
        assert!(small.try_recv().is_err(), "the balance is 0, not positive");
        c.add(1, 0, 1);
        small.try_recv().unwrap().spend();
    }

    #[test]
    fn unused_byte_credit_comes_back() {
        let c = Credits::default();
        c.reset(1, true, true);
        c.add(1, 2, 100);
        drop(granted(c.try_acquire(1, 1000)));
        // Given back whole: the next may go.
        granted(c.try_acquire(1, 60)).spend();
        granted(c.try_acquire(1, 60)).spend();
        assert!(!c.would_send(1), "no event credit left");
        c.add(1, 1, 0);
        assert!(!c.would_send(1), "-20 bytes");
    }
}
