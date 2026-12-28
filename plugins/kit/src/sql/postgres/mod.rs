//! Postgres (feature `sql-postgres`): tokio-postgres connections in a
//! deadpool pool, TLS through rustls (aws-lc-rs), statements described before
//! they run (their parameters' and columns' types, from the server), and
//! values in the binary format both ways ([`codec`]).

#[cfg(feature = "sql-cdc")]
pub mod cdc;
pub mod codec;

use super::columns::Column;
use super::params::{self, ParamRef, Placeholders};
use super::{Credentials, Described, PostgresConfig, SqlError, TlsMode, bounded};
use codec::{Param, check_param, field_of};
use deadpool_postgres::{
    GenericClient, Manager, ManagerConfig, Object, Pool, RecyclingMethod, Runtime,
};
use flwrs_types::value::Value;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::time::Duration;
use tokio_postgres::types::Type;

pub use deadpool_postgres;
pub use tokio_postgres;

/// How long a caller waits for a pooled connection.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// A database error, with whether trying again may help: connection
/// problems, serialization failures, deadlocks, a server shutting down or
/// out of resources, a cancelled (timed-out) statement.
pub fn error(e: &tokio_postgres::Error) -> SqlError {
    let Some(db) = e.as_db_error() else {
        // No answer from the server: a broken or closed connection.
        return SqlError::retryable(format!("the connection: {e}"));
    };
    let code = db.code().code();
    // Not a passing problem: a pooler that doesn't take what we send at
    // start-up won't take it next time.
    let refused_option = code == "08P01" && db.message().contains("unsupported startup parameter");
    let retryable = retryable_code(code) && !refused_option;
    let mut message = format!("{} ({code})", db.message());
    if let Some(detail) = db.detail() {
        message.push_str(&format!(": {detail}"));
    }
    if let Some(hint) = db.hint() {
        message.push_str(&format!(" (hint: {hint})"));
    }
    if refused_option {
        message.push_str(
            ": a pooler such as PgBouncer: turn on the connection's pooler setting (and leave start-up options it doesn't know out of the URL)",
        );
    } else if matches!(code, "26000" | "42P05") {
        message.push_str(
            ": behind PgBouncer, prepared statements need version 1.21 or newer and max_prepared_statements above 0",
        );
    }
    SqlError { message, retryable }
}

/// Whether a SQLSTATE says trying again may help: connection problems
/// (08), insufficient resources (53), serialization failures and deadlocks,
/// a server shutting down or starting, a cancelled statement, a lock not
/// available, an object in use (a replication slot another session holds).
pub(crate) fn retryable_code(code: &str) -> bool {
    code.starts_with("08")
        || code.starts_with("53")
        || matches!(
            code,
            "40001" | "40P01" | "57P01" | "57P02" | "57P03" | "57014" | "55P03" | "55006"
        )
}

fn pool_error(e: deadpool_postgres::PoolError) -> SqlError {
    match e {
        deadpool_postgres::PoolError::Backend(e) => error(&e),
        other => SqlError::retryable(format!("the connection pool: {other}")),
    }
}

fn connect_timeout(config: &PostgresConfig) -> Duration {
    Duration::from_millis(config.connect_timeout_ms.unwrap_or(10_000))
}

/// In ms; 0: none.
fn statement_timeout(config: &PostgresConfig) -> u64 {
    config.statement_timeout_ms.unwrap_or(30_000)
}

/// A pool of connections to one server.
pub struct Postgres {
    pool: Pool,
    label: String,
    /// What a connection of its own (LISTEN) is opened with (`None`: only
    /// a pooler is known).
    direct: Option<Opener>,
    /// Behind a pooler: the statement timeout, kept here.
    own_timeout: Option<Duration>,
    tls: Option<tokio_postgres_rustls::MakeRustlsConnect>,
}

/// What a connection is opened with.
type Opener = (
    tokio_postgres::Config,
    Option<tokio_postgres_rustls::MakeRustlsConnect>,
);

/// Stops the statement a connection runs ([`Postgres::watch`]).
pub(crate) struct Watch {
    token: tokio_postgres::CancelToken,
    tls: Option<tokio_postgres_rustls::MakeRustlsConnect>,
}

impl Watch {
    pub(crate) async fn stop(self) {
        let _ = match self.tls {
            None => self.token.cancel_query(tokio_postgres::NoTls).await,
            Some(tls) => self.token.cancel_query(tls).await,
        };
    }
}

impl Postgres {
    /// Connects (the first connection is opened here, so a server that
    /// can't be reached fails now).
    pub async fn connect(
        config: &PostgresConfig,
        credentials: &Credentials,
    ) -> Result<Self, SqlError> {
        let postgres = Self::new(config, credentials)?;
        drop(postgres.client().await?);
        Ok(postgres)
    }

    /// The pool, connecting when a connection is first asked for (a
    /// plugin starts while its database is down; its events wait).
    pub fn new(config: &PostgresConfig, credentials: &Credentials) -> Result<Self, SqlError> {
        let (pg, tls) = Self::opener(config, credentials)?;
        let direct = match config.direct() {
            Some(direct) if config.pooler => Some(Self::opener(&direct, credentials)?),
            Some(_) => Some((pg.clone(), tls.clone())),
            None => None,
        };
        let hosts: Vec<String> = pg
            .get_hosts()
            .iter()
            .map(|h| match h {
                tokio_postgres::config::Host::Tcp(h) => h.clone(),
                #[cfg(unix)]
                tokio_postgres::config::Host::Unix(p) => p.display().to_string(),
            })
            .collect();
        let label = format!(
            "postgres {}/{}",
            hosts.join(","),
            pg.get_dbname().unwrap_or("")
        );
        let manager_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let manager = match &tls {
            None => Manager::from_config(pg, tokio_postgres::NoTls, manager_config),
            Some(tls) => Manager::from_config(pg, tls.clone(), manager_config),
        };
        let pool = Pool::builder(manager)
            .max_size(config.max_connections.unwrap_or(4).max(1))
            .wait_timeout(Some(WAIT_TIMEOUT))
            .create_timeout(Some(connect_timeout(config)))
            .runtime(Runtime::Tokio1)
            .build()
            .map_err(|e| SqlError::permanent(e.to_string()))?;
        let own_timeout = Some(statement_timeout(config))
            .filter(|ms| config.pooler && *ms > 0)
            .map(Duration::from_millis);
        Ok(Postgres {
            pool,
            label,
            direct,
            own_timeout,
            tls,
        })
    }

    /// What `config`'s connections are opened with.
    fn opener(config: &PostgresConfig, credentials: &Credentials) -> Result<Opener, SqlError> {
        let mut pg: tokio_postgres::Config = config
            .url
            .parse()
            .map_err(|e| SqlError::permanent(format!("connection.url: {e}")))?;
        if let Some(password) = &credentials.password {
            pg.password(password);
        }
        pg.connect_timeout(connect_timeout(config))
            .application_name(config.application_name.as_deref().unwrap_or("flwrs"));
        // A pooler refuses it (its server connections are shared): kept
        // here then.
        if !config.pooler {
            // After the URL's own options (a search path, say), not instead.
            let own = pg
                .get_options()
                .map(|o| format!("{o} "))
                .unwrap_or_default();
            pg.options(format!(
                "{own}-c statement_timeout={}",
                statement_timeout(config)
            ));
        }
        let tls = match config.tls {
            TlsMode::Disable => {
                pg.ssl_mode(tokio_postgres::config::SslMode::Disable);
                None
            }
            TlsMode::VerifyFull => {
                pg.ssl_mode(tokio_postgres::config::SslMode::Require);
                Some(tokio_postgres_rustls::MakeRustlsConnect::new(tls_config(
                    credentials,
                )?))
            }
        };
        Ok((pg, tls))
    }

    /// Where it connects to, for logs.
    pub fn describe(&self) -> &str {
        &self.label
    }

    /// A connection of its own (not pooled) listening on `channels`
    /// (`LISTEN`): their notifications, in order, until it breaks.
    pub async fn listen(&self, channels: &[String]) -> Result<Listener, SqlError> {
        let (tx, rx) = tokio::sync::mpsc::channel(LISTEN_BUFFER);
        let Some((config, tls)) = &self.direct else {
            return Err(SqlError::permanent(super::needs_direct("LISTEN")));
        };
        let client = match tls {
            None => {
                let (client, conn) = config
                    .connect(tokio_postgres::NoTls)
                    .await
                    .map_err(|e| error(&e))?;
                tokio::spawn(forward(conn, tx));
                client
            }
            Some(tls) => {
                let (client, conn) = config.connect(tls.clone()).await.map_err(|e| error(&e))?;
                tokio::spawn(forward(conn, tx));
                client
            }
        };
        for channel in channels {
            let sql = format!("LISTEN \"{}\"", channel.replace('"', "\"\""));
            client.batch_execute(&sql).await.map_err(|e| error(&e))?;
        }
        Ok(Listener {
            _client: client,
            notifications: rx,
        })
    }

    /// The statement timeout, when it's kept here.
    pub(crate) fn own_timeout(&self) -> Option<Duration> {
        self.own_timeout
    }

    pub(crate) fn watch(&self, client: &Object) -> Watch {
        Watch {
            token: client.cancel_token(),
            tls: self.tls.clone(),
        }
    }

    /// Closes a connection instead of giving it back to the pool.
    pub(crate) async fn close(&self, client: Object) {
        drop(Object::take(client));
    }

    pub(crate) async fn lease(&self) -> Result<Object, SqlError> {
        self.client().await
    }

    /// Rows of `sql` with `params` ([`query`]), within the statement
    /// timeout.
    pub async fn query(&self, sql: &str, params: &[Param]) -> Result<Vec<Vec<Value>>, SqlError> {
        bounded!(self, 1, |c| query(&c, sql, params))
    }

    /// `sql` with `params`: the rows it changed ([`execute`]).
    pub async fn execute(&self, sql: &str, params: &[Param]) -> Result<u64, SqlError> {
        bounded!(self, 1, |c| execute(&c, sql, params))
    }

    /// `sql` once per parameter list, in one transaction.
    pub async fn execute_all(&self, sql: &str, batch: Vec<Vec<Param>>) -> Result<(), SqlError> {
        bounded!(self, batch.len() + 2, |c| async {
            let tx = c.transaction().await.map_err(|e| error(&e))?;
            for params in &batch {
                execute(&tx, sql, params).await?;
            }
            tx.commit().await.map_err(|e| error(&e))
        })
    }

    /// A pooled connection (behind a pooler, what runs on it has no
    /// statement timeout).
    pub async fn client(&self) -> Result<Object, SqlError> {
        self.pool.get().await.map_err(pool_error)
    }

    /// The statement's parameters and columns, as the server sees them
    /// (nothing runs). `Err(Ok(problems))`: the statement is wrong, or has
    /// types the plugin can't send or read; `Err(Err(e))`: the server
    /// couldn't be asked.
    pub async fn describe_sql(
        &self,
        sql: &str,
    ) -> Result<Described, Result<Vec<String>, SqlError>> {
        let client = self.client().await.map_err(Err)?;
        describe(&client, sql).await
    }
}

/// Notifications waiting to be read at most (more wait in the socket).
const LISTEN_BUFFER: usize = 1024;

/// A notification (`NOTIFY channel, 'payload'`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub channel: String,
    pub payload: String,
    /// The notifying backend's process id.
    pub process_id: i32,
}

/// A listening connection ([`Postgres::listen`]); dropping it closes it.
pub struct Listener {
    _client: tokio_postgres::Client,
    notifications: tokio::sync::mpsc::Receiver<Result<Notification, SqlError>>,
}

impl Listener {
    /// The next notification; an error once the connection broke (a new
    /// listener is needed, and notifications sent meanwhile are lost).
    pub async fn next(&mut self) -> Result<Notification, SqlError> {
        match self.notifications.recv().await {
            Some(n) => n,
            None => Err(SqlError::retryable("the listening connection closed")),
        }
    }
}

/// Drives a listening connection, passing its notifications on.
async fn forward<S, T>(
    mut conn: tokio_postgres::Connection<S, T>,
    tx: tokio::sync::mpsc::Sender<Result<Notification, SqlError>>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let message = std::future::poll_fn(|cx| conn.poll_message(cx)).await;
        let sent = match message {
            Some(Ok(tokio_postgres::AsyncMessage::Notification(n))) => {
                tx.send(Ok(Notification {
                    channel: n.channel().to_string(),
                    payload: n.payload().to_string(),
                    process_id: n.process_id(),
                }))
                .await
            }
            Some(Ok(_)) => Ok(()),
            Some(Err(e)) => {
                let _ = tx.send(Err(error(&e))).await;
                return;
            }
            None => return,
        };
        if sent.is_err() {
            return;
        }
    }
}

/// [`Postgres::describe_sql`] on a connection.
pub async fn describe(
    client: &impl GenericClient,
    sql: &str,
) -> Result<Described, Result<Vec<String>, SqlError>> {
    {
        let statement = params::parse(sql, Placeholders::Numbered).map_err(|e| Ok(vec![e]))?;
        let prepared = match client.prepare(&statement.sql).await {
            Ok(p) => p,
            Err(e) if e.as_db_error().is_some() => {
                let e = error(&e);
                return Err(if e.retryable {
                    Err(e)
                } else {
                    Ok(vec![e.message])
                });
            }
            Err(e) => return Err(Err(error(&e))),
        };
        let mut problems = vec![];
        let params: Vec<(ParamRef, Type)> = statement
            .params
            .into_iter()
            .zip(prepared.params().iter().cloned())
            .collect();
        for (reference, ty) in &params {
            if let Err(e) = check_param(&reference.name(), ty) {
                problems.push(format!(":{}: {e}", reference.name()));
            }
        }
        let columns: Vec<Column> = prepared
            .columns()
            .iter()
            .filter_map(|c| match field_of(c.type_()) {
                Ok(field) => Some(Column {
                    name: c.name().to_string(),
                    db_type: c.type_().name().to_string(),
                    field: flwrs_plugin::schema::payload::FieldDefinition {
                        key: c.name().to_string(),
                        ..field
                    },
                    dynamic: false,
                }),
                Err(e) => {
                    problems.push(format!("column {:?}: {e}", c.name()));
                    None
                }
            })
            .collect();
        if !problems.is_empty() {
            return Err(Ok(problems));
        }
        let (params, types): (Vec<ParamRef>, Vec<Type>) = params.into_iter().unzip();
        Ok(Described {
            sql: statement.sql,
            params,
            param_types: types.iter().map(|t| t.name().to_string()).collect(),
            columns,
        })
    }
}

/// Rows of `sql` with `params` on `client` (the statement cached per
/// connection), each a value per column.
pub async fn query(
    client: &impl GenericClient,
    sql: &str,
    params: &[Param],
) -> Result<Vec<Vec<Value>>, SqlError> {
    let statement = client.prepare_cached(sql).await.map_err(|e| error(&e))?;
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        params.iter().map(|p| p as _).collect();
    let rows = client
        .query(&statement, &refs)
        .await
        .map_err(|e| param_or_db_error(&e))?;
    rows.iter()
        .map(|row| {
            (0..row.len())
                .map(|i| {
                    row.try_get::<_, codec::Column>(i)
                        .map(|c| c.0)
                        .map_err(|e| {
                            SqlError::permanent(format!(
                                "column {:?}: {}",
                                row.columns()[i].name(),
                                source_text(&e)
                            ))
                        })
                })
                .collect()
        })
        .collect()
}

/// `sql` with `params` on `client`: the rows it changed.
pub async fn execute(
    client: &impl GenericClient,
    sql: &str,
    params: &[Param],
) -> Result<u64, SqlError> {
    let statement = client.prepare_cached(sql).await.map_err(|e| error(&e))?;
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        params.iter().map(|p| p as _).collect();
    client
        .execute(&statement, &refs)
        .await
        .map_err(|e| param_or_db_error(&e))
}

/// A value that couldn't be sent is the event's fault (never retryable).
fn param_or_db_error(e: &tokio_postgres::Error) -> SqlError {
    if e.as_db_error().is_none() && e.to_string().contains("error serializing parameter") {
        return SqlError::permanent(source_text(e));
    }
    error(e)
}

fn source_text(e: &tokio_postgres::Error) -> String {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        text.push_str(&format!(": {s}"));
        source = s.source();
    }
    text
}

/// The client's TLS: the CA given (else the public roots) and a client
/// certificate, if any.
pub(crate) fn tls_config(credentials: &Credentials) -> Result<rustls::ClientConfig, SqlError> {
    let bad = |what: &str, e: &dyn std::fmt::Display| SqlError::permanent(format!("{what}: {e}"));
    let mut roots = rustls::RootCertStore::empty();
    match &credentials.ca {
        Some(ca) => {
            for cert in CertificateDer::pem_slice_iter(ca) {
                roots
                    .add(cert.map_err(|e| bad("tls_ca", &e))?)
                    .map_err(|e| bad("tls_ca", &e))?;
            }
            if roots.is_empty() {
                return Err(SqlError::permanent("tls_ca: no certificate in it"));
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    let builder = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| SqlError::permanent(e.to_string()))?
    .with_root_certificates(roots);
    match (&credentials.cert, &credentials.key) {
        (Some(cert), Some(key)) => {
            let chain = CertificateDer::pem_slice_iter(cert)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| bad("tls_cert", &e))?;
            let key = PrivateKeyDer::from_pem_slice(key).map_err(|e| bad("tls_key", &e))?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| bad("the client certificate", &e))
        }
        (None, None) => Ok(builder.with_no_client_auth()),
        _ => Err(SqlError::permanent("tls_cert and tls_key go together")),
    }
}

/// Tests: drops what a test made under `name` on the server `config` names
/// (a schema with what's in it, a publication and an inactive replication
/// slot of that name) when the returned clean-up is dropped, and what tests
/// killed before their end left ([`super::testing::stale`]).
#[doc(hidden)]
pub fn drop_later(config: &PostgresConfig, name: &str) -> super::testing::Cleanup {
    let config = config.clone();
    let name = name.to_string();
    super::testing::Cleanup::new(move || async move {
        let Ok(pg) = Postgres::connect(&config, &Credentials::default()).await else {
            return;
        };
        let Ok(client) = pg.client().await else {
            return;
        };
        let _ = client.batch_execute("SET lock_timeout = '5s'").await;
        let mut names = std::collections::BTreeSet::from([name]);
        for sql in [
            "SELECT nspname FROM pg_namespace WHERE nspname LIKE 'test!_%' ESCAPE '!'",
            "SELECT slot_name::text FROM pg_replication_slots WHERE slot_name LIKE 'test!_%' ESCAPE '!'",
            "SELECT pubname::text FROM pg_publication WHERE pubname LIKE 'test!_%' ESCAPE '!'",
        ] {
            if let Ok(rows) = client.query(sql, &[]).await {
                names.extend(
                    rows.iter()
                        .map(|r| r.get::<_, String>(0))
                        .filter(|n| super::testing::stale(n)),
                );
            }
        }
        for name in names {
            if !name.starts_with("test_") || name.contains(['"', '\0']) {
                continue;
            }
            // A slot a session still holds is let go of for a while.
            for _ in 0..50 {
                match client
                    .query(
                        "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots \
                         WHERE slot_name = $1 AND NOT active",
                        &[&name],
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(_) => break,
                }
                let held = client
                    .query_one(
                        "SELECT count(*) FROM pg_replication_slots WHERE slot_name = $1",
                        &[&name],
                    )
                    .await
                    .map(|r| r.get::<_, i64>(0))
                    .unwrap_or(0);
                if held == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let _ = client
                .batch_execute(&format!(
                    "DROP PUBLICATION IF EXISTS \"{name}\"; DROP SCHEMA IF EXISTS \"{name}\" CASCADE"
                ))
                .await;
        }
    })
}

/// Tests: the server `FLWRS_TEST_POSTGRES` names, through a pooler when
/// `FLWRS_TEST_POSTGRES_DIRECT` names the server itself (plain TCP unless the URL
/// says `sslmode=require`), if set.
pub fn test_config() -> Option<PostgresConfig> {
    let url = std::env::var("FLWRS_TEST_POSTGRES").ok()?;
    let direct_url = std::env::var("FLWRS_TEST_POSTGRES_DIRECT").ok();
    Some(PostgresConfig {
        tls: if url.contains("sslmode=require") {
            TlsMode::VerifyFull
        } else {
            TlsMode::Disable
        },
        url,
        max_connections: None,
        connect_timeout_ms: Some(5_000),
        statement_timeout_ms: None,
        application_name: None,
        pooler: direct_url.is_some(),
        direct_url,
    })
}

#[cfg(test)]
mod tests;
