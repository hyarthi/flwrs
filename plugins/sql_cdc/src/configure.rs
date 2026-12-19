//! The configurator: the streamed tables described against the database
//! (PostgreSQL: the publication's) → the out schema. The pre-flight check:
//! the server can stream to the user (PostgreSQL: `wal_level`, the
//! REPLICATION attribute, version 14+; MySQL / MariaDB: a binary log in
//! ROW format, REPLICATION SLAVE), and the tables still give the configured
//! schema.

use crate::settings::PositionMode;
use crate::settings::{Form, Server, Settings};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::sql::SqlError;
use flwrs_plugin_kit::sql::args::{block_on, problem};
use flwrs_plugin_kit::sql::cdc::TableColumns;
use flwrs_plugin_kit::sql::mysql::{Mysql, cdc as binlog};
use flwrs_plugin_kit::sql::postgres::Postgres;
use flwrs_plugin_kit::sql::postgres::cdc;
use serde_json::{Map, Value as Json};

pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

fn field(key: &str, ty: FieldType, description: &str) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        description: description.into(),
        r#type: ty as i32,
        ..Default::default()
    }
}

fn object(key: &str, description: &str, fields: Vec<FieldDefinition>) -> FieldDefinition {
    FieldDefinition {
        object_fields: fields,
        ..field(key, FieldType::Object, description)
    }
}

/// Which server's changes (the fields say it in its terms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Postgres,
    Mysql,
}

/// The events' payload: the change, and the row by schema (MySQL: database)
/// and table (`new.<schema>.<table>.<column>`), each table's columns as
/// fields.
pub fn schema_for(tables: &[TableColumns], flavor: Flavor) -> SchemaDefinition {
    let my = flavor == Flavor::Mysql;
    let pick = |pg: &'static str, mysql: &'static str| if my { mysql } else { pg };
    let rows = |key: &str, description: &str| {
        let mut schemas: Vec<FieldDefinition> = vec![];
        for t in tables {
            let table = object(
                &t.table,
                "",
                t.columns.iter().map(|c| c.field.clone()).collect(),
            );
            match schemas.iter_mut().find(|s| s.key == t.schema) {
                Some(s) => s.object_fields.push(table),
                None => schemas.push(object(&t.schema, "", vec![table])),
            }
        }
        object(key, description, schemas)
    };
    SchemaDefinition {
        fields: vec![
            field(
                "op",
                FieldType::String,
                "insert, update, delete or truncate; snapshot: a row as it was when the initial snapshot read it",
            ),
            field(
                "schema",
                FieldType::String,
                pick("The table's schema", "The table's database"),
            ),
            field("table", FieldType::String, "The table"),
            field(
                "lsn",
                FieldType::String,
                pick(
                    "The change's place in the WAL (with commit_lsn, it tells changes apart)",
                    "Where the change's event ends in the binary log, file:offset (one event may hold several rows)",
                ),
            ),
            field(
                "commit_lsn",
                FieldType::String,
                pick(
                    "Its transaction's commit LSN",
                    "Where its transaction's commit ends in the binary log, file:offset",
                ),
            ),
            if my {
                field(
                    "xid",
                    FieldType::U64,
                    "Its transaction's XID (0 without one: a TRUNCATE, a table that isn't transactional)",
                )
            } else {
                field("xid", FieldType::U32, "Its transaction's id")
            },
            field(
                "commit_time",
                FieldType::Datetime,
                "When its transaction committed (snapshot: when the row was read)",
            ),
            rows(
                "new",
                "The row after an insert or update, under its schema and table",
            ),
            rows(
                "old",
                pick(
                    "The row before an update or delete: its key columns (the others null), or all of them with REPLICA IDENTITY FULL; updates have it only when the key changed or with FULL",
                    "The row before an update or delete: all of it with binlog_row_image = FULL, else its key (the others null)",
                ),
            ),
            FieldDefinition {
                nested_type_definition: Some(Box::new(field("", FieldType::String, ""))),
                ..field(
                    "unchanged",
                    FieldType::Array,
                    pick(
                        "Columns not sent because they didn't change (large TOASTed values): null in new",
                        "Columns an update didn't send (binlog_row_image other than FULL): null in new",
                    ),
                )
            },
        ],
    }
}

/// What the database says about the settings.
pub struct Described {
    pub schema: SchemaDefinition,
    /// Why the server can't stream to the user (yet).
    pub server: Vec<String>,
    pub warnings: Vec<String>,
}

/// The out schema, the server's problems and warnings.
/// `Err(Ok(problems))`: the settings don't fit the database; `Err(Err(e))`:
/// it couldn't be asked.
pub async fn out_schema(settings: &Settings) -> Result<Described, Result<Vec<String>, SqlError>> {
    let credentials = settings.connection.credentials().map_err(Ok)?;
    match &settings.server {
        Server::Postgres(config) => {
            let pg = Postgres::connect(config, &credentials).await.map_err(Err)?;
            let tables = cdc::tables(&pg, &settings.publication, &settings.tables).await?;
            let server = cdc::check_server(&pg).await.map_err(Err)?;
            let mut warnings = vec![];
            if !settings.tables.is_empty() {
                let published: Vec<String> = tables
                    .iter()
                    .map(|t| format!("{}.{}", t.schema, t.table))
                    .collect();
                let missing: Vec<&String> = settings
                    .tables
                    .iter()
                    .filter(|t| {
                        !published
                            .iter()
                            .any(|p| p == *t || p.ends_with(&format!(".{t}")))
                    })
                    .collect();
                if !missing.is_empty() {
                    warnings.push(format!(
                        "publication {} exists without {}: its own tables are streamed (tables is only for making it)",
                        settings.publication,
                        missing.iter().map(|t| t.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                }
            }
            Ok(Described {
                schema: schema_for(&tables, Flavor::Postgres),
                server,
                warnings,
            })
        }
        Server::Mysql(config) => {
            let my = Mysql::connect(config, &credentials).await.map_err(Err)?;
            let tables = binlog::tables(&my, &settings.tables).await?;
            let (mut server, mut warnings) = binlog::check_server(&my).await.map_err(Err)?;
            let gtids = binlog::has_gtids(&my).await.map_err(Err)?;
            match settings.position {
                PositionMode::Gtid if !gtids => server.push(
                    "position gtid: the server keeps no GTIDs (SET PERSIST gtid_mode = ON, step by step, with enforce_gtid_consistency = ON)".into(),
                ),
                PositionMode::Auto if !gtids => warnings.push(
                    "the server keeps no GTIDs (gtid_mode is OFF): the node's place is a file and offset of this server, so it can't go on after a failover".into(),
                ),
                _ => {}
            }
            Ok(Described {
                schema: schema_for(&tables, Flavor::Mysql),
                server,
                warnings,
            })
        }
    }
}

/// The configured field's value (`out_schema`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let described = block_on(out_schema(&settings)).map_err(|e| match e {
        Ok(problems) => problems,
        Err(e) => vec![format!(
            "the database couldn't be asked about the tables ({}): the out schema comes from them",
            e.message
        )],
    })?;
    let mut values = Map::new();
    values.insert("out_schema".into(), schema_value(&described.schema));
    // The server's problems stop the node at its pre-flight check; here
    // they're warnings (the node can be configured meanwhile).
    let warnings = described
        .server
        .into_iter()
        .chain(described.warnings)
        .collect();
    Ok((values, warnings))
}

/// The pre-flight check: the database answers (else retryable), can
/// stream to the user, and the tables still give the configured schema.
pub fn preflight(launch_args: &Json) -> (Vec<Problem>, Vec<String>) {
    let (mut problems, warnings) = server_preflight(launch_args);
    // Where the checkpoint is kept: a database answers, its schema is
    // there or may be made.
    problems.extend(flwrs_plugin_kit::state::node::preflight_args(launch_args));
    (problems, warnings)
}

fn server_preflight(launch_args: &Json) -> (Vec<Problem>, Vec<String>) {
    let settings = match Form::parse(launch_args).and_then(Form::check) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    match block_on(out_schema(&settings)) {
        Err(Err(e)) => (vec![problem("the database", &e)], vec![]),
        Err(Ok(p)) => (p.into_iter().map(Problem::permanent).collect(), vec![]),
        Ok(described) => {
            let mut problems: Vec<Problem> = described
                .server
                .into_iter()
                .map(Problem::permanent)
                .collect();
            if let Some(configured) = &settings.out_schema {
                let diff = flwrs_plugin::schema::rules::diff(&described.schema, configured);
                if !diff.is_empty() {
                    problems.push(Problem::permanent(format!(
                        "the published tables changed since the node was configured ({}): configure it again",
                        diff.join("; ")
                    )));
                }
            }
            (problems, described.warnings)
        }
    }
}
