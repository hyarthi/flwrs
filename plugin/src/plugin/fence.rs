//! The node's ownership epoch (`InitializeResponse.fence`): what a plugin
//! keeping state in a durable store of its own fences its writes with, so a
//! previous owner of the node (in a cluster, after its scene moved) can't
//! overwrite the new owner's state.
//!
//! The epoch is fixed for a connection; a later connection may bring a
//! higher one. 0: the hub doesn't fence (a single server).

use std::sync::Arc;
use tokio::sync::watch;

/// A handle on the epoch the hub gave the current (or last) connection.
/// Cloneable; offered with [`InitializeRequest::with_fence`].
///
/// [`InitializeRequest::with_fence`]: crate::plugin::core::InitializeRequest::with_fence
#[derive(Clone, Debug)]
pub struct Fence {
    epoch: Arc<watch::Sender<Option<u64>>>,
}

impl Default for Fence {
    fn default() -> Self {
        Self::new()
    }
}

impl Fence {
    pub fn new() -> Self {
        Self {
            epoch: Arc::new(watch::channel(None).0),
        }
    }

    /// The epoch of the last accepted connection; `None` before the first.
    pub fn current(&self) -> Option<u64> {
        *self.epoch.borrow()
    }

    /// The epoch, once a connection has been accepted.
    pub async fn ready(&self) -> u64 {
        let mut rx = self.epoch.subscribe();
        match rx.wait_for(Option::is_some).await {
            Ok(epoch) => epoch.unwrap_or(0),
            // The sender lives in `self`: never closed while we wait.
            Err(_) => 0,
        }
    }

    /// Waits until a connection brings another epoch than `seen`; returns it.
    pub async fn changed(&self, seen: u64) -> u64 {
        let mut rx = self.epoch.subscribe();
        match rx.wait_for(|e| e.is_some_and(|e| e != seen)).await {
            Ok(epoch) => epoch.unwrap_or(0),
            Err(_) => seen,
        }
    }

    /// A connection was accepted with this epoch.
    pub(crate) fn accepted(&self, epoch: u64) {
        self.epoch.send_if_modified(|e| {
            let changed = *e != Some(epoch);
            *e = Some(epoch);
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn follows_the_accepted_epochs() {
        let fence = Fence::new();
        assert_eq!(fence.current(), None);
        let waiter = tokio::spawn({
            let fence = fence.clone();
            async move { fence.ready().await }
        });
        fence.accepted(3);
        assert_eq!(waiter.await.unwrap(), 3);
        let next = tokio::spawn({
            let fence = fence.clone();
            async move { fence.changed(3).await }
        });
        fence.accepted(3);
        fence.accepted(5);
        assert_eq!(next.await.unwrap(), 5);
        assert_eq!(fence.current(), Some(5));
    }
}
