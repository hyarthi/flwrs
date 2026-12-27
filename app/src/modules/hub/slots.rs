//! The slots of a scene this instance holds, as the hub uses them: claims
//! sent to plugins offering `SLOTS`, the slot and epoch stamped on events to
//! them, and the check of their state requests. The director owns the set
//! (it claims what it takes over and releases what it hands over); every
//! node of the scene shares it.
//!
//! A scene that isn't partitioned holds its one slot, 0.

use flwrs_plugin::plugin::frame::encode_message;
use flwrs_plugin::schema::protocol::{SlotClaim, SlotRange as WireRange, SlotRelease};
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::{Notify, watch};

/// Slots held: each with the epoch it's held at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Held {
    /// The scene's slot count (0: nothing held yet).
    pub slots: u32,
    pub epochs: BTreeMap<u32, u64>,
    /// Held slots being handed over: plugins are asked to release them
    /// (and never claim them again), events and state requests of theirs
    /// still go through until they're released.
    pub releasing: BTreeSet<u32>,
}

impl Held {
    pub(crate) fn holds(&self, slot: u32) -> bool {
        self.epochs.contains_key(&slot)
    }

    pub(crate) fn epoch(&self, slot: u32) -> Option<u64> {
        self.epochs.get(&slot).copied()
    }

    /// The slot of a key's hash (slot 0 without a hash, or before any claim).
    pub(crate) fn slot_of(&self, hash: Option<u64>) -> u32 {
        match (hash, self.slots) {
            (Some(hash), slots) if slots > 0 => (hash % u64::from(slots)) as u32,
            _ => 0,
        }
    }

    /// `SlotClaim`s for the held slots not in `sent`: one per epoch, in
    /// ranges.
    pub(crate) fn claims_beyond(&self, sent: &Held) -> Vec<SlotClaim> {
        let mut by_epoch: BTreeMap<u64, Vec<WireRange>> = BTreeMap::new();
        for (&slot, &epoch) in &self.epochs {
            if sent.epoch(slot) == Some(epoch) || self.releasing.contains(&slot) {
                continue;
            }
            let ranges = by_epoch.entry(epoch).or_default();
            match ranges.last_mut() {
                Some(last) if last.to == slot => last.to = slot + 1,
                _ => ranges.push(WireRange {
                    from: slot,
                    to: slot + 1,
                }),
            }
        }
        by_epoch
            .into_iter()
            .map(|(epoch, ranges)| SlotClaim {
                slots: self.slots,
                ranges,
                epoch,
                key: vec![],
                ..Default::default()
            })
            .collect()
    }

    fn remove(&mut self, from: u32, to: u32) {
        self.epochs.retain(|slot, _| !(from..to).contains(slot));
        self.releasing.retain(|slot| !(from..to).contains(slot));
    }
}

/// A scene's held slots; cheap to clone, shared by its nodes' expectations.
#[derive(Clone, Debug)]
pub(crate) struct SceneSlots {
    held: Arc<watch::Sender<Held>>,
}

impl Default for SceneSlots {
    fn default() -> Self {
        Self::new()
    }
}

impl SceneSlots {
    pub(crate) fn new() -> Self {
        Self {
            held: Arc::new(watch::channel(Held::default()).0),
        }
    }

    /// Holds `from..to` of `slots` at `epoch` (a claim, or a new epoch for
    /// slots held already).
    pub(crate) fn claim(&self, slots: u32, from: u32, to: u32, epoch: u64) {
        self.held.send_if_modified(|held| {
            let before = held.clone();
            if held.slots != slots {
                // Another slot count: what was held before is another
                // scene's layout.
                held.epochs.clear();
                held.releasing.clear();
                held.slots = slots;
            }
            for slot in from..to.min(slots) {
                held.epochs.insert(slot, epoch);
                held.releasing.remove(&slot);
            }
            *held != before
        });
    }

    /// Starts handing `from..to` over: plugins are asked to release them.
    pub(crate) fn start_release(&self, from: u32, to: u32) {
        self.held.send_if_modified(|held| {
            let n = held.releasing.len();
            let releasing: Vec<u32> = held.epochs.range(from..to).map(|(s, _)| *s).collect();
            held.releasing.extend(releasing);
            held.releasing.len() != n
        });
    }

    /// Whether `slot` is held now (releasing ones too).
    pub(crate) fn holds(&self, slot: u32) -> bool {
        self.held.borrow().holds(slot)
    }

    /// The slot of a key's hash and the epoch it's held at (0: not held).
    pub(crate) fn stamp(&self, hash: Option<u64>) -> (u32, u64) {
        let held = self.held.borrow();
        let slot = held.slot_of(hash);
        (slot, held.epoch(slot).unwrap_or(0))
    }

    /// No longer holds `from..to`.
    pub(crate) fn release(&self, from: u32, to: u32) {
        self.held.send_if_modified(|held| {
            let n = held.epochs.len();
            held.remove(from, to);
            held.epochs.len() != n
        });
    }

    pub(crate) fn held(&self) -> Held {
        self.held.borrow().clone()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Held> {
        self.held.subscribe()
    }
}

/// Ranges of consecutive slots.
fn ranges(slots: impl IntoIterator<Item = u32>) -> Vec<WireRange> {
    let mut out: Vec<WireRange> = vec![];
    for slot in slots {
        match out.last_mut() {
            Some(last) if last.to == slot => last.to = slot + 1,
            _ => out.push(WireRange {
                from: slot,
                to: slot + 1,
            }),
        }
    }
    out
}

/// One connection's view of its scene's slots (a plugin with `SLOTS`):
/// what it was told it holds, and the releases it hasn't answered.
pub(crate) struct ConnSlots {
    pub scene: SceneSlots,
    /// The node's key in its claims, when it's to filter by slot.
    key: crate::modules::slots::Filter,
    state: Mutex<ConnState>,
    /// A release was answered.
    answered: Notify,
}

#[derive(Default)]
struct ConnState {
    /// Claimed to the plugin and not released.
    sent: Held,
    /// Releases sent and not answered: request id → their slots.
    outstanding: HashMap<u64, BTreeSet<u32>>,
    next_id: u64,
}

impl ConnSlots {
    pub(crate) fn new(scene: SceneSlots, key: crate::modules::slots::Filter) -> Self {
        Self {
            scene,
            key,
            state: Mutex::new(ConnState::default()),
            answered: Notify::new(),
        }
    }

    /// The frames that bring the plugin up to date (releases of slots no
    /// longer held or being handed over, then claims of new ones), taken as
    /// sent. The caller sends them before anything else it sends now, and
    /// sends events only after them, under the connection's seq lock.
    pub(crate) fn catch_up(&self) -> Vec<u8> {
        let held = self.scene.held.borrow().clone();
        let mut state = self.state.lock();
        let mut out = vec![];
        if state.sent.slots == held.slots {
            let going: BTreeSet<u32> = state
                .sent
                .epochs
                .keys()
                .copied()
                .filter(|s| !held.holds(*s) || held.releasing.contains(s))
                .collect();
            if !going.is_empty() {
                state.next_id += 1;
                let request_id = state.next_id;
                out.extend(encode_message(&SlotRelease {
                    request_id,
                    ranges: ranges(going.iter().copied()),
                }));
                state.sent.epochs.retain(|s, _| !going.contains(s));
                state.outstanding.insert(request_id, going);
            }
        } else {
            // Another slot count: the plugin starts over with the claims.
            state.sent = Held {
                slots: held.slots,
                ..Default::default()
            };
        }
        for mut claim in held.claims_beyond(&state.sent) {
            claim.key = self.key.fields.clone();
            claim.key_template = self.key.template.clone().unwrap_or_default();
            out.extend(encode_message(&claim));
        }
        for (&slot, &epoch) in &held.epochs {
            if !held.releasing.contains(&slot) {
                state.sent.epochs.insert(slot, epoch);
            }
        }
        out
    }

    /// The plugin answered release `request_id`.
    pub(crate) fn released(&self, request_id: u64) {
        if self.state.lock().outstanding.remove(&request_id).is_some() {
            self.answered.notify_waiters();
        }
    }

    /// Whether the plugin holds none of `from..to` (no claim of them stands,
    /// no release of them is unanswered).
    pub(crate) fn free_of(&self, from: u32, to: u32) -> bool {
        let state = self.state.lock();
        state.sent.epochs.range(from..to).next().is_none()
            && !state
                .outstanding
                .values()
                .any(|slots| slots.range(from..to).next().is_some())
    }

    /// Waits until [`ConnSlots::free_of`].
    pub(crate) async fn until_free_of(&self, from: u32, to: u32) {
        loop {
            let answered = self.answered.notified();
            tokio::pin!(answered);
            answered.as_mut().enable();
            if self.free_of(from, to) {
                return;
            }
            answered.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_group_by_epoch_and_skip_what_was_sent() {
        let slots = SceneSlots::new();
        slots.claim(8, 0, 3, 2);
        slots.claim(8, 5, 7, 4);
        let held = slots.held();
        assert_eq!(held.slot_of(Some(13)), 5);
        assert_eq!(held.slot_of(None), 0);
        let claims = held.claims_beyond(&Held::default());
        assert_eq!(claims.len(), 2);
        assert_eq!(
            (claims[0].epoch, claims[0].ranges.clone()),
            (2, vec![WireRange { from: 0, to: 3 }])
        );
        // Sent already: nothing; a new epoch for one: claimed again.
        assert!(held.claims_beyond(&held).is_empty());
        slots.claim(8, 1, 2, 9);
        let again = slots.held().claims_beyond(&held);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].ranges, vec![WireRange { from: 1, to: 2 }]);
        slots.release(0, 6);
        assert_eq!(slots.held().epochs.keys().copied().collect::<Vec<_>>(), [6]);
        // Another count: a fresh start.
        slots.claim(4, 0, 1, 1);
        assert_eq!(slots.held().epochs.len(), 1);
    }

    async fn frames(bytes: Vec<u8>) -> Vec<flwrs_plugin::plugin::frame::Frame> {
        let mut rest = &bytes[..];
        let mut out = vec![];
        while !rest.is_empty() {
            out.push(
                flwrs_plugin::plugin::frame::read_frame(&mut rest)
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        out
    }

    #[tokio::test]
    async fn a_connection_is_told_its_claims_and_releases() {
        use flwrs_plugin::schema::protocol::msg_code::Enum as MsgCode;
        let scene = SceneSlots::new();
        scene.claim(4, 0, 4, 7);
        let conn = Arc::new(ConnSlots::new(scene.clone(), Default::default()));
        let sent = frames(conn.catch_up()).await;
        assert_eq!(sent.len(), 1);
        let claim: SlotClaim = sent[0].decode().unwrap();
        assert_eq!((claim.slots, claim.epoch), (4, 7));
        assert!(conn.catch_up().is_empty(), "nothing new");
        assert!(!conn.free_of(2, 4));
        scene.start_release(2, 4);
        assert!(scene.holds(3), "held until released");
        let sent = frames(conn.catch_up()).await;
        assert_eq!(sent[0].code(), MsgCode::SlotRelease);
        let release: SlotRelease = sent[0].decode().unwrap();
        assert_eq!(release.ranges, vec![WireRange { from: 2, to: 4 }]);
        assert!(conn.catch_up().is_empty(), "never claimed again meanwhile");
        assert!(!conn.free_of(2, 4));
        assert!(conn.free_of(4, 4));
        let waiting = tokio::spawn({
            let conn = conn.clone();
            async move { conn.until_free_of(2, 4).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        conn.released(release.request_id);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        // Handed over: gone from the scene, nothing more to tell.
        scene.release(2, 4);
        assert!(conn.catch_up().is_empty());
        // Claimed again later: claimed to the plugin again.
        scene.claim(4, 2, 3, 8);
        let sent = frames(conn.catch_up()).await;
        let claim: SlotClaim = sent[0].decode().unwrap();
        assert_eq!(claim.ranges, vec![WireRange { from: 2, to: 3 }]);
    }
}
