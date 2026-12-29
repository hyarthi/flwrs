//! What the SQL plugins use of a database, whichever back-end the
//! connection names: statements described and run with values, a batch in
//! one transaction, notifications where the back-end has them.

use super::columns::Column;
use super::dialect::Dialect;
use super::{ConnectionConfig, Credentials, Described, SqlError};
use flwrs_plugin::plugin::trace;
use flwrs_types::value::Value;
use std::sync::Arc;

#[cfg(feature = "sql-mysql")]
use super::mysql::Mysql;
#[cfg(feature = "sql-postgres")]
use super::postgres::{self, Postgres, codec::Param};
#[cfg(feature = "sql-sqlite")]
use super::sqlite::Sqlite;

/// A database the plugins talk to.
pub enum Database {
    #[cfg(feature = "sql-postgres")]
    Postgres(Postgres),
    #[cfg(feature = "sql-sqlite")]
    Sqlite(Sqlite),
    #[cfg(feature = "sql-mysql")]
    Mysql(Mysql),
}

fn not_built(config: &ConnectionConfig) -> SqlError {
    SqlError::permanent(format!(
        "connection: this build has no {} support",
        config.type_name()
    ))
}

impl Database {
    /// The database, connecting when first needed (a plugin starts while
    /// its database is away; its events wait).
    pub fn new(config: &ConnectionConfig, credentials: &Credentials) -> Result<Self, SqlError> {
        let _ = credentials;
        match config {
            #[cfg(feature = "sql-postgres")]
            ConnectionConfig::Postgres(c) => Ok(Database::Postgres(Postgres::new(c, credentials)?)),
            #[cfg(feature = "sql-sqlite")]
            ConnectionConfig::Sqlite(c) => Ok(Database::Sqlite(Sqlite::new(c))),
            #[cfg(feature = "sql-mysql")]
            ConnectionConfig::Mysql(c) => Ok(Database::Mysql(Mysql::new(c, credentials)?)),
            #[allow(unreachable_patterns)]
            other => Err(not_built(other)),
        }
    }

    /// The database, connected now (configurators: one that can't be
    /// reached fails here).
    pub async fn connect(
        config: &ConnectionConfig,
        credentials: &Credentials,
    ) -> Result<Self, SqlError> {
        let _ = credentials;
        match config {
            #[cfg(feature = "sql-postgres")]
            ConnectionConfig::Postgres(c) => {
                Ok(Database::Postgres(Postgres::connect(c, credentials).await?))
            }
            #[cfg(feature = "sql-sqlite")]
            ConnectionConfig::Sqlite(c) => Ok(Database::Sqlite(Sqlite::connect(c).await?)),
            #[cfg(feature = "sql-mysql")]
            ConnectionConfig::Mysql(c) => {
                Ok(Database::Mysql(Mysql::connect(c, credentials).await?))
            }
            #[allow(unreachable_patterns)]
            other => Err(not_built(other)),
        }
    }

    /// The database's name in spans (`db.system.name`).
    pub fn system(&self) -> &'static str {
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(_) => "postgresql",
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(_) => "sqlite",
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(_) => "mysql",
        }
    }

    fn span(&self, name: &'static str) -> trace::Span {
        trace::client(name).with("db.system.name", self.system())
    }

    /// Where it connects to, for logs.
    pub fn describe(&self) -> &str {
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(pg) => pg.describe(),
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(lite) => lite.describe(),
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(my) => my.describe(),
        }
    }

    /// How it spells generated statements.
    pub fn dialect(&self) -> &'static dyn Dialect {
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(_) => &super::dialect::Postgres,
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(_) => &super::dialect::Sqlite,
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(_) => &super::dialect::Mysql,
        }
    }

    /// The statement's parameters and columns (nothing runs).
    /// `Err(Ok(problems))`: the statement is wrong; `Err(Err(e))`: the
    /// database couldn't be asked.
    pub async fn describe_sql(
        &self,
        sql: &str,
    ) -> Result<Described, Result<Vec<String>, SqlError>> {
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(pg) => pg.describe_sql(sql).await,
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(lite) => lite.describe_sql(sql).await,
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(my) => my.describe_sql(sql).await,
        }
    }

    /// Rows of a described statement (`sql`, `columns`) with `params`.
    pub async fn query(
        &self,
        sql: &str,
        columns: &Arc<Vec<Column>>,
        params: Vec<Value>,
    ) -> Result<Vec<Vec<Value>>, SqlError> {
        self.span("query")
            .run(self.query_in(sql, columns, params))
            .await
    }

    async fn query_in(
        &self,
        sql: &str,
        columns: &Arc<Vec<Column>>,
        params: Vec<Value>,
    ) -> Result<Vec<Vec<Value>>, SqlError> {
        let _ = columns;
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(pg) => pg.query(sql, &into_params(params)).await,
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(lite) => lite.query(sql, params, columns.clone()).await,
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(my) => my.query(sql, params, columns).await,
        }
    }

    /// A described statement with `params`: the rows it changed.
    pub async fn execute(&self, sql: &str, params: Vec<Value>) -> Result<u64, SqlError> {
        self.span("execute").run(self.execute_in(sql, params)).await
    }

    async fn execute_in(&self, sql: &str, params: Vec<Value>) -> Result<u64, SqlError> {
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(pg) => pg.execute(sql, &into_params(params)).await,
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(lite) => lite.execute(sql, params).await,
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(my) => my.execute(sql, params).await,
        }
    }

    /// A described statement once per parameter list, in one transaction:
    /// all of them or none.
    pub async fn execute_all(&self, sql: &str, batch: Vec<Vec<Value>>) -> Result<(), SqlError> {
        self.span("write batch")
            .with("db.operation.batch.size", batch.len())
            .run(self.execute_all_in(sql, batch))
            .await
    }

    async fn execute_all_in(&self, sql: &str, batch: Vec<Vec<Value>>) -> Result<(), SqlError> {
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(pg) => {
                pg.execute_all(sql, batch.into_iter().map(into_params).collect())
                    .await
            }
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(lite) => lite.execute_all(sql, batch).await,
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(my) => my.execute_all(sql, batch).await,
        }
    }

    /// Whether [`Database::listen`] works here.
    pub fn has_notifications(&self) -> bool {
        match self {
            #[cfg(feature = "sql-postgres")]
            Database::Postgres(_) => true,
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(_) => false,
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(_) => false,
        }
    }

    /// A connection of its own listening on `channels` (Postgres'
    /// `LISTEN`).
    #[cfg(feature = "sql-postgres")]
    pub async fn listen(&self, channels: &[String]) -> Result<postgres::Listener, SqlError> {
        match self {
            Database::Postgres(pg) => pg.listen(channels).await,
            #[cfg(feature = "sql-sqlite")]
            Database::Sqlite(_) => Err(SqlError::permanent(
                "SQLite has no notifications: use an interval or cron trigger",
            )),
            #[cfg(feature = "sql-mysql")]
            Database::Mysql(_) => Err(SqlError::permanent(
                "MySQL has no notifications: use an interval or cron trigger",
            )),
        }
    }
}

#[cfg(feature = "sql-postgres")]
fn into_params(values: Vec<Value>) -> Vec<Param> {
    values.into_iter().map(Param).collect()
}
