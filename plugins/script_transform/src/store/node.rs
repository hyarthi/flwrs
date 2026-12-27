//! The `server` and `database` backends: the kit's [`NodeStore`], called
//! from the plugin's synchronous code (`flwrs_plugin_kit::state::node::block`:
//! the runtime must be multi-threaded).

use super::{Changes, CommitError, StateBackend, StateSettings, UNAVAILABLE};
use flwrs_plugin_kit::state::node::{NodeError, NodeStore, block};
use flwrs_plugin_kit::state::{Commit, Committed, Limits, Rules};
use std::sync::Arc;

/// The most keys one scan asks for.
const MAX_SCAN: usize = 10_000;

pub(super) struct NodeBackend {
    base: Arc<NodeStore>,
    /// `base`, or its view of the current input's slot.
    store: NodeStore,
    rules: Rules,
}

fn failed(e: NodeError) -> String {
    if e.retryable {
        format!("{UNAVAILABLE}: {}", e.message)
    } else {
        e.message
    }
}

impl NodeBackend {
    pub(super) fn new(store: Arc<NodeStore>, settings: &StateSettings) -> Self {
        Self {
            store: (*store).clone(),
            base: store,
            rules: Rules {
                limits: Limits {
                    max_keys: settings.max_keys,
                    max_bytes: settings.max_bytes,
                },
                outbox_window: settings.applied_window,
                outbox_oldest: i64::MIN,
            },
        }
    }
}

impl StateBackend for NodeBackend {
    fn init(&mut self) -> Result<(), String> {
        // Connected on first use: the hub accepts the plugin first, and a
        // database that's down only holds events back.
        Ok(())
    }

    fn get(&self, key: &str, now: i64) -> Result<Option<Vec<u8>>, String> {
        let found = block(self.store.get(&[key.to_string()], now)).map_err(failed)?;
        Ok(found.into_iter().next().map(|(_, v)| v))
    }

    fn scan(
        &self,
        from: &str,
        to: &str,
        limit: usize,
        now: i64,
    ) -> Result<Vec<(String, Vec<u8>)>, String> {
        let limit = limit.clamp(1, MAX_SCAN) as u32;
        let (entries, _) = block(self.store.scan(from, to, limit, now)).map_err(failed)?;
        Ok(entries)
    }

    fn applied(&self, event_id: &str) -> Result<Option<Vec<u8>>, String> {
        block(self.store.outbox(event_id, i64::MIN)).map_err(failed)
    }

    fn commit(
        &mut self,
        changes: &Changes,
        outbox: Option<(&str, &[u8])>,
        now: i64,
    ) -> Result<(), CommitError> {
        let commit = Commit {
            changes: changes
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_ref().map(|s| (s.bytes.clone(), s.expire_time)),
                    )
                })
                .collect(),
            outbox: outbox.map(|(id, data)| (id.to_string(), data.to_vec())),
        };
        match block(self.store.commit(&commit, &self.rules, now)).map_err(failed)? {
            Committed::Applied(_) => Ok(()),
            Committed::AlreadyApplied(_) => Err(CommitError::AlreadyApplied),
            Committed::Refused(broken) => Err(CommitError::Failed(
                broken.message("state.max_keys", "state.max_bytes"),
            )),
            Committed::Fenced { theirs } => Err(CommitError::Failed(format!(
                "{UNAVAILABLE}: the node's state is owned at epoch {theirs} now"
            ))),
        }
    }

    fn set_slot(&mut self, slot: Option<u32>) {
        self.store = match slot {
            Some(slot) => self.base.in_slot(slot),
            None => (*self.base).clone(),
        };
    }

    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
