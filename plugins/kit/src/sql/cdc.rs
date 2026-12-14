//! What the change streams share (features `sql-cdc`: PostgreSQL,
//! `sql-mysql-cdc`: MySQL / MariaDB): what happened to a row, and the
//! streamed tables' columns.

use crate::sql::SqlError;
use crate::sql::columns::Column;
use crate::sql::dialect::Dialect;
use flwrs_types::value::Value;

/// What happened to a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Insert,
    Update,
    Delete,
    Truncate,
    /// A row read from the table as it was (an initial snapshot).
    Snapshot,
}

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Op::Insert => "insert",
            Op::Update => "update",
            Op::Delete => "delete",
            Op::Truncate => "truncate",
            Op::Snapshot => "snapshot",
        }
    }

    pub fn parse(name: &str) -> Option<Op> {
        Some(match name {
            "insert" => Op::Insert,
            "update" => Op::Update,
            "delete" => Op::Delete,
            "truncate" => Op::Truncate,
            "snapshot" => Op::Snapshot,
            _ => return None,
        })
    }
}

/// A streamed table's columns, as fields.
#[derive(Debug, Clone, PartialEq)]
pub struct TableColumns {
    pub schema: String,
    pub table: String,
    pub columns: Vec<Column>,
    /// The primary key's columns, in the key's order (none: the table has
    /// no primary key).
    pub key: Vec<String>,
}

impl TableColumns {
    /// The statement reading a chunk of the table's rows in key order:
    /// its columns, after the row whose key values are bound to the
    /// placeholders (`after`: none for the first chunk), at most `limit`.
    /// A table without a primary key is read whole. `placeholder(i)`: the
    /// back-end's i-th placeholder (0-based).
    pub fn chunk_sql(
        &self,
        dialect: &dyn Dialect,
        placeholder: impl Fn(usize) -> String,
        after: bool,
        limit: usize,
    ) -> String {
        let columns = self
            .columns
            .iter()
            .map(|c| dialect.quote(&c.name))
            .collect::<Vec<_>>()
            .join(", ");
        let table = format!(
            "{}.{}",
            dialect.quote(&self.schema),
            dialect.quote(&self.table)
        );
        if self.key.is_empty() {
            return format!("SELECT {columns} FROM {table}");
        }
        let key = self
            .key
            .iter()
            .map(|k| dialect.quote(k))
            .collect::<Vec<_>>()
            .join(", ");
        let filter = if after {
            let places = (0..self.key.len())
                .map(&placeholder)
                .collect::<Vec<_>>()
                .join(", ");
            format!(" WHERE ({key}) > ({places})")
        } else {
            String::new()
        };
        format!("SELECT {columns} FROM {table}{filter} ORDER BY {key} LIMIT {limit}")
    }

    /// The key's values in a row read by [`TableColumns::chunk_sql`].
    pub fn key_of(&self, row: &[Value]) -> Vec<Value> {
        self.key
            .iter()
            .filter_map(|k| self.columns.iter().position(|c| &c.name == k))
            .filter_map(|i| row.get(i).cloned())
            .collect()
    }
}

/// `Err(Ok(problems))`: the settings don't fit the database;
/// `Err(Err(e))`: it couldn't be asked.
pub type Checked<T> = Result<T, Result<Vec<String>, SqlError>>;
