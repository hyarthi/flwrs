//! MySQL and MariaDB (feature `sql-mysql`): mysql_async connections in its
//! pool, TLS through rustls (aws-lc-rs), statements prepared to describe them
//! (the server types every column, expressions too; parameters it
//! doesn't type, so they're bound by their values' own types), values in
//! the binary protocol.
//!
//! Each connection works in UTC (`time_zone = '+00:00'`), so `TIMESTAMP`
//! columns read and write as UTC and `DATETIME`s are taken as UTC too. The
//! statement timeout is MySQL's `max_execution_time` (it bounds `SELECT`s
//! only) or MariaDB's `max_statement_time` (every statement); which one
//! the server is, a first connection finds out before the pool is made.

use super::columns::Column;
use super::params::{self, Placeholders};
use super::{Credentials, Described, MysqlConfig, SqlError, TlsMode};
use flwrs_plugin::schema::payload::{FieldDefinition, field_type::Enum as FieldType};
use flwrs_types::value::Value;
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, SslOpts, TxOpts};
use std::time::Duration;
use tokio::sync::OnceCell;

pub use mysql_async;

/// How long a caller waits for a pooled connection.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The character set number of binary strings (`BINARY`, `BLOB`, …).
const BINARY_CHARSET: u16 = 63;

/// A database error, with whether trying again may help: a broken or
/// refused connection, a deadlock or a lock wait that ran out, a server
/// shutting down or out of connections, a statement that ran out of time,
/// a server that's read-only for now (a failover).
pub fn error(e: &mysql_async::Error) -> SqlError {
    use mysql_async::{DriverError as D, Error as E};
    match e {
        E::Server(s) => SqlError {
            message: format!("{} (MySQL {}, {})", s.message, s.code, s.state),
            retryable: retryable_code(s.code),
        },
        E::Io(_) => SqlError::retryable(format!("the connection: {e}")),
        E::Driver(D::ConnectionClosed | D::PoolDisconnected | D::PacketOutOfOrder) => {
            SqlError::retryable(format!("the connection: {e}"))
        }
        other => SqlError::permanent(other.to_string()),
    }
}

/// Whether a server error code says trying again may help.
pub(crate) fn retryable_code(code: u16) -> bool {
    matches!(
        code,
        1040 // too many connections
            | 1053 // server shutdown in progress
            | 1205 // lock wait timeout
            | 1213 // deadlock
            | 1290 | 1836 | 1792 // read-only for now (--read-only, a failover)
            | 1317 // query interrupted
            | 1927 // MariaDB: connection killed
            | 1969 // MariaDB: max_statement_time exceeded
            | 3024 // MySQL: max_execution_time exceeded
            | 4031 // MySQL: disconnected for inactivity
    )
}

/// A pool of connections to one server.
pub struct Mysql {
    opts: Box<OptsBuilder>,
    statement_timeout_ms: u64,
    connect_timeout: Duration,
    /// The pool, made on first use: (pool, whether the server is MariaDB).
    pool: OnceCell<(Pool, bool)>,
    label: String,
    /// The URL's database.
    db: Option<String>,
}

impl Mysql {
    /// Connects (the first connection is opened here, so a server that
    /// can't be reached fails now).
    pub async fn connect(
        config: &MysqlConfig,
        credentials: &Credentials,
    ) -> Result<Self, SqlError> {
        let mysql = Self::new(config, credentials)?;
        drop(mysql.conn().await?);
        Ok(mysql)
    }

    /// The pool, connecting when a connection is first asked for (a
    /// plugin starts while its database is down; its events wait).
    pub fn new(config: &MysqlConfig, credentials: &Credentials) -> Result<Self, SqlError> {
        // mysql_async's TLS asks rustls for the process' provider.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let url = Opts::from_url(&config.url)
            .map_err(|e| SqlError::permanent(format!("connection.url: {e}")))?;
        let label = format!(
            "mysql {}:{}/{}",
            url.ip_or_hostname(),
            url.tcp_port(),
            url.db_name().unwrap_or("")
        );
        let db = url.db_name().map(str::to_string);
        let max = config.max_connections.unwrap_or(4).max(1);
        let mut opts = OptsBuilder::from_opts(url)
            .pool_opts(
                PoolOpts::default()
                    .with_constraints(PoolConstraints::new(0, max).expect("0 ≤ max")),
            )
            // UPDATE counts the rows it matched, as other databases do.
            .client_found_rows(true)
            .prefer_socket(false);
        if let Some(password) = &credentials.password {
            opts = opts.pass(Some(password.clone()));
        }
        opts = match config.tls {
            TlsMode::Disable => opts.ssl_opts(None::<SslOpts>),
            TlsMode::VerifyFull => {
                let mut ssl = SslOpts::default();
                if let Some(ca) = &credentials.ca {
                    ssl = ssl
                        .with_root_certs(vec![ca.clone().into()])
                        .with_disable_built_in_roots(true);
                }
                match (&credentials.cert, &credentials.key) {
                    (Some(cert), Some(key)) => {
                        ssl = ssl.with_client_identity(Some(mysql_async::ClientIdentity::new(
                            cert.clone().into(),
                            key.clone().into(),
                        )));
                    }
                    (None, None) => {}
                    _ => {
                        return Err(SqlError::permanent(
                            "tls_cert and tls_key: both, or neither",
                        ));
                    }
                }
                opts.ssl_opts(Some(ssl))
            }
        };
        Ok(Mysql {
            opts: Box::new(opts),
            statement_timeout_ms: config.statement_timeout_ms.unwrap_or(30_000),
            connect_timeout: Duration::from_millis(config.connect_timeout_ms.unwrap_or(10_000)),
            pool: OnceCell::new(),
            label,
            db,
        })
    }

    /// Where it connects to, for logs.
    pub fn describe(&self) -> &str {
        &self.label
    }

    /// The URL's database, if it names one.
    pub fn db_name(&self) -> Option<&str> {
        self.db.as_deref()
    }

    /// Whether the server is MariaDB (known once connected).
    pub fn is_mariadb(&self) -> Option<bool> {
        self.pool.get().map(|(_, m)| *m)
    }

    async fn pool(&self) -> Result<&Pool, SqlError> {
        let (pool, _) = self
            .pool
            .get_or_try_init(|| async {
                let mut probe = self.open((*self.opts).clone()).await?;
                let version: Option<String> = probe
                    .query_first("SELECT VERSION()")
                    .await
                    .map_err(|e| error(&e))?;
                let _ = probe.disconnect().await;
                let mariadb = version.unwrap_or_default().contains("MariaDB");
                let ms = self.statement_timeout_ms;
                let timeout = if mariadb {
                    format!("SET SESSION max_statement_time = {}", ms as f64 / 1000.0)
                } else {
                    format!("SET SESSION max_execution_time = {ms}")
                };
                let opts = (*self.opts).clone().setup(vec![
                    "SET SESSION time_zone = '+00:00'".to_string(),
                    timeout,
                ]);
                Ok::<_, SqlError>((Pool::new(opts), mariadb))
            })
            .await?;
        Ok(pool)
    }

    async fn open(&self, opts: OptsBuilder) -> Result<Conn, SqlError> {
        tokio::time::timeout(self.connect_timeout, Conn::new(opts))
            .await
            .map_err(|_| SqlError::retryable(format!("{}: no answer in time", self.label)))?
            .map_err(|e| error(&e))
    }

    /// A connection of its own, outside the pool and without the pool's
    /// set-up (the binary log's).
    #[cfg_attr(
        not(feature = "sql-mysql-cdc"),
        allow(dead_code, reason = "the change stream's")
    )]
    pub(crate) async fn unpooled(&self) -> Result<Conn, SqlError> {
        self.open((*self.opts).clone()).await
    }

    /// A pooled connection.
    pub async fn conn(&self) -> Result<Conn, SqlError> {
        let pool = self.pool().await?;
        tokio::time::timeout(self.connect_timeout + WAIT_TIMEOUT, pool.get_conn())
            .await
            .map_err(|_| SqlError::retryable("the connection pool: no connection in time"))?
            .map_err(|e| error(&e))
    }

    /// The statement's parameters and columns (nothing runs).
    /// `Err(Ok(problems))`: the statement is wrong; `Err(Err(e))`: the
    /// database couldn't be asked.
    pub async fn describe_sql(
        &self,
        sql: &str,
    ) -> Result<Described, Result<Vec<String>, SqlError>> {
        let statement = params::parse(sql, Placeholders::Positional).map_err(|e| Ok(vec![e]))?;
        let mut conn = self.conn().await.map_err(Err)?;
        let prepared = match conn.prep(statement.sql.as_str()).await {
            Ok(s) => s,
            Err(e) => {
                let e = error(&e);
                return Err(if e.retryable {
                    Err(e)
                } else {
                    Ok(vec![e.message])
                });
            }
        };
        let count = prepared.num_params() as usize;
        if count != statement.params.len() {
            return Err(Ok(vec![format!(
                "{count} parameters where {} were named (MySQL's own ? parameters aren't taken: use :name)",
                statement.params.len()
            )]));
        }
        let columns = prepared.columns().iter().map(column).collect();
        Ok(Described {
            sql: statement.sql,
            param_types: vec![String::new(); count],
            params: statement.params,
            columns,
        })
    }

    /// Rows of `sql` with `params`, each a value per column, read as the
    /// columns' fields (`columns`: as described).
    pub async fn query(
        &self,
        sql: &str,
        params: Vec<Value>,
        columns: &[Column],
    ) -> Result<Vec<Vec<Value>>, SqlError> {
        let params = bind(&params)?;
        let mut conn = self.conn().await?;
        let rows: Vec<mysql_async::Row> = conn.exec(sql, params).await.map_err(|e| error(&e))?;
        rows.into_iter()
            .map(|row| {
                row.unwrap()
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| match columns.get(i) {
                        Some(c) => read(v, &c.field)
                            .map_err(|e| SqlError::permanent(format!("column {:?}: {e}", c.name))),
                        None => read(v, &FieldDefinition::default()).map_err(SqlError::permanent),
                    })
                    .collect()
            })
            .collect()
    }

    /// `sql` with `params`: the rows it changed.
    pub async fn execute(&self, sql: &str, params: Vec<Value>) -> Result<u64, SqlError> {
        let params = bind(&params)?;
        let mut conn = self.conn().await?;
        conn.exec_drop(sql, params).await.map_err(|e| error(&e))?;
        Ok(conn.affected_rows())
    }

    /// `sql` once per parameter list, in one transaction.
    pub async fn execute_all(&self, sql: &str, batch: Vec<Vec<Value>>) -> Result<(), SqlError> {
        let batch: Vec<_> = batch.iter().map(|p| bind(p)).collect::<Result<_, _>>()?;
        let mut conn = self.conn().await?;
        let mut tx = conn
            .start_transaction(TxOpts::default())
            .await
            .map_err(|e| error(&e))?;
        for params in batch {
            tx.exec_drop(sql, params).await.map_err(|e| error(&e))?;
        }
        tx.commit().await.map_err(|e| error(&e))
    }
}

/// A described column: its field and its type's name.
fn column(c: &mysql_async::Column) -> Column {
    let name = c.name_str().into_owned();
    let (t, db_type) = field_type(
        c.column_type(),
        c.flags(),
        c.character_set(),
        c.column_length(),
    );
    Column {
        field: FieldDefinition {
            key: name.clone(),
            r#type: t.unwrap_or(FieldType::String) as i32,
            ..Default::default()
        },
        name,
        db_type: db_type.to_string(),
        dynamic: t.is_none(),
    }
}

/// A column type's field (None: `NULL`, a type it can't know) and its
/// name for messages. `TINYINT(1)` and `BIT(1)` are booleans (MySQL's
/// `BOOLEAN`); `DECIMAL`s, dates and times are text, as Postgres' are.
pub fn field_type(
    t: ColumnType,
    flags: ColumnFlags,
    charset: u16,
    length: u32,
) -> (Option<FieldType>, &'static str) {
    use ColumnType as C;
    use FieldType as F;
    let unsigned = flags.contains(ColumnFlags::UNSIGNED_FLAG);
    let binary = charset == BINARY_CHARSET;
    match t {
        C::MYSQL_TYPE_TINY if length == 1 => (Some(F::Bool), "tinyint(1)"),
        C::MYSQL_TYPE_TINY | C::MYSQL_TYPE_SHORT | C::MYSQL_TYPE_INT24 | C::MYSQL_TYPE_LONG => {
            if unsigned {
                (Some(F::U32), "int unsigned")
            } else {
                (Some(F::I32), "int")
            }
        }
        C::MYSQL_TYPE_LONGLONG if unsigned => (Some(F::U64), "bigint unsigned"),
        C::MYSQL_TYPE_LONGLONG => (Some(F::I64), "bigint"),
        C::MYSQL_TYPE_YEAR => (Some(F::I32), "year"),
        C::MYSQL_TYPE_BIT if length == 1 => (Some(F::Bool), "bit(1)"),
        C::MYSQL_TYPE_BIT => (Some(F::U64), "bit"),
        C::MYSQL_TYPE_FLOAT => (Some(F::F32), "float"),
        C::MYSQL_TYPE_DOUBLE => (Some(F::F64), "double"),
        C::MYSQL_TYPE_DECIMAL | C::MYSQL_TYPE_NEWDECIMAL => (Some(F::String), "decimal"),
        C::MYSQL_TYPE_TIMESTAMP | C::MYSQL_TYPE_TIMESTAMP2 => (Some(F::Datetime), "timestamp"),
        C::MYSQL_TYPE_DATETIME | C::MYSQL_TYPE_DATETIME2 => (Some(F::Datetime), "datetime"),
        C::MYSQL_TYPE_DATE | C::MYSQL_TYPE_NEWDATE => (Some(F::String), "date"),
        C::MYSQL_TYPE_TIME | C::MYSQL_TYPE_TIME2 => (Some(F::String), "time"),
        C::MYSQL_TYPE_JSON => (Some(F::String), "json"),
        C::MYSQL_TYPE_ENUM => (Some(F::String), "enum"),
        C::MYSQL_TYPE_SET => (Some(F::String), "set"),
        C::MYSQL_TYPE_GEOMETRY => (Some(F::Bytes), "geometry"),
        C::MYSQL_TYPE_VECTOR => (Some(F::Bytes), "vector"),
        C::MYSQL_TYPE_VARCHAR
        | C::MYSQL_TYPE_VAR_STRING
        | C::MYSQL_TYPE_STRING
        | C::MYSQL_TYPE_TINY_BLOB
        | C::MYSQL_TYPE_MEDIUM_BLOB
        | C::MYSQL_TYPE_LONG_BLOB
        | C::MYSQL_TYPE_BLOB => {
            if flags.contains(ColumnFlags::ENUM_FLAG) {
                (Some(F::String), "enum")
            } else if flags.contains(ColumnFlags::SET_FLAG) {
                (Some(F::String), "set")
            } else if binary {
                (Some(F::Bytes), "blob")
            } else {
                (Some(F::String), "text")
            }
        }
        _ => (None, "unknown"),
    }
}

/// A value from the server read as its column's field (a default field,
/// `UNDEFINED`: as it comes).
pub fn read(v: mysql_async::Value, def: &FieldDefinition) -> Result<Value, String> {
    use FieldType as F;
    use mysql_async::Value as M;
    let want = F::try_from(def.r#type).unwrap_or(F::Undefined);
    let int = |n: i128| -> Result<Value, String> {
        let out_of = || format!("{n} doesn't fit {want:?}");
        Ok(match want {
            F::Bool => Value::Bool(n != 0),
            F::I32 => Value::I32(i32::try_from(n).map_err(|_| out_of())?),
            F::U32 => Value::U32(u32::try_from(n).map_err(|_| out_of())?),
            F::I64 => Value::I64(i64::try_from(n).map_err(|_| out_of())?),
            F::U64 => Value::U64(u64::try_from(n).map_err(|_| out_of())?),
            F::F32 => Value::F32(n as f32),
            F::F64 => Value::F64(n as f64),
            F::String => Value::String(n.to_string()),
            _ => match i64::try_from(n) {
                Ok(i) => Value::I64(i),
                Err(_) => Value::U64(u64::try_from(n).map_err(|_| out_of())?),
            },
        })
    };
    match v {
        M::NULL => Ok(Value::Null),
        M::Int(n) => int(n as i128),
        M::UInt(n) => int(n as i128),
        M::Float(f) => Ok(match want {
            F::F64 => Value::F64(f as f64),
            F::String => Value::String(f.to_string()),
            _ => Value::F32(f),
        }),
        M::Double(f) => Ok(match want {
            F::F32 => Value::F32(f as f32),
            F::String => Value::String(f.to_string()),
            _ => Value::F64(f),
        }),
        M::Bytes(b) => match want {
            F::Bytes => Ok(Value::Bytes(b)),
            // BIT(n): big-endian bytes.
            F::Bool | F::U64 if b.len() <= 8 => {
                let n = b.iter().fold(0u64, |acc, x| acc << 8 | u64::from(*x));
                int(n as i128)
            }
            F::F32 | F::F64 | F::I32 | F::U32 | F::I64 | F::U64 | F::Bool => {
                // Numbers in the text protocol, DECIMALs read as a number.
                let text = String::from_utf8_lossy(&b);
                if let Ok(n) = text.parse::<i128>() {
                    int(n)
                } else {
                    let f: f64 = text
                        .parse()
                        .map_err(|_| format!("{text:?} isn't a number"))?;
                    Ok(if want == F::F32 {
                        Value::F32(f as f32)
                    } else {
                        Value::F64(f)
                    })
                }
            }
            _ => String::from_utf8(b)
                .map(Value::String)
                .map_err(|e| format!("not UTF-8 text: {e}")),
        },
        M::Date(y, mo, d, h, mi, s, us) => {
            if want != F::Datetime {
                let date = format!("{y:04}-{mo:02}-{d:02}");
                return Ok(Value::String(if (h, mi, s, us) == (0, 0, 0, 0) {
                    date
                } else if us == 0 {
                    format!("{date} {h:02}:{mi:02}:{s:02}")
                } else {
                    format!("{date} {h:02}:{mi:02}:{s:02}.{us:06}")
                }));
            }
            if y == 0 || mo == 0 || d == 0 {
                // MySQL's zero date: no time at all.
                return Ok(Value::Null);
            }
            let time = jiff::civil::DateTime::new(
                y as i16,
                mo as i8,
                d as i8,
                h as i8,
                mi as i8,
                s as i8,
                us as i32 * 1000,
            )
            .and_then(|t| t.to_zoned(jiff::tz::TimeZone::UTC))
            .map_err(|e| format!("{y}-{mo}-{d} {h}:{mi}:{s}: {e}"))?
            .timestamp();
            Ok(Value::DateTime(pbjson_types::Timestamp {
                seconds: time.as_second(),
                nanos: time.subsec_nanosecond(),
            }))
        }
        M::Time(negative, days, h, mi, s, us) => {
            let hours = days * 24 + h as u32;
            let sign = if negative { "-" } else { "" };
            Ok(Value::String(if us == 0 {
                format!("{sign}{hours:02}:{mi:02}:{s:02}")
            } else {
                format!("{sign}{hours:02}:{mi:02}:{s:02}.{us:06}")
            }))
        }
    }
}

fn bind(params: &[Value]) -> Result<mysql_async::Params, SqlError> {
    if params.is_empty() {
        return Ok(mysql_async::Params::Empty);
    }
    params
        .iter()
        .enumerate()
        .map(|(i, v)| {
            sql_value(v).map_err(|e| SqlError::permanent(format!("parameter {}: {e}", i + 1)))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(mysql_async::Params::Positional)
}

/// A value as MySQL takes it: integers (booleans as 0 / 1), floats, text,
/// bytes, datetimes (UTC, microseconds); objects, maps and arrays as JSON.
pub fn sql_value(v: &Value) -> Result<mysql_async::Value, String> {
    use mysql_async::Value as M;
    Ok(match v {
        Value::Null => M::NULL,
        Value::Bool(b) => M::Int(*b as i64),
        Value::I32(n) => M::Int(*n as i64),
        Value::U32(n) => M::UInt(*n as u64),
        Value::I64(n) => M::Int(*n),
        Value::U64(n) => M::UInt(*n),
        Value::F32(f) => M::Float(*f),
        Value::F64(f) => M::Double(*f),
        Value::String(s) => M::Bytes(s.clone().into_bytes()),
        Value::Bytes(b) => M::Bytes(b.clone()),
        Value::DateTime(t) => {
            let time = jiff::Timestamp::new(t.seconds, t.nanos)
                .map_err(|e| format!("{t:?} isn't a time MySQL can hold: {e}"))?;
            let c = time.to_zoned(jiff::tz::TimeZone::UTC).datetime();
            if c.year() < 1000 {
                return Err(format!("{time}: MySQL's times start at year 1000"));
            }
            M::Date(
                c.year() as u16,
                c.month() as u8,
                c.day() as u8,
                c.hour() as u8,
                c.minute() as u8,
                c.second() as u8,
                (c.subsec_nanosecond() / 1000) as u32,
            )
        }
        other => M::Bytes(flwrs_types::json::encode(other)?.into_bytes()),
    })
}

/// Tests: the servers `FLWRS_TEST_MYSQL` and `FLWRS_TEST_MARIADB` name
/// (URLs; plain TCP), each as a fresh database `test_<ulid>` (made here;
/// the server's user needs CREATE), named in the URL returned, each with
/// the clean-up that drops it: keep it as long as the database is used.
#[doc(hidden)]
pub async fn test_configs() -> Vec<(String, MysqlConfig, super::testing::Cleanup)> {
    let mut out = vec![];
    for var in ["FLWRS_TEST_MYSQL", "FLWRS_TEST_MARIADB"] {
        let Ok(url) = std::env::var(var) else {
            continue;
        };
        let (config, cleanup) = test_database(&url).await;
        out.push((var.to_string(), config, cleanup));
    }
    out
}

/// Tests: a fresh database on the server at `url`, as a config, and the
/// clean-up that drops it.
#[doc(hidden)]
pub async fn test_database(url: &str) -> (MysqlConfig, super::testing::Cleanup) {
    let name = super::testing::test_name();
    let opts = Opts::from_url(url).expect("a MySQL URL");
    let mut conn = Conn::new(OptsBuilder::from_opts(opts.clone()).prefer_socket(false))
        .await
        .expect("the test server");
    conn.query_drop(format!("CREATE DATABASE `{name}`"))
        .await
        .expect("a test database");
    let _ = conn.disconnect().await;
    let mut parsed = url::Url::parse(url).expect("a MySQL URL");
    parsed.set_path(&format!("/{name}"));
    (
        MysqlConfig {
            url: parsed.to_string(),
            tls: TlsMode::Disable,
            max_connections: None,
            connect_timeout_ms: None,
            statement_timeout_ms: None,
        },
        drop_later(url, &name),
    )
}

/// Tests: drops the database `name` on the server at `url` when the
/// returned clean-up is dropped, and what tests killed before their end
/// left ([`super::testing::stale`]).
#[doc(hidden)]
pub fn drop_later(url: &str, name: &str) -> super::testing::Cleanup {
    let url = url.to_string();
    let name = name.to_string();
    super::testing::Cleanup::new(move || async move {
        let Ok(opts) = Opts::from_url(&url) else {
            return;
        };
        let opts = OptsBuilder::from_opts(opts)
            .db_name(None::<String>)
            .prefer_socket(false);
        let Ok(mut conn) = Conn::new(opts).await else {
            return;
        };
        let _ = conn.query_drop("SET SESSION lock_wait_timeout = 5").await;
        let mut names = vec![name];
        if let Ok(found) = conn
            .query::<String, _>(
                "SELECT schema_name FROM information_schema.schemata \
                 WHERE schema_name LIKE 'test!_%' ESCAPE '!'",
            )
            .await
        {
            names.extend(found.into_iter().filter(|n| super::testing::stale(n)));
        }
        for name in names {
            if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                let _ = conn
                    .query_drop(format!("DROP DATABASE IF EXISTS `{name}`"))
                    .await;
            }
        }
        let _ = conn.disconnect().await;
    })
}

#[cfg(feature = "sql-mysql-cdc")]
pub mod cdc;

#[cfg(test)]
mod tests;
