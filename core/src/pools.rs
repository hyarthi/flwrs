//! What the database stores' pools share (features `postgres`, `mysql`):
//! one pool per store for every feature using it, and the names in the SQL
//! that goes through it.
//!
//! A pooled connection has no schema (database, in MySQL) of its own, since
//! the next feature may use another. Statements name their tables with
//! [`SCHEMA_MARK`] (`SELECT … FROM ~.scenes`), and the feature's handle puts
//! its schema in its place. A name without the mark isn't found, so
//! forgetting one fails at once rather than reading another feature's table.
//! This is also what lets a pooler (PgBouncer in transaction mode, ProxySQL)
//! stand between us and the server.

use parking_lot::Mutex;
use std::borrow::Cow;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// In our SQL: the feature's schema and the dot after it.
pub const SCHEMA_MARK: &str = "~.";

/// In our SQL: the feature's schema on its own (inside a string literal).
pub const SCHEMA_NAME: &str = "~schema~";

/// How long a caller waits for a pooled connection.
pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Connections of a store's pool kept for work that never waits for another
/// connection while it holds one: the cluster's own bookkeeping (busy queues
/// or a slow query must never keep a heartbeat waiting until this instance
/// loses its leases), and short lookups made while the caller holds a
/// connection (which with a pool used up would wait for each other).
const RESERVED: usize = 2;

/// The smallest pool: one connection for everyone, one reserved.
const SMALLEST: usize = 2;

/// How many connections a pool configured with `max` opens at most.
pub(crate) fn size(max: usize) -> usize {
    max.max(SMALLEST)
}

/// `sql` with `schema` where it's marked. (`schema` is a plain name,
/// checked when the pool was opened; values are parameters, never here.)
pub(crate) fn qualify<'a>(sql: &'a str, schema: &str) -> Cow<'a, str> {
    if !sql.contains('~') {
        return Cow::Borrowed(sql);
    }
    Cow::Owned(
        sql.replace(SCHEMA_NAME, schema)
            .replace(SCHEMA_MARK, &format!("{schema}.")),
    )
}

/// The pools of this process, one per store (and runtime: a pool's
/// connections live on the runtime that opened them), kept while a feature
/// uses them.
pub(crate) struct Registry<K, V>(Mutex<Vec<(K, tokio::runtime::Id, Weak<V>)>>);

impl<K: PartialEq, V> Registry<K, V> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// The pool for `key`, made by `make` if there's none.
    pub(crate) fn get_or_make<E>(
        &self,
        key: K,
        make: impl FnOnce() -> Result<V, E>,
    ) -> Result<Arc<V>, E> {
        let runtime = tokio::runtime::Handle::current().id();
        let mut pools = self.0.lock();
        pools.retain(|(_, _, pool)| pool.strong_count() > 0);
        let found = pools
            .iter()
            .find(|(k, r, _)| *k == key && *r == runtime)
            .and_then(|(_, _, pool)| pool.upgrade());
        if let Some(pool) = found {
            return Ok(pool);
        }
        let pool = Arc::new(make()?);
        pools.push((key, runtime, Arc::downgrade(&pool)));
        Ok(pool)
    }
}

/// How a pool's connections are shared out: every feature takes from the
/// common part, what the reserve is for from the whole pool.
pub(crate) struct Shares(Arc<Semaphore>);

impl Shares {
    /// For a pool of `size` connections.
    pub(crate) fn new(size: usize) -> Self {
        Self(Arc::new(Semaphore::new(
            size.saturating_sub(RESERVED).max(1),
        )))
    }

    /// A place for one connection of the common part (`None`: none in time).
    pub(crate) async fn common(&self) -> Option<OwnedSemaphorePermit> {
        tokio::time::timeout(WAIT_TIMEOUT, self.0.clone().acquire_owned())
            .await
            .ok()?
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_qualified() {
        assert_eq!(qualify("SELECT 1", "s"), "SELECT 1");
        assert_eq!(
            qualify("SELECT * FROM ~.a JOIN ~.b ON a.x ~ b.x", "s"),
            "SELECT * FROM s.a JOIN s.b ON a.x ~ b.x"
        );
        assert_eq!(
            qualify("SELECT nextval('~.seq'), '~schema~'", "flwrs_queues"),
            "SELECT nextval('flwrs_queues.seq'), 'flwrs_queues'"
        );
    }

    #[tokio::test]
    async fn a_pool_is_shared_while_its_used() {
        let pools: Registry<&str, u32> = Registry::new();
        let make = |n| move || Ok::<_, ()>(n);
        let a = pools.get_or_make("a", make(1)).unwrap();
        assert_eq!(*pools.get_or_make("a", make(2)).unwrap(), 1);
        assert_eq!(*pools.get_or_make("b", make(3)).unwrap(), 3);
        drop(a);
        assert_eq!(*pools.get_or_make("a", make(4)).unwrap(), 4);
    }

    #[tokio::test]
    async fn some_connections_are_reserved() {
        for (max, opened, common) in [(20, 20, 18), (3, 3, 1), (2, 2, 1), (1, 2, 1)] {
            assert_eq!(size(max), opened);
            assert_eq!(Shares::new(size(max)).0.available_permits(), common);
        }
    }
}
