//! Slots (capability `SLOTS`): a partitioned scene's events are hashed into
//! slots, and the hub tells the plugin which of them it handles here. For a
//! plugin keeping per-slot state in memory (or per slot in its state): it
//! loads a slot's state when it's claimed, and saves and drops it when the
//! hub releases it, before the slot moves to another instance.
//!
//! Offer it with [`InitializeRequest::with_slots`]; the runner keeps the
//! handle up to date, calls the plugin's `claim_slots` / `release_slots`
//! hooks, and answers releases once the hook returns. Other tasks of the
//! plugin (a timer) read what's held with [`Slots::held`] / [`Slots::holds`].
//! Each inbound event names its slot ([`InboundEvent::slot`]).
//!
//! [`InitializeRequest::with_slots`]: crate::plugin::core::InitializeRequest::with_slots
//! [`InboundEvent::slot`]: crate::plugin::core::InboundEvent::slot

use crate::plugin::partition::{KeyPath, key_hash, slot_of};
use crate::schema::payload::PluginPayload;
use crate::schema::protocol::{SlotClaim, SlotRange as WireRange};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::watch;

/// Slots `from` up to, not including, `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotRange {
    pub from: u32,
    pub to: u32,
}

impl SlotRange {
    pub fn contains(&self, slot: u32) -> bool {
        self.from <= slot && slot < self.to
    }

    /// Every slot in it.
    pub fn slots(&self) -> std::ops::Range<u32> {
        self.from..self.to
    }

    pub(crate) fn from_wire(range: &WireRange) -> Option<Self> {
        (range.from < range.to).then_some(Self {
            from: range.from,
            to: range.to,
        })
    }
}

/// Slots the hub claimed for the plugin, at one epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The scene's slot count.
    pub slots: u32,
    pub ranges: Vec<SlotRange>,
    pub epoch: u64,
    /// The node's key, when it's to emit only its slots' share (see
    /// [`Slots::is_mine`]); empty otherwise. Paths that don't parse are
    /// left out.
    pub key: Vec<KeyPath>,
    /// The node's key as a template instead (its manifest's `filter_keys`
    /// says it can filter by one).
    pub key_template: Option<Arc<ClaimTemplate>>,
}

/// A partition key template from the hub's claim, compiled once (with the
/// `key-template` feature; without it, or when it doesn't compile, the
/// plugin can't tell its share: it emits everything and the hub forwards
/// each event to its slot's host).
#[derive(Debug)]
pub struct ClaimTemplate {
    source: String,
    #[cfg(feature = "key-template")]
    compiled: Option<crate::plugin::partition::KeyTemplate>,
}

impl ClaimTemplate {
    pub fn new(source: &str) -> Self {
        #[cfg(feature = "key-template")]
        let compiled = match crate::plugin::partition::KeyTemplate::parse(source) {
            Ok(t) => Some(t),
            Err(e) => {
                log::warn!("{e}: emitting every event, the hub forwards each to its slot's host");
                None
            }
        };
        #[cfg(not(feature = "key-template"))]
        log::warn!(
            "a partition key template, but this plugin was built without key templates: emitting every event"
        );
        Self {
            source: source.to_string(),
            #[cfg(feature = "key-template")]
            compiled,
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// The hash of the key `payload` gives (`None`: it can't be rendered here).
    pub fn hash(&self, payload: &PluginPayload) -> Option<u64> {
        #[cfg(feature = "key-template")]
        return self.compiled.as_ref().map(|t| t.hash(payload));
        #[cfg(not(feature = "key-template"))]
        {
            let _ = payload;
            None
        }
    }
}

impl PartialEq for ClaimTemplate {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Eq for ClaimTemplate {}

impl Claim {
    pub(crate) fn from_wire(claim: &SlotClaim) -> Self {
        Self {
            key: claim
                .key
                .iter()
                .filter_map(|k| match KeyPath::parse(k) {
                    Ok(path) => Some(path),
                    Err(e) => {
                        log::warn!("ignoring a partition key path: {e}");
                        None
                    }
                })
                .collect(),
            slots: claim.slots,
            ranges: claim
                .ranges
                .iter()
                .filter_map(SlotRange::from_wire)
                .collect(),
            epoch: claim.epoch,
            key_template: (!claim.key_template.is_empty())
                .then(|| Arc::new(ClaimTemplate::new(&claim.key_template))),
        }
    }
}

/// What the plugin holds here: each slot with the epoch it's held at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Held {
    /// The hub enabled `SLOTS` on the current connection: only the slots
    /// below are the plugin's here (else, it has no slots: its work isn't
    /// split).
    pub enabled: bool,
    /// The scene's slot count (0: nothing claimed yet).
    pub slots: u32,
    pub epochs: BTreeMap<u32, u64>,
    /// The node's key when it's to emit only its slots' share (empty: it
    /// emits everything).
    pub key: Arc<Vec<KeyPath>>,
    /// Or its key as a template.
    pub key_template: Option<Arc<ClaimTemplate>>,
}

impl Held {
    pub fn holds(&self, slot: u32) -> bool {
        self.epochs.contains_key(&slot)
    }

    /// The epoch `slot` is held at.
    pub fn epoch(&self, slot: u32) -> Option<u64> {
        self.epochs.get(&slot).copied()
    }

    /// Whether the plugin is to emit only what belongs to its slots here.
    pub fn filters(&self) -> bool {
        !self.key.is_empty() || self.key_template.is_some()
    }

    /// The slot `payload` belongs to by the node's key (`None`: no key, so
    /// it isn't filtering, or a template it can't render).
    pub fn slot_for(&self, payload: &PluginPayload) -> Option<u32> {
        if let Some(t) = &self.key_template {
            return t.hash(payload).map(|h| slot_of(h, self.slots));
        }
        self.filters()
            .then(|| slot_of(key_hash(payload, &self.key), self.slots))
    }

    /// Whether `payload` is this host's to emit: always when not filtering,
    /// else when its slot is held here.
    pub fn is_mine(&self, payload: &PluginPayload) -> bool {
        self.slot_for(payload).is_none_or(|slot| self.holds(slot))
    }

    /// The held slots, in order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.epochs.keys().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.epochs.is_empty()
    }
}

/// The plugin's view of its slots; cheap to clone.
#[derive(Clone, Debug, Default)]
pub struct Slots {
    held: Arc<watch::Sender<Held>>,
}

impl Slots {
    pub fn new() -> Self {
        Self::default()
    }

    /// What's held now.
    pub fn held(&self) -> Held {
        self.held.borrow().clone()
    }

    pub fn holds(&self, slot: u32) -> bool {
        self.held.borrow().holds(slot)
    }

    /// [`Held::slot_for`] of what's held now.
    pub fn slot_for(&self, payload: &PluginPayload) -> Option<u32> {
        self.held.borrow().slot_for(payload)
    }

    /// [`Held::is_mine`] of what's held now: a source filtering its input
    /// by slot emits only what this returns true for.
    pub fn is_mine(&self, payload: &PluginPayload) -> bool {
        self.held.borrow().is_mine(payload)
    }

    /// Waits until what's held changes from `seen`; returns it.
    pub async fn changed(&self, seen: &Held) -> Held {
        let mut rx = self.held.subscribe();
        match rx.wait_for(|h| h != seen).await {
            Ok(held) => held.clone(),
            Err(_) => seen.clone(),
        }
    }

    /// The hub claimed slots.
    /// Sets what's held, as claims from the hub would: for a plugin's own
    /// tests (an engine filtering by slot, without a hub).
    pub fn hold_for_tests(&self, held: Held) {
        self.held.send_replace(held);
    }

    pub(crate) fn claimed(&self, claim: &Claim) {
        self.held.send_modify(|held| {
            held.slots = claim.slots;
            held.key = Arc::new(claim.key.clone());
            held.key_template = claim.key_template.clone();
            for range in &claim.ranges {
                for slot in range.slots() {
                    held.epochs.insert(slot, claim.epoch);
                }
            }
        });
    }

    /// The hub released slots (before the plugin's hook runs, so its other
    /// tasks stop using them).
    pub(crate) fn released(&self, ranges: &[SlotRange]) {
        self.held.send_modify(|held| {
            held.epochs
                .retain(|slot, _| !ranges.iter().any(|r| r.contains(*slot)));
        });
    }

    /// A new connection (`enabled`: with `SLOTS`): its claims say again
    /// what's held.
    pub(crate) fn connection_started(&self, enabled: bool) {
        self.held.send_modify(|held| {
            held.enabled = enabled;
            held.epochs.clear();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_add_up_and_releases_take_away() {
        let slots = Slots::new();
        slots.claimed(&Claim {
            slots: 8,
            ranges: vec![SlotRange { from: 0, to: 3 }],
            epoch: 2,
            key: vec![],
            key_template: None,
        });
        slots.claimed(&Claim {
            slots: 8,
            ranges: vec![SlotRange { from: 5, to: 6 }],
            epoch: 4,
            key: vec![],
            key_template: None,
        });
        let held = slots.held();
        assert_eq!(held.iter().collect::<Vec<_>>(), [0, 1, 2, 5]);
        assert_eq!(held.epoch(5), Some(4));
        slots.released(&[SlotRange { from: 1, to: 6 }]);
        assert_eq!(slots.held().iter().collect::<Vec<_>>(), [0]);
        slots.connection_started(true);
        assert!(slots.held().is_empty());
        assert!(slots.held().enabled);
    }
}
