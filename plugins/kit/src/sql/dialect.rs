//! Statements made from settings rather than written by hand (the SQL
//! sink's table mode): names quoted the database's way, values as `:name`
//! parameters (so they go through [`super::params`] like a written query).

/// How a database spells what the plugins generate. The defaults are
/// standard SQL as PostgreSQL and SQLite write it (double-quoted names,
/// `ON CONFLICT … DO UPDATE SET c = EXCLUDED.c` upserts); a database
/// overrides what it spells otherwise.
pub trait Dialect: Sync {
    /// An identifier, quoted.
    fn quote(&self, name: &str) -> String {
        format!("\"{}\"", name.replace('"', "\"\""))
    }

    /// A table's name, `schema.table` or `table`, each part quoted.
    fn table(&self, name: &str) -> Result<String, String> {
        let parts: Vec<&str> = name.split('.').collect();
        if parts.len() > 2 || parts.iter().any(|p| p.is_empty()) {
            return Err(format!("table {name:?}: a name, or schema.name"));
        }
        Ok(parts
            .iter()
            .map(|p| self.quote(p))
            .collect::<Vec<_>>()
            .join("."))
    }

    /// `INSERT` of `columns` (column, parameter) pairs; with `keys`, an
    /// upsert: a row with the same keys is updated (or, without other
    /// columns, left as it is).
    fn insert(&self, table: &str, columns: &[(String, String)], keys: Option<&[String]>) -> String {
        let names: Vec<String> = columns.iter().map(|(c, _)| self.quote(c)).collect();
        let values: Vec<String> = columns.iter().map(|(_, p)| format!(":{p}")).collect();
        let mut sql = format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        );
        if let Some(keys) = keys {
            let target: Vec<String> = keys.iter().map(|k| self.quote(k)).collect();
            let updates: Vec<String> = columns
                .iter()
                .filter(|(c, _)| !keys.contains(c))
                .map(|(c, _)| format!("{0} = EXCLUDED.{0}", self.quote(c)))
                .collect();
            sql += &format!(" ON CONFLICT ({}) ", target.join(", "));
            sql += &if updates.is_empty() {
                "DO NOTHING".to_string()
            } else {
                format!("DO UPDATE SET {}", updates.join(", "))
            };
        }
        sql
    }

    /// `DELETE` of the rows whose `keys` (column, parameter) match.
    fn delete(&self, table: &str, keys: &[(String, String)]) -> String {
        let conditions: Vec<String> = keys
            .iter()
            .map(|(c, p)| format!("{} = :{p}", self.quote(c)))
            .collect();
        format!("DELETE FROM {table} WHERE {}", conditions.join(" AND "))
    }
}

/// PostgreSQL's spelling: the defaults.
pub struct Postgres;

impl Dialect for Postgres {}

/// SQLite's spelling (3.24+ for upserts): the defaults; a schema is an
/// attached database's name (`main.readings`).
pub struct Sqlite;

impl Dialect for Sqlite {}

/// MySQL's and MariaDB's spelling: `` `names` ``, a schema is a database
/// (`app.readings`); an upsert is `ON DUPLICATE KEY UPDATE`, decided by
/// any unique key of the table (its `keys` name the columns not to
/// update), `VALUES(c)` for the new row's value (MariaDB has no row alias).
pub struct Mysql;

impl Dialect for Mysql {
    fn quote(&self, name: &str) -> String {
        format!("`{}`", name.replace('`', "``"))
    }

    fn insert(&self, table: &str, columns: &[(String, String)], keys: Option<&[String]>) -> String {
        let names: Vec<String> = columns.iter().map(|(c, _)| self.quote(c)).collect();
        let values: Vec<String> = columns.iter().map(|(_, p)| format!(":{p}")).collect();
        let mut sql = format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        );
        if let Some(keys) = keys {
            let mut updates: Vec<String> = columns
                .iter()
                .filter(|(c, _)| !keys.contains(c))
                .map(|(c, _)| format!("{0} = VALUES({0})", self.quote(c)))
                .collect();
            if updates.is_empty() {
                // Nothing to update: the row stays as it is.
                let k = self.quote(&keys[0]);
                updates.push(format!("{k} = {k}"));
            }
            sql += &format!(" ON DUPLICATE KEY UPDATE {}", updates.join(", "));
        }
        sql
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::params::{self, Placeholders};

    fn cols(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn postgres() {
        let d = Postgres;
        let t = d.table("app.Readings").unwrap();
        assert_eq!(t, "\"app\".\"Readings\"");
        assert!(d.table("a.b.c").is_err());
        assert_eq!(d.quote("we\"ird"), "\"we\"\"ird\"");
        let c = cols(&[
            ("id", "@event_id"),
            ("device", "device"),
            ("v", "reading.value"),
        ]);
        let insert = d.insert(&t, &c, None);
        assert_eq!(
            insert,
            "INSERT INTO \"app\".\"Readings\" (\"id\", \"device\", \"v\") VALUES (:@event_id, :device, :reading.value)"
        );
        let upsert = d.insert(&t, &c, Some(&["id".into()]));
        assert!(upsert.ends_with(
            "ON CONFLICT (\"id\") DO UPDATE SET \"device\" = EXCLUDED.\"device\", \"v\" = EXCLUDED.\"v\""
        ));
        assert!(
            d.insert(&t, &c[..1], Some(&["id".into()]))
                .ends_with("DO NOTHING")
        );
        let delete = d.delete(&t, &c[..2]);
        assert_eq!(
            delete,
            "DELETE FROM \"app\".\"Readings\" WHERE \"id\" = :@event_id AND \"device\" = :device"
        );
        // What's generated parses as a written statement does.
        for sql in [insert, upsert.clone(), delete] {
            let s = params::parse(&sql, Placeholders::Numbered).unwrap();
            assert!(!s.sql.contains(':'), "{}", s.sql);
            let s = params::parse(&sql, Placeholders::Indexed).unwrap();
            assert!(!s.sql.contains(':'), "{}", s.sql);
        }
        // SQLite spells them the same.
        assert_eq!(Sqlite.insert(&t, &c, Some(&["id".into()])), upsert);
    }

    #[test]
    fn mysql() {
        let d = Mysql;
        let t = d.table("app.Readings").unwrap();
        assert_eq!(t, "`app`.`Readings`");
        assert_eq!(d.quote("we`ird"), "`we``ird`");
        let c = cols(&[("id", "@event_id"), ("v", "reading.value")]);
        let upsert = d.insert(&t, &c, Some(&["id".into()]));
        assert_eq!(
            upsert,
            "INSERT INTO `app`.`Readings` (`id`, `v`) VALUES (:@event_id, :reading.value) ON DUPLICATE KEY UPDATE `v` = VALUES(`v`)"
        );
        assert!(
            d.insert(&t, &c[..1], Some(&["id".into()]))
                .ends_with("UPDATE `id` = `id`")
        );
        let delete = d.delete(&t, &c[..1]);
        assert_eq!(
            delete,
            "DELETE FROM `app`.`Readings` WHERE `id` = :@event_id"
        );
        for sql in [upsert, delete] {
            let s = params::parse(&sql, Placeholders::Positional).unwrap();
            assert!(!s.sql.contains(':'), "{}", s.sql);
        }
    }
}
