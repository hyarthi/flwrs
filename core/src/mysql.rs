//! The server's MySQL / MariaDB connections (feature `mysql`): a pool per
//! feature using a store (`[stores.<name>] backend = "mysql"`), its
//! connections in that feature's database, TLS through rustls (aws-lc-rs).
//!
//! What Postgres calls a schema is a database in MySQL: each feature keeps
//! its tables in one of its own (created if missing, `utf8mb4` with binary
//! collation, so text compares as in SQLite and Postgres), so features and
//! servers can share a server. Every connection works in UTC, with
//! `ANSI_QUOTES` (`"name"` quotes a name, as in the other backends),
//! `PIPES_AS_CONCAT`, strict mode and READ COMMITTED. Writes that must not
//! interleave take [`WRITE_LOCK`], a row lock in the database's
//! `flwrs_write_lock` table held until the transaction ends: the same
//! one-writer-at-a-time rule SQLite gives the SQLite backends.
//!
//! In cluster mode the server ends sessions that sit idle inside a
//! transaction ([`crate::store::limit_idle_transactions`]). MariaDB has a
//! setting for that. MySQL only has `wait_timeout`, for idle sessions of any
//! kind, so it's lowered while a transaction is open: start transactions
//! with [`begin`], or [`limit_idle`] and [`unlimit_idle`] around them.
//!
//! Connections are reset when they go back to the pool (rolling back what
//! a dropped transaction left, releasing its locks), and set up again.

use crate::store::{MysqlStore, PostgresTls, StoreError};
use mysql_async::prelude::Queryable;
use mysql_async::{
    Conn, Opts, OptsBuilder, PoolConstraints, PoolOpts, SslOpts, Transaction, TxOpts,
};
use std::time::Duration;

pub use mysql_async;

/// Takes the database's write lock until the transaction ends (run first
/// thing in a write transaction).
pub const WRITE_LOCK: &str = "SELECT id FROM flwrs_write_lock WHERE id = 1 FOR UPDATE";

/// How long a caller waits for a pooled connection.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Every connection's session.
const SETUP: [&str; 3] = [
    "SET SESSION sql_mode = 'ANSI_QUOTES,PIPES_AS_CONCAT,STRICT_ALL_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION'",
    "SET SESSION time_zone = '+00:00'",
    "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
];

/// The session variable holding the limit of [`limit_idle`] (MySQL, set up
/// only on connections that have one).
const IDLE_VARIABLE: &str = "@flwrs_idle_transaction_limit";

/// What makes a connection's session keep to `idle` (see the module's notes).
fn idle_setup(idle: Duration, mariadb: bool) -> String {
    let seconds = idle.as_secs().max(1);
    match mariadb {
        true => format!("SET SESSION idle_transaction_timeout = {seconds}"),
        false => format!("SET {IDLE_VARIABLE} = {seconds}"),
    }
}

/// Whether `conn` needs [`limit_idle`] around its transactions.
fn idle_by_hand(conn: &Conn) -> bool {
    let mark = format!("SET {IDLE_VARIABLE} ");
    conn.opts().setup().iter().any(|s| s.starts_with(&mark))
}

/// Before a transaction: the server ends this session once it sits idle for
/// longer than the limit (nothing to do without one, or on MariaDB, whose
/// own setting covers it). Lasts until [`unlimit_idle`], or the connection
/// goes back to its pool.
pub async fn limit_idle(conn: &mut Conn) -> Result<(), mysql_async::Error> {
    if idle_by_hand(conn) {
        conn.query_drop(format!("SET SESSION wait_timeout = {IDLE_VARIABLE}"))
            .await?;
    }
    Ok(())
}

/// After a transaction, on a connection that's kept.
pub async fn unlimit_idle(conn: &mut Conn) -> Result<(), mysql_async::Error> {
    if idle_by_hand(conn) {
        conn.query_drop("SET SESSION wait_timeout = DEFAULT")
            .await?;
    }
    Ok(())
}

/// Starts a transaction, under [`limit_idle`].
pub async fn begin(conn: &mut Conn) -> Result<Transaction<'_>, mysql_async::Error> {
    limit_idle(conn).await?;
    conn.start_transaction(TxOpts::default()).await
}

/// Whether `name` is a database name we use as is in SQL: lowercase
/// letters, digits and `_`, not starting with a digit, at most 64 bytes.
pub fn valid_database(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A pool of connections in one database.
#[derive(Clone)]
pub struct Pool {
    pool: mysql_async::Pool,
    database: String,
    mariadb: bool,
}

impl Pool {
    /// A connection (waits at most 30 s for one).
    pub async fn get(&self) -> Result<Conn, StoreError> {
        tokio::time::timeout(WAIT_TIMEOUT, self.pool.get_conn())
            .await
            .map_err(|_| StoreError::Unavailable("no free connection in time".into()))?
            .map_err(StoreError::from)
    }

    /// The database its connections work in.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Checks that the server answers (a trivial query on a pooled
    /// connection).
    pub async fn ping(&self) -> Result<(), StoreError> {
        self.get().await?.query_drop("SELECT 1").await?;
        Ok(())
    }

    /// Whether the server is MariaDB (else MySQL).
    pub fn is_mariadb(&self) -> bool {
        self.mariadb
    }
}

/// A pool of connections to `store`, working in `database` (created if
/// missing, with its `flwrs_write_lock` table). The first connection is
/// opened here, so a store that can't be reached fails now.
pub async fn open(store: &MysqlStore, database: &str) -> Result<Pool, StoreError> {
    open_limited(store, database, crate::store::idle_transaction_limit()).await
}

/// [`open`], the server ending sessions idle inside a transaction for longer
/// than `idle` ([`crate::store::limit_idle_transactions`]).
async fn open_limited(
    store: &MysqlStore,
    database: &str,
    idle: Option<Duration>,
) -> Result<Pool, StoreError> {
    if !valid_database(database) {
        return Err(StoreError::other(format!(
            "database \"{database}\": use lowercase letters, digits and '_'"
        )));
    }
    let opts = options(store)?;
    let timeout = Duration::from_millis(store.connect_timeout_ms);
    let connect = |opts: OptsBuilder| async move {
        tokio::time::timeout(timeout, Conn::new(opts))
            .await
            .map_err(|_| StoreError::Unavailable("no answer in time".into()))?
            .map_err(StoreError::from)
    };
    // Created only when missing: a user may use a database it can't create.
    let mut first = connect(opts.clone()).await?;
    let version: String = first
        .query_first("SELECT VERSION()")
        .await?
        .unwrap_or_default();
    let mariadb = version.to_ascii_lowercase().contains("mariadb");
    let exists: Option<u8> = first
        .exec_first(
            "SELECT 1 FROM information_schema.schemata WHERE schema_name = ?",
            (database,),
        )
        .await?;
    if exists.is_none() {
        first
            .query_drop(format!(
                "CREATE DATABASE IF NOT EXISTS `{database}` CHARACTER SET utf8mb4 COLLATE utf8mb4_bin"
            ))
            .await?;
    }
    first.disconnect().await?;
    let opts = opts
        .db_name(Some(database))
        .setup(
            SETUP
                .iter()
                .map(|s| s.to_string())
                .chain(idle.map(|idle| idle_setup(idle, mariadb)))
                .collect::<Vec<_>>(),
        )
        .pool_opts(
            PoolOpts::default()
                .with_constraints(
                    PoolConstraints::new(0, store.max_connections.max(1)).expect("0 ≤ max"),
                )
                .with_reset_connection(true),
        );
    let pool = Pool {
        pool: mysql_async::Pool::new(opts),
        database: database.to_string(),
        mariadb,
    };
    let mut conn = tokio::time::timeout(timeout, pool.pool.get_conn())
        .await
        .map_err(|_| StoreError::Unavailable("no answer in time".into()))??;
    // Made only when missing: a user without CREATE works with what an
    // administrator made.
    let made: Option<u8> = conn
        .query_first("SELECT 1 FROM flwrs_write_lock WHERE id = 1")
        .await
        .ok()
        .flatten();
    if made.is_none() {
        conn.query_drop(
            "CREATE TABLE IF NOT EXISTS flwrs_write_lock (id TINYINT PRIMARY KEY) ENGINE = InnoDB",
        )
        .await?;
        conn.query_drop("INSERT IGNORE INTO flwrs_write_lock (id) VALUES (1)")
            .await?;
    }
    Ok(pool)
}

/// The connection options of `store`, without a database.
fn options(store: &MysqlStore) -> Result<OptsBuilder, StoreError> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let url = Opts::from_url(&store.url).map_err(|e| StoreError::other(format!("url: {e}")))?;
    let mut opts = OptsBuilder::from_opts(url)
        .db_name(None::<String>)
        // Rows an UPDATE matched, not only those it changed (a write that
        // changes nothing still found its row).
        .client_found_rows(true)
        .prefer_socket(false);
    if let Some(password) = password(store)? {
        opts = opts.pass(Some(password));
    }
    Ok(match store.tls {
        PostgresTls::Disable => opts.ssl_opts(None::<SslOpts>),
        PostgresTls::VerifyFull => {
            let mut ssl = SslOpts::default();
            if let Some(ca) = &store.ca {
                ssl = ssl
                    .with_root_certs(vec![ca.clone().into()])
                    .with_disable_built_in_roots(true);
            }
            match (&store.client_cert, &store.client_key) {
                (Some(cert), Some(key)) => {
                    ssl = ssl.with_client_identity(Some(mysql_async::ClientIdentity::new(
                        cert.clone().into(),
                        key.clone().into(),
                    )));
                }
                (None, None) => {}
                _ => {
                    return Err(StoreError::other(
                        "client_cert and client_key go together".to_string(),
                    ));
                }
            }
            opts.ssl_opts(Some(ssl))
        }
    })
}

/// The configured password: `password`, else `password_file`'s.
fn password(store: &MysqlStore) -> Result<Option<String>, StoreError> {
    if let Some(password) = &store.password {
        return Ok(Some(password.clone()));
    }
    let Some(file) = &store.password_file else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(file)
        .map_err(|e| StoreError::other(format!("password_file {}: {e}", file.display())))?;
    Ok(Some(text.trim_end().to_string()))
}

/// Tests: the server `FLWRS_TEST_MYSQL` names (a URL, plain TCP), if set;
/// or another variable's (`FLWRS_TEST_MARIADB`).
pub fn test_store_from(var: &str) -> Option<MysqlStore> {
    let url = std::env::var(var).ok()?;
    // The database in the URL is the plugins' tests' concern.
    let start = url.find("://").map_or(0, |i| i + 3);
    let url = match url[start..].find('/') {
        Some(i) => &url[..start + i],
        None => &url,
    };
    let mut store = MysqlStore::at(url);
    store.tls = PostgresTls::Disable;
    Some(store)
}

/// [`test_store_from`] `FLWRS_TEST_MYSQL`.
pub fn test_store() -> Option<MysqlStore> {
    test_store_from("FLWRS_TEST_MYSQL")
}

/// Tests: a fresh database name on `store` and the clean-up that drops it
/// when the test ends, and the databases of tests killed before their end
/// ([`crate::testing::stale`]).
#[doc(hidden)]
pub fn test_database(store: &MysqlStore) -> (String, crate::testing::Cleanup) {
    let name = crate::testing::test_name();
    let cleanup = drop_database_later(store, &name);
    (name, cleanup)
}

/// Tests: drops `database` when the returned clean-up is dropped (and stale
/// test databases with it).
#[doc(hidden)]
pub fn drop_database_later(store: &MysqlStore, database: &str) -> crate::testing::Cleanup {
    let store = store.clone();
    let database = database.to_string();
    crate::testing::Cleanup::new(async move {
        let Ok(opts) = options(&store) else {
            return;
        };
        let Ok(mut conn) = Conn::new(opts).await else {
            return;
        };
        let _ = conn.query_drop("SET SESSION lock_wait_timeout = 2").await;
        let mut names = vec![database];
        if let Ok(found) = conn
            .query::<String, _>(
                "SELECT schema_name FROM information_schema.schemata \
                 WHERE schema_name LIKE 'test!_%' ESCAPE '!'",
            )
            .await
        {
            names.extend(found.into_iter().filter(|n| crate::testing::stale(n)));
        }
        for name in names {
            if !name.starts_with("test_") || name.contains(['`', '\0']) {
                continue;
            }
            // The test is over: sessions still in that database (holding
            // its metadata locks) are ended first.
            for _ in 0..3 {
                if let Ok(ids) = conn
                    .exec::<u64, _, _>(
                        "SELECT id FROM information_schema.processlist \
                         WHERE db = ? AND id <> CONNECTION_ID()",
                        (name.as_str(),),
                    )
                    .await
                {
                    for id in ids {
                        let _ = conn.query_drop(format!("KILL {id}")).await;
                    }
                }
                if conn
                    .query_drop(format!("DROP DATABASE IF EXISTS `{name}`"))
                    .await
                    .is_ok()
                {
                    break;
                }
            }
        }
        let _ = conn.disconnect().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_idle_transaction_is_ended() {
        for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
            let Some(store) = test_store_from(var) else {
                continue;
            };
            let (database, _cleanup) = test_database(&store);
            let limit = Duration::from_secs(1);
            let pool = open_limited(&store, &database, Some(limit)).await.unwrap();
            // Idle outside a transaction: never used, after `begin` (back in
            // the pool) and after `unlimit_idle` (kept).
            let mut idle = pool.get().await.unwrap();
            limit_idle(&mut idle).await.unwrap();
            unlimit_idle(&mut idle).await.unwrap();
            let mut used = pool.get().await.unwrap();
            begin(&mut used).await.unwrap().commit().await.unwrap();
            drop(used);

            let mut stalled = pool.get().await.unwrap();
            let mut tx = begin(&mut stalled).await.unwrap();
            tx.query_drop(WRITE_LOCK).await.unwrap();
            // Another writer gets the lock without the first one's help.
            let mut other = pool.get().await.unwrap();
            let mut next = begin(&mut other).await.unwrap();
            tokio::time::timeout(Duration::from_secs(20), next.query_drop(WRITE_LOCK))
                .await
                .unwrap_or_else(|_| panic!("{var}: the lock is given up"))
                .unwrap();
            next.commit().await.unwrap();
            let err: StoreError = tx.query_drop("SELECT 1").await.unwrap_err().into();
            assert!(matches!(err, StoreError::Unavailable(_)), "{var}: {err:?}");
            drop(tx);
            drop(stalled);
            drop(other);

            tokio::time::sleep(limit * 2).await;
            idle.query_drop("SELECT 1").await.unwrap();
            for _ in 0..3 {
                pool.ping().await.unwrap();
            }
        }
    }

    #[test]
    fn database_names_are_plain() {
        assert!(valid_database("flwrs_main"));
        assert!(!valid_database("Main"));
        assert!(!valid_database("1x"));
        assert!(!valid_database("a`b"));
        assert!(!valid_database(""));
    }

    #[tokio::test]
    async fn opens_a_database_and_maps_errors() {
        for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
            let Some(store) = test_store_from(var) else {
                continue;
            };
            let database = format!("t_{}", ulid::Ulid::generate().to_string().to_lowercase());
            let pool = open(&store, &database).await.unwrap();
            let mut c = pool.get().await.unwrap();
            c.query_drop("CREATE TABLE t (id VARCHAR(10) PRIMARY KEY, \"type\" TEXT)")
                .await
                .unwrap();
            let db: Option<String> = c.query_first("SELECT DATABASE()").await.unwrap();
            assert_eq!(db.as_deref(), Some(database.as_str()), "{var}");
            let joined: Option<String> = c.query_first("SELECT 'a' || 'b'").await.unwrap();
            assert_eq!(joined.as_deref(), Some("ab"), "{var}");
            c.query_drop("INSERT INTO t VALUES ('a', 'x')")
                .await
                .unwrap();
            let err: StoreError = c
                .query_drop("INSERT INTO t VALUES ('a', 'y')")
                .await
                .unwrap_err()
                .into();
            assert!(matches!(err, StoreError::Unique(_)), "{var}: {err:?}");
            // A transaction left open goes back rolled back.
            c.query_drop("START TRANSACTION").await.unwrap();
            c.query_drop(WRITE_LOCK).await.unwrap();
            c.query_drop("INSERT INTO t VALUES ('b', 'y')")
                .await
                .unwrap();
            drop(c);
            let mut c = pool.get().await.unwrap();
            let n: Option<i64> = c.query_first("SELECT COUNT(*) FROM t").await.unwrap();
            assert_eq!(n, Some(1), "{var}");
            // Its session set up again after the reset.
            let joined: Option<String> = c.query_first("SELECT 'a' || 'b'").await.unwrap();
            assert_eq!(joined.as_deref(), Some("ab"), "{var}");
            let found = c
                .exec_iter("UPDATE t SET \"type\" = 'x' WHERE id = 'a'", ())
                .await
                .unwrap()
                .affected_rows();
            assert_eq!(found, 1, "{var}");
            c.query_drop(format!("DROP DATABASE `{database}`"))
                .await
                .unwrap();

            let mut gone = store.clone();
            gone.url = "mysql://nobody@127.0.0.1:1".into();
            gone.connect_timeout_ms = 500;
            assert!(matches!(
                open(&gone, "x").await.err().unwrap(),
                StoreError::Unavailable(_)
            ));
        }
    }
}
