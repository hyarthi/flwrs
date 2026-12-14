//! SQLite (feature `sql-sqlite`): rusqlite connections to one database
//! file, each used on a blocking thread, a few kept open. SQLite types its
//! values per row, not per column, so a statement's columns are typed by
//! what they're declared as (the column's affinity, plus the common names
//! for booleans, datetimes and JSON), and values are read as their column's
//! field ([`columns::from_dynamic`]); an expression has no declared type
//! (`dynamic`: text unless `row_schema` says otherwise). Parameters are
//! bound by their values' own types.

use super::columns::{Column, from_dynamic};
use super::params::{self, Placeholders};
use super::{Described, SqlError, SqliteConfig};
use flwrs_plugin::schema::payload::{FieldDefinition, field_type::Enum as FieldType};
use flwrs_types::value::Value;
use parking_lot::Mutex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// A database error, with whether trying again may help: the database is
/// busy or locked, a statement ran out of time, the file can't be opened
/// (yet) or the disk is full.
pub fn error(e: &rusqlite::Error) -> SqlError {
    match e {
        rusqlite::Error::SqliteFailure(f, message) => {
            use rusqlite::ErrorCode as C;
            let retryable = matches!(
                f.code,
                C::DatabaseBusy
                    | C::DatabaseLocked
                    | C::OperationInterrupted
                    | C::CannotOpen
                    | C::DiskFull
                    | C::SystemIoFailure
                    | C::FileLockingProtocolFailed
            );
            let text = message.clone().unwrap_or_else(|| f.to_string());
            let text = if f.code == C::OperationInterrupted {
                format!("{text}: the statement ran longer than statement_timeout_ms")
            } else {
                text
            };
            SqlError {
                message: format!("{text} (SQLite {})", f.extended_code),
                retryable,
            }
        }
        other => SqlError::permanent(other.to_string()),
    }
}

/// A few connections to one database file.
pub struct Sqlite {
    config: SqliteConfig,
    idle: Arc<Mutex<Vec<Connection>>>,
    permits: Arc<Semaphore>,
    label: String,
}

impl Sqlite {
    /// Opens the file now (so a missing one fails here).
    pub async fn connect(config: &SqliteConfig) -> Result<Self, SqlError> {
        let lite = Self::new(config);
        lite.call(|_| Ok(())).await?;
        Ok(lite)
    }

    /// Connections opened when first needed (a plugin starts while its
    /// file isn't there yet; its events wait).
    pub fn new(config: &SqliteConfig) -> Self {
        Sqlite {
            label: format!("sqlite {}", config.path),
            permits: Arc::new(Semaphore::new(config.max_connections.unwrap_or(4).max(1))),
            idle: Arc::default(),
            config: config.clone(),
        }
    }

    /// Where it connects to, for logs.
    pub fn describe(&self) -> &str {
        &self.label
    }

    fn open(config: &SqliteConfig) -> Result<Connection, SqlError> {
        // A plain path (no URI syntax), never created.
        let flags = OpenFlags::SQLITE_OPEN_NO_MUTEX
            | if config.read_only {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            } else {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            };
        let path = std::path::Path::new(&config.path);
        let conn = Connection::open_with_flags(path, flags).map_err(|e| {
            let mut e = error(&e);
            if !path.exists() {
                e = SqlError::retryable(format!("{}: no such file", config.path));
            }
            e
        })?;
        conn.busy_timeout(Duration::from_millis(
            config.busy_timeout_ms.unwrap_or(5_000),
        ))
        .map_err(|e| error(&e))?;
        conn.pragma_update(None, "foreign_keys", config.foreign_keys.unwrap_or(true))
            .map_err(|e| error(&e))?;
        conn.set_prepared_statement_cache_capacity(64);
        Ok(conn)
    }

    /// `f` on a connection, on a blocking thread, interrupted after the
    /// statement timeout.
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, SqlError> + Send + 'static,
    ) -> Result<T, SqlError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| SqlError::retryable("closed"))?;
        let idle = self.idle.clone();
        let config = self.config.clone();
        let taken = idle.lock().pop();
        let mut conn = match taken {
            Some(c) => c,
            None => {
                let config = config.clone();
                tokio::task::spawn_blocking(move || Self::open(&config))
                    .await
                    .map_err(|e| SqlError::retryable(e.to_string()))??
            }
        };
        let interrupt = conn.get_interrupt_handle();
        let timeout = config.statement_timeout_ms.unwrap_or(30_000);
        let job = tokio::task::spawn_blocking(move || {
            let result = f(&mut conn);
            (conn, result)
        });
        let guard = (timeout > 0).then(|| {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(timeout)).await;
                interrupt.interrupt();
            })
        });
        let joined = job.await;
        if let Some(g) = guard {
            g.abort();
        }
        let (conn, result) = joined.map_err(|e| SqlError::retryable(e.to_string()))?;
        // A connection left in a transaction (a failure mid-way) goes.
        if conn.is_autocommit() {
            idle.lock().push(conn);
        }
        result
    }

    /// The statement's parameters and columns (nothing runs).
    /// `Err(Ok(problems))`: the statement is wrong; `Err(Err(e))`: the
    /// database couldn't be opened.
    pub async fn describe_sql(
        &self,
        sql: &str,
    ) -> Result<Described, Result<Vec<String>, SqlError>> {
        let statement = params::parse(sql, Placeholders::Indexed).map_err(|e| Ok(vec![e]))?;
        let checked = statement.sql.clone();
        let described: Result<(Vec<Column>, usize), String> = self
            .call(move |conn| match conn.prepare(&checked) {
                Ok(stmt) => Ok(Ok(describe(&stmt))),
                Err(rusqlite::Error::MultipleStatement) => {
                    Ok(Err("one statement only (it goes on after a ;)".into()))
                }
                Err(e) => {
                    let e = error(&e);
                    if e.retryable {
                        Err(e)
                    } else {
                        Ok(Err(e.message))
                    }
                }
            })
            .await
            .map_err(Err)?;
        let (columns, count) = described.map_err(|p| Ok(vec![p]))?;
        let mut problems = vec![];
        if count != statement.params.len() {
            problems.push(format!(
                "{count} parameters where {} were named (SQLite's own @name, $name or ? parameters aren't taken: use :name)",
                statement.params.len()
            ));
        }
        if !problems.is_empty() {
            return Err(Ok(problems));
        }
        Ok(Described {
            sql: statement.sql,
            param_types: vec![String::new(); statement.params.len()],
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
        columns: Arc<Vec<Column>>,
    ) -> Result<Vec<Vec<Value>>, SqlError> {
        let sql = sql.to_string();
        self.call(move |conn| {
            let mut stmt = conn.prepare_cached(&sql).map_err(|e| error(&e))?;
            bind(&mut stmt, &params)?;
            let n = stmt.column_count();
            let mut rows = stmt.raw_query();
            let mut out = vec![];
            while let Some(row) = rows.next().map_err(|e| error(&e))? {
                let mut values = Vec::with_capacity(n);
                for i in 0..n {
                    let raw = natural(row.get_ref(i).map_err(|e| error(&e))?);
                    values.push(match columns.get(i) {
                        Some(c) if !c.dynamic => from_dynamic(raw, &c.field).map_err(|e| {
                            SqlError::permanent(format!("column {:?}: {e}", c.name))
                        })?,
                        _ => raw,
                    });
                }
                out.push(values);
            }
            Ok(out)
        })
        .await
    }

    /// `sql` with `params`: the rows it changed.
    pub async fn execute(&self, sql: &str, params: Vec<Value>) -> Result<u64, SqlError> {
        let sql = sql.to_string();
        self.call(move |conn| run(conn, &sql, &params)).await
    }

    /// `sql` once per parameter list, in one transaction.
    pub async fn execute_all(&self, sql: &str, batch: Vec<Vec<Value>>) -> Result<(), SqlError> {
        let sql = sql.to_string();
        self.call(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| error(&e))?;
            for params in &batch {
                run(&tx, &sql, params)?;
            }
            tx.commit().map_err(|e| error(&e))
        })
        .await
    }
}

fn run(conn: &Connection, sql: &str, params: &[Value]) -> Result<u64, SqlError> {
    let mut stmt = conn.prepare_cached(sql).map_err(|e| error(&e))?;
    bind(&mut stmt, params)?;
    stmt.raw_execute().map(|n| n as u64).map_err(|e| {
        // A statement with rows (RETURNING) run for its count.
        if matches!(e, rusqlite::Error::ExecuteReturnedResults) {
            SqlError::permanent("the statement returns rows")
        } else {
            error(&e)
        }
    })
}

/// The columns of a prepared statement and how many parameters it has.
fn describe(stmt: &rusqlite::Statement<'_>) -> (Vec<Column>, usize) {
    let columns = stmt
        .columns()
        .map(|c| {
            let declared = c.decl_type().unwrap_or("");
            let (t, db_type) = field_type(declared);
            Column {
                name: c.name().to_string(),
                db_type: db_type.to_string(),
                field: FieldDefinition {
                    key: c.name().to_string(),
                    r#type: t.unwrap_or(FieldType::String) as i32,
                    ..Default::default()
                },
                dynamic: t.is_none(),
            }
        })
        .collect();
    (columns, stmt.parameter_count())
}

/// A declared type's field (None: none declared, or SQLite's BLOB
/// affinity: values as stored) and its name for messages.
pub fn field_type(declared: &str) -> (Option<FieldType>, String) {
    let upper = declared.to_ascii_uppercase();
    let has = |s: &str| upper.contains(s);
    let t = if upper.trim().is_empty() {
        None
    } else if has("BOOL") {
        Some(FieldType::Bool)
    } else if has("DATETIME") || has("TIMESTAMP") {
        Some(FieldType::Datetime)
    } else if has("JSON") || has("UUID") || upper == "DATE" || upper == "TIME" {
        Some(FieldType::String)
    // SQLite's affinity rules, in its order.
    } else if has("INT") {
        Some(FieldType::I64)
    } else if has("CHAR") || has("CLOB") || has("TEXT") {
        Some(FieldType::String)
    } else if has("BLOB") {
        Some(FieldType::Bytes)
    } else if has("REAL") || has("FLOA") || has("DOUB") {
        Some(FieldType::F64)
    } else {
        // NUMERIC affinity: integers and reals as stored.
        Some(FieldType::F64)
    };
    let name = if has("JSON") {
        "json".to_string()
    } else {
        declared.to_ascii_lowercase()
    };
    (t, name)
}

/// A stored value as it is.
fn natural(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => Value::I64(n),
        ValueRef::Real(f) => Value::F64(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Bytes(b.to_vec()),
    }
}

fn bind(stmt: &mut rusqlite::Statement<'_>, params: &[Value]) -> Result<(), SqlError> {
    for (i, v) in params.iter().enumerate() {
        let value = sql_value(v).map_err(|e| SqlError::permanent(format!("?{}: {e}", i + 1)))?;
        stmt.raw_bind_parameter(i + 1, value)
            .map_err(|e| error(&e))?;
    }
    Ok(())
}

/// A value as SQLite takes it: integers (booleans as 0 / 1), floats,
/// text, bytes; datetimes as SQLite's own text form (UTC,
/// `YYYY-MM-DD HH:MM:SS[.fff]`, so they compare with `CURRENT_TIMESTAMP`
/// and work with its date functions); objects, maps and arrays as JSON.
pub fn sql_value(v: &Value) -> Result<rusqlite::types::Value, String> {
    use rusqlite::types::Value as V;
    Ok(match v {
        Value::Null => V::Null,
        Value::Bool(b) => V::Integer(*b as i64),
        Value::I32(n) => V::Integer(*n as i64),
        Value::U32(n) => V::Integer(*n as i64),
        Value::I64(n) => V::Integer(*n),
        Value::U64(n) => V::Integer(
            i64::try_from(*n).map_err(|_| format!("{n} is larger than SQLite's integers"))?,
        ),
        Value::F32(f) => V::Real(*f as f64),
        Value::F64(f) => V::Real(*f),
        Value::String(s) => V::Text(s.clone()),
        Value::Bytes(b) => V::Blob(b.clone()),
        Value::DateTime(t) => {
            let time = jiff::Timestamp::new(t.seconds, t.nanos)
                .map_err(|e| format!("{t:?} isn't a time SQLite can hold: {e}"))?;
            V::Text(time.strftime("%Y-%m-%d %H:%M:%S%.f").to_string())
        }
        other => V::Text(flwrs_types::json::encode(other)?),
    })
}

/// Tests: a database file `test.db` in `dir`, `setup` run when it's new.
pub fn test_database(dir: &std::path::Path, setup: &str) -> SqliteConfig {
    let path = dir.join("test.db");
    let new = !path.exists();
    let conn = Connection::open(&path).expect("a database");
    if new {
        conn.execute_batch(setup).expect("set up");
    }
    SqliteConfig {
        path: path.to_string_lossy().into_owned(),
        read_only: false,
        busy_timeout_ms: None,
        statement_timeout_ms: None,
        max_connections: None,
        foreign_keys: None,
    }
}

#[cfg(test)]
mod tests;
