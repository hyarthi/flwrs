//! The server's Postgres connections (feature `postgres`): a pool per
//! feature using a store (`[stores.<name>] backend = "postgres"`), its
//! connections set to that feature's schema (`search_path`), TLS through
//! rustls (aws-lc-rs).
//!
//! Each feature keeps its tables in its own schema, so features (and
//! servers) can share a database. Writes that must not interleave take
//! [`WRITE_LOCK`], a transaction-scoped advisory lock per schema: the same
//! one-writer-at-a-time rule SQLite gives the SQLite backends.

use crate::store::{PostgresStore, PostgresTls, StoreError};
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
use std::time::Duration;

pub use deadpool_postgres;
pub use tokio_postgres;

/// A JSON column (`jsonb`, `json`, or text) read as its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonText(pub String);

impl JsonText {
    pub fn into_string(self) -> String {
        self.0
    }
}

impl<'a> tokio_postgres::types::FromSql<'a> for JsonText {
    fn from_sql(
        ty: &tokio_postgres::types::Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        use tokio_postgres::types::Type;
        let text = if *ty == Type::JSONB {
            // The binary format: a version byte (1), then the text.
            match raw.split_first() {
                Some((1, rest)) => rest,
                _ => return Err("unsupported jsonb format".into()),
            }
        } else {
            raw
        };
        Ok(Self(std::str::from_utf8(text)?.to_string()))
    }

    fn accepts(ty: &tokio_postgres::types::Type) -> bool {
        use tokio_postgres::types::Type;
        [Type::JSONB, Type::JSON, Type::TEXT, Type::VARCHAR].contains(ty)
    }
}

/// JSON text written to a `jsonb` (or `json`, or text) column. Postgres'
/// JSON types can't hold the character U+0000, so its escapes become
/// U+FFFD (the replacement character) on the way.
#[derive(Debug, Clone, Copy)]
pub struct JsonParam<'a>(pub &'a str);

impl tokio_postgres::types::ToSql for JsonParam<'_> {
    fn to_sql(
        &self,
        ty: &tokio_postgres::types::Type,
        out: &mut bytes::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        use bytes::BufMut;
        if *ty == tokio_postgres::types::Type::JSONB {
            out.put_u8(1);
        }
        out.put_slice(without_nul(self.0).as_bytes());
        Ok(tokio_postgres::types::IsNull::No)
    }

    fn accepts(ty: &tokio_postgres::types::Type) -> bool {
        <JsonText as tokio_postgres::types::FromSql>::accepts(ty)
    }

    tokio_postgres::types::to_sql_checked!();
}

/// `json` with every `\u0000` escape replaced by `\uFFFD` (other escapes,
/// such as an escaped backslash before `u0000`, kept).
pub fn without_nul(json: &str) -> std::borrow::Cow<'_, str> {
    if !json.contains("\\u0000") {
        return std::borrow::Cow::Borrowed(json);
    }
    let mut out = String::with_capacity(json.len());
    let mut rest = json;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let escape = &rest[at..];
        if let Some(after) = escape.strip_prefix("\\u0000") {
            out.push_str("\\uFFFD");
            rest = after;
        } else {
            // A backslash and the character it escapes.
            let len = 1 + escape[1..].chars().next().map_or(0, char::len_utf8);
            out.push_str(&escape[..len]);
            rest = &escape[len..];
        }
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Takes the schema's write lock until the transaction ends (run first
/// thing in a write transaction).
pub const WRITE_LOCK: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('flwrs-write:' || current_schema(), 0))";

/// How long a caller waits for a pooled connection.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether `schema` is a name we use as is in SQL: lowercase letters,
/// digits and `_`, not starting with a digit, at most 63 bytes.
pub fn valid_schema(schema: &str) -> bool {
    !schema.is_empty()
        && schema.len() <= 63
        && !schema.starts_with(|c: char| c.is_ascii_digit())
        && schema
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A pool of connections to `store`, working in `schema` (created if
/// missing). The first connection is opened here, so a store that can't be
/// reached fails now.
pub async fn open(store: &PostgresStore, schema: &str) -> Result<Pool, StoreError> {
    open_limited(store, schema, crate::store::idle_transaction_limit()).await
}

/// [`open`], the server ending sessions idle inside a transaction for longer
/// than `idle` ([`crate::store::limit_idle_transactions`]).
async fn open_limited(
    store: &PostgresStore,
    schema: &str,
    idle: Option<Duration>,
) -> Result<Pool, StoreError> {
    if !valid_schema(schema) {
        return Err(StoreError::other(format!(
            "schema \"{schema}\": use lowercase letters, digits and '_'"
        )));
    }
    let mut config: tokio_postgres::Config = store
        .url
        .parse()
        .map_err(|e| StoreError::other(format!("url: {e}")))?;
    if let Some(password) = password(store)? {
        config.password(password);
    }
    config
        .connect_timeout(Duration::from_millis(store.connect_timeout_ms))
        .application_name("flwrs")
        .options(match idle {
            None => format!("-c search_path={schema}"),
            Some(idle) => format!(
                "-c search_path={schema} -c idle_in_transaction_session_timeout={}s",
                idle.as_secs().max(1)
            ),
        });
    let manager_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let manager = match store.tls {
        PostgresTls::Disable => {
            config.ssl_mode(tokio_postgres::config::SslMode::Disable);
            Manager::from_config(config, tokio_postgres::NoTls, manager_config)
        }
        PostgresTls::VerifyFull => {
            config.ssl_mode(tokio_postgres::config::SslMode::Require);
            let tls = tokio_postgres_rustls::MakeRustlsConnect::new(tls_config(store)?);
            Manager::from_config(config, tls, manager_config)
        }
    };
    let pool = Pool::builder(manager)
        .max_size(store.max_connections.max(1))
        .wait_timeout(Some(WAIT_TIMEOUT))
        .create_timeout(Some(Duration::from_millis(store.connect_timeout_ms)))
        .runtime(Runtime::Tokio1)
        .build()
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;
    let client = pool.get().await?;
    // Created only when missing: a role may use a schema it can't create.
    let exists = client
        .query_opt("SELECT 1 FROM pg_namespace WHERE nspname = $1", &[&schema])
        .await?
        .is_some();
    if !exists {
        // `IF NOT EXISTS` doesn't cover two servers creating it at once
        // (both pass the check; the second fails on the catalog's unique
        // index): that one finds it made.
        if let Err(e) = client
            .batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS {schema}"))
            .await
        {
            let raced = e.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
                && client
                    .query_opt("SELECT 1 FROM pg_namespace WHERE nspname = $1", &[&schema])
                    .await?
                    .is_some();
            if !raced {
                return Err(e.into());
            }
        }
    }
    Ok(pool)
}

/// The configured password: `password`, else `password_file`'s.
fn password(store: &PostgresStore) -> Result<Option<String>, StoreError> {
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

/// The client's TLS: the store's CA (else the public roots) and its client
/// certificate, if any.
fn tls_config(store: &PostgresStore) -> Result<rustls::ClientConfig, StoreError> {
    crate::tls::client_config(
        store.ca.as_deref(),
        store
            .client_cert
            .as_deref()
            .zip(store.client_key.as_deref()),
        store.client_cert.is_some() != store.client_key.is_some(),
    )
}

/// Checks that the server answers (a trivial query on a pooled connection).
pub async fn ping(pool: &Pool) -> Result<(), StoreError> {
    pool.get().await?.simple_query("SELECT 1").await?;
    Ok(())
}

/// Tests: the server `FLWRS_TEST_POSTGRES` names (a URL; `tls` off unless
/// it says `sslmode=require`), if set.
pub fn test_store() -> Option<PostgresStore> {
    let url = std::env::var("FLWRS_TEST_POSTGRES").ok()?;
    let mut store = PostgresStore::at(&url);
    if !url.contains("sslmode=require") {
        store.tls = PostgresTls::Disable;
    }
    Some(store)
}

/// Tests: a fresh schema name on `store` and the clean-up that drops it
/// (with what's in it) when the test ends, and the schemas of tests killed
/// before their end ([`crate::testing::stale`]).
#[doc(hidden)]
pub fn test_schema(store: &PostgresStore) -> (String, crate::testing::Cleanup) {
    let name = crate::testing::test_name();
    let cleanup = drop_schema_later(store, &name);
    (name, cleanup)
}

/// Tests: drops `schema` when the returned clean-up is dropped (and stale
/// test schemas with it).
#[doc(hidden)]
pub fn drop_schema_later(store: &PostgresStore, schema: &str) -> crate::testing::Cleanup {
    let store = store.clone();
    let schema = schema.to_string();
    crate::testing::Cleanup::new(async move {
        let Ok(pool) = open(&store, "public").await else {
            return;
        };
        let Ok(client) = pool.get().await else {
            return;
        };
        let _ = client.batch_execute("SET lock_timeout = '2s'").await;
        let mut names = vec![schema];
        if let Ok(rows) = client
            .query(
                "SELECT nspname FROM pg_namespace WHERE nspname LIKE 'test!_%' ESCAPE '!'",
                &[],
            )
            .await
        {
            names.extend(
                rows.iter()
                    .map(|r| r.get::<_, String>(0))
                    .filter(|n| crate::testing::stale(n)),
            );
        }
        for name in names {
            // Test names only, which plugin ids may give a `-`; quoted below.
            if !name.starts_with("test_") || name.contains(['"', '\0']) {
                continue;
            }
            // The test is over: sessions still holding locks there (a
            // transaction its runtime never finished) are ended first.
            for _ in 0..3 {
                let _ = client
                    .execute(
                        "SELECT pg_terminate_backend(l.pid) FROM pg_locks l \
                         JOIN pg_class c ON c.oid = l.relation \
                         JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND l.pid <> pg_backend_pid()",
                        &[&name],
                    )
                    .await;
                if client
                    .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{name}\" CASCADE"))
                    .await
                    .is_ok()
                {
                    break;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_names_are_plain() {
        assert!(valid_schema("flwrs_main"));
        assert!(!valid_schema("Main"));
        assert!(!valid_schema("1x"));
        assert!(!valid_schema("a;drop"));
        assert!(!valid_schema(""));
    }

    #[tokio::test]
    async fn an_idle_transaction_is_ended() {
        let Some(store) = test_store() else { return };
        let (schema, _cleanup) = test_schema(&store);
        let pool = open_limited(&store, &schema, Some(Duration::from_secs(1)))
            .await
            .unwrap();
        let idle = pool.get().await.unwrap();
        idle.query_one("SELECT 1", &[]).await.unwrap();
        let mut stalled = pool.get().await.unwrap();
        let tx = stalled.transaction().await.unwrap();
        tx.batch_execute(WRITE_LOCK).await.unwrap();
        // Another writer gets the lock without the first one's help.
        let mut other = pool.get().await.unwrap();
        let next = other.transaction().await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), next.batch_execute(WRITE_LOCK))
            .await
            .expect("the lock is given up")
            .unwrap();
        next.commit().await.unwrap();
        let err: StoreError = tx.batch_execute("SELECT 1").await.unwrap_err().into();
        assert!(matches!(err, StoreError::Unavailable(_)), "{err:?}");
        drop(tx);
        drop(stalled);
        // A session idle outside a transaction lives on, and the pool
        // replaces the ended one.
        idle.query_one("SELECT 1", &[]).await.unwrap();
        pool.get()
            .await
            .unwrap()
            .query_one("SELECT 1", &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn opens_a_schema_and_maps_errors() {
        let Some(store) = test_store() else { return };
        let schema = format!("t_{}", ulid::Ulid::generate().to_string().to_lowercase());
        let pool = open(&store, &schema).await.unwrap();
        let c = pool.get().await.unwrap();
        c.batch_execute("CREATE TABLE t (id TEXT PRIMARY KEY)")
            .await
            .unwrap();
        let in_schema: String = c
            .query_one("SELECT table_schema::text FROM information_schema.tables WHERE table_name = 't' AND table_schema = current_schema()", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(in_schema, schema);
        c.execute("INSERT INTO t VALUES ('a')", &[]).await.unwrap();
        let err: StoreError = c
            .execute("INSERT INTO t VALUES ('a')", &[])
            .await
            .unwrap_err()
            .into();
        assert!(matches!(err, StoreError::Unique(_)), "{err:?}");
        c.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();

        let mut gone = store.clone();
        gone.url = "postgres://nobody@127.0.0.1:1/none".into();
        gone.connect_timeout_ms = 500;
        assert!(matches!(
            open(&gone, "x").await.unwrap_err(),
            StoreError::Unavailable(_)
        ));
    }
}

#[cfg(test)]
mod json_tests {
    use super::without_nul;

    #[test]
    fn nul_escapes_are_replaced() {
        assert_eq!(without_nul(r#"{"a":"x"}"#), r#"{"a":"x"}"#);
        assert_eq!(without_nul(r#"{"a":"x\u0000y"}"#), r#"{"a":"x\uFFFDy"}"#);
        // An escaped backslash followed by the text `u0000` stays.
        assert_eq!(without_nul(r#"{"a":"\\u0000"}"#), r#"{"a":"\\u0000"}"#);
        assert_eq!(
            without_nul(r#"["\\\u0000é\u0000"]"#),
            r#"["\\\uFFFDé\uFFFD"]"#
        );
    }
}
