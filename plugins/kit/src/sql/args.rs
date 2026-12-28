//! The SQL plugins' shared settings: the `connection` (a JSON file), the
//! password (a secret in [`PASSWORD_ENV`]) and the TLS files (uploads), as
//! flags, as launch-args JSON, and as the launch-args schema's parts; and
//! the configurators' helpers (statements described on a short-lived
//! runtime, the pre-flight check).

use super::{ConnectionConfig, Credentials, PASSWORD_ENV, SqlError};
use crate::configurator::Problem;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};

/// The flags (flattened into a plugin's arguments).
#[derive(clap::Args, Debug, Clone)]
pub struct ConnectionArgs {
    /// JSON file: the database ({"type": "postgres", "url": …}, {"type": "mysql", "url": …} or {"type": "sqlite", "path": …})
    #[arg(long)]
    pub connection: PathBuf,
    /// Uploaded PEM file: the CA(s) of the server's certificate
    #[arg(long)]
    pub tls_ca: Option<PathBuf>,
    /// Uploaded PEM file: a client certificate (mTLS)
    #[arg(long)]
    pub tls_cert: Option<PathBuf>,
    /// Uploaded PEM file: the client certificate's key
    #[arg(long)]
    pub tls_key: Option<PathBuf>,
}

impl ConnectionArgs {
    /// The fields as the launch args' JSON has them.
    pub fn form_into(&self, out: &mut Map<String, Json>, problems: &mut Vec<String>) {
        match flwrs_plugin::cli::read_json(&self.connection) {
            Ok(v) => {
                out.insert("connection".into(), v);
            }
            Err(e) => problems.push(format!("--connection: {e}")),
        }
        for (key, path) in [
            ("tls_ca", &self.tls_ca),
            ("tls_cert", &self.tls_cert),
            ("tls_key", &self.tls_key),
        ] {
            if let Some(p) = path {
                out.insert(key.into(), json!(p.to_string_lossy()));
            }
        }
    }
}

/// The connection's settings as the launch args' JSON has them.
#[derive(serde::Deserialize, Debug, Clone)]
pub struct ConnectionForm {
    pub connection: ConnectionConfig,
    pub tls_ca: Option<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
}

impl ConnectionForm {
    /// Takes the connection's fields out of `launch_args` (the rest is the
    /// plugin's), with every problem.
    pub fn take(launch_args: &mut Map<String, Json>) -> Result<ConnectionForm, Vec<String>> {
        let mut part = Map::new();
        for key in ["connection", "tls_ca", "tls_cert", "tls_key"] {
            if let Some(v) = launch_args.remove(key) {
                part.insert(key.into(), v);
            }
        }
        // The secret never reaches the configurator or the plugin as a
        // launch arg (it comes from the environment); dropped if given.
        launch_args.remove("password");
        let form: ConnectionForm = serde_json::from_value(Json::Object(part))
            .map_err(|e| vec![format!("connection: {e}")])?;
        let mut problems = form.connection.check();
        if !form.connection.is_server() {
            for (key, set) in [
                ("tls_ca", &form.tls_ca),
                ("tls_cert", &form.tls_cert),
                ("tls_key", &form.tls_key),
            ] {
                if set.is_some() {
                    problems.push(format!(
                        "{key}: a {} database has no TLS",
                        form.connection.type_name()
                    ));
                }
            }
        }
        if form.tls_cert.is_some() != form.tls_key.is_some() {
            problems.push("tls_cert and tls_key go together (mTLS)".into());
        }
        if problems.is_empty() {
            Ok(form)
        } else {
            Err(problems)
        }
    }

    /// The password (from the environment) and the TLS files.
    pub fn credentials(&self) -> Result<Credentials, Vec<String>> {
        Credentials::read(
            self.tls_ca.as_deref().map(Path::new),
            self.tls_cert.as_deref().map(Path::new),
            self.tls_key.as_deref().map(Path::new),
        )
    }
}

/// The `connection` property's schema.
pub fn connection_schema() -> Json {
    json!({
        "title": "Database",
        "type": "object",
        "description": "The database: a PostgreSQL, MySQL or MariaDB server (its password is the Password setting, a secret, never part of the URL) or a SQLite file.",
        "oneOf": [{
            "title": "PostgreSQL",
            "type": "object",
            "additionalProperties": false,
            "required": ["type", "url"],
            "properties": {
                "type": { "const": "postgres" },
                "url": {
                    "title": "URL",
                    "type": "string",
                    "minLength": 1,
                    "description": "postgres://user@host:5432/database (or libpq's key=value form). Several hosts are tried in order (host1,host2); target_session_attrs=read-write picks the primary."
                },
                "tls": {
                    "title": "TLS",
                    "enum": ["verify_full", "disable"],
                    "default": "verify_full",
                    "description": "verify_full: TLS, the server's certificate checked against the CA upload (else the public roots) and its name. disable: plain TCP, for a server on this machine or a private network."
                },
                "max_connections": {
                    "title": "Connections",
                    "type": "integer", "minimum": 1, "maximum": 256, "default": 4,
                    "description": "Connections kept open at most.",
                    "x-flwrs-advanced": true
                },
                "connect_timeout_ms": {
                    "title": "Connect timeout (ms)",
                    "type": "integer", "minimum": 1, "default": 10000,
                    "x-flwrs-advanced": true
                },
                "pooler": {
                    "title": "Through a pooler",
                    "type": "boolean", "default": false,
                    "description": "The URL is a pooler's that lends connections per transaction (PgBouncer 1.21 or newer, pool_mode = transaction, max_prepared_statements above 0): the plugin then keeps the statement timeout itself (cancelling what runs longer). Worth it with many nodes on one server; a few do better without.",
                    "x-flwrs-advanced": true
                },
                "direct_url": {
                    "title": "Direct URL",
                    "type": "string", "minLength": 1,
                    "description": "With a pooler: the server's own URL, for what needs a session of its own: notifications (LISTEN) and the change stream.",
                    "x-flwrs-advanced": true
                },
                "statement_timeout_ms": {
                    "title": "Statement timeout (ms)",
                    "type": "integer", "minimum": 0, "default": 30000,
                    "description": "The longest a statement may run (0: no limit). A statement that runs longer is cancelled by the server and tried again.",
                    "x-flwrs-advanced": true
                },
                "application_name": {
                    "title": "Application name",
                    "type": "string", "default": "flwrs",
                    "description": "Shown in the server's pg_stat_activity.",
                    "x-flwrs-advanced": true
                }
            }
        }, {
            "title": "MySQL / MariaDB",
            "type": "object",
            "additionalProperties": false,
            "required": ["type", "url"],
            "properties": {
                "type": { "const": "mysql" },
                "url": {
                    "title": "URL",
                    "type": "string",
                    "minLength": 1,
                    "pattern": "^mysql://",
                    "description": "mysql://user@host:3306/database. Connections work in UTC (time_zone '+00:00'): TIMESTAMP columns read and write as UTC, and DATETIMEs are taken as UTC."
                },
                "tls": {
                    "title": "TLS",
                    "enum": ["verify_full", "disable"],
                    "default": "verify_full",
                    "description": "verify_full: TLS, the server's certificate checked against the CA upload (else the public roots) and its name. disable: plain TCP, for a server on this machine or a private network."
                },
                "max_connections": {
                    "title": "Connections",
                    "type": "integer", "minimum": 1, "maximum": 256, "default": 4,
                    "description": "Connections kept open at most.",
                    "x-flwrs-advanced": true
                },
                "connect_timeout_ms": {
                    "title": "Connect timeout (ms)",
                    "type": "integer", "minimum": 1, "default": 10000,
                    "x-flwrs-advanced": true
                },
                "pooler": {
                    "title": "Through a pooler",
                    "type": "boolean", "default": false,
                    "description": "The URL is ProxySQL's: the plugin then keeps the statement timeout itself (every statement, not only SELECTs), so ProxySQL can share its connections. Worth it with many nodes on one server; a few do better without.",
                    "x-flwrs-advanced": true
                },
                "direct_url": {
                    "title": "Direct URL",
                    "type": "string", "minLength": 1,
                    "description": "With a pooler: the server's own URL, for the change stream.",
                    "x-flwrs-advanced": true
                },
                "statement_timeout_ms": {
                    "title": "Statement timeout (ms)",
                    "type": "integer", "minimum": 0, "default": 30000,
                    "description": "The longest a statement may run (0: no limit): MariaDB's max_statement_time (every statement), MySQL's max_execution_time (SELECTs only). A statement stopped for it is tried again.",
                    "x-flwrs-advanced": true
                }
            }
        }, {
            "title": "SQLite",
            "type": "object",
            "additionalProperties": false,
            "required": ["type", "path"],
            "properties": {
                "type": { "const": "sqlite" },
                "path": {
                    "title": "File",
                    "type": "string",
                    "minLength": 1,
                    "description": "The database file on the machine the node runs on, an absolute path. It must exist (the plugin doesn't make databases); other programs may use it at the same time."
                },
                "read_only": {
                    "title": "Read-only",
                    "type": "boolean", "default": false,
                    "description": "Open the file read-only: writes are refused."
                },
                "busy_timeout_ms": {
                    "title": "Busy timeout (ms)",
                    "type": "integer", "minimum": 0, "default": 5000,
                    "description": "How long a statement waits while another connection (or program) holds the file's lock.",
                    "x-flwrs-advanced": true
                },
                "statement_timeout_ms": {
                    "title": "Statement timeout (ms)",
                    "type": "integer", "minimum": 0, "default": 30000,
                    "description": "The longest a statement may run (0: no limit). A statement that runs longer is interrupted and tried again.",
                    "x-flwrs-advanced": true
                },
                "max_connections": {
                    "title": "Connections",
                    "type": "integer", "minimum": 1, "maximum": 64, "default": 4,
                    "description": "Connections kept open at most (SQLite writes one at a time whatever this is).",
                    "x-flwrs-advanced": true
                },
                "foreign_keys": {
                    "title": "Foreign keys",
                    "type": "boolean", "default": true,
                    "description": "Enforce foreign keys on the plugin's connections (SQLite's own default is off).",
                    "x-flwrs-advanced": true
                }
            }
        }],
        "x-flwrs-launch": { "via": "file" },
        "x-flwrs-group": "Database",
        "x-flwrs-order": 0
    })
}

/// [`connection_schema`] with only the back-ends `types` names (a plugin
/// that works with some only, as the change stream with `postgres`).
pub fn connection_schema_for(types: &[&str]) -> Json {
    let mut schema = connection_schema();
    if let Some(Json::Array(variants)) = schema.get_mut("oneOf") {
        variants.retain(|v| {
            v.pointer("/properties/type/const")
                .and_then(Json::as_str)
                .is_some_and(|t| types.contains(&t))
        });
    }
    schema
}

/// Every back-end's name, as `connection`'s `type` has it.
pub const ALL_TYPES: &[&str] = &["postgres", "mysql", "sqlite"];

/// The launch-args schema properties beside `connection`, in its group.
pub fn schema_properties() -> Map<String, Json> {
    schema_properties_for(ALL_TYPES)
}

/// [`schema_properties`] for the back-ends `types` names.
pub fn schema_properties_for(types: &[&str]) -> Map<String, Json> {
    let group = |order: u32, advanced: bool, mut v: Json| {
        let o = v.as_object_mut().expect("an object");
        o.insert("x-flwrs-group".into(), "Database".into());
        o.insert("x-flwrs-order".into(), order.into());
        if advanced {
            o.insert("x-flwrs-advanced".into(), true.into());
        }
        v
    };
    let mut out = Map::new();
    out.insert("connection".into(), connection_schema_for(types));
    out.insert(
        "password".into(),
        group(
            1,
            false,
            json!({
        "title": "Password", "type": "string", "writeOnly": true,
        "description": "The database user's password (a server: PostgreSQL, MySQL, MariaDB).",
        "x-flwrs-launch": { "via": "env", "alias": PASSWORD_ENV } }),
        ),
    );
    out.insert("tls_ca".into(), group(2, true, json!({
        "title": "CA certificate", "type": "string",
        "description": "An uploaded PEM file: the CA(s) the server's certificate is checked with (else the public roots). Servers only.",
        "x-flwrs-launch": { "via": "file", "source": "upload" } })));
    out.insert("tls_cert".into(), group(3, true, json!({
        "title": "Client certificate", "type": "string",
        "description": "An uploaded PEM file: a client certificate, for a server that asks for one.",
        "x-flwrs-launch": { "via": "file", "source": "upload" } })));
    out.insert(
        "tls_key".into(),
        group(
            4,
            true,
            json!({
        "title": "Client key", "type": "string", "writeOnly": true,
        "description": "An uploaded PEM file: the client certificate's key.",
        "x-flwrs-launch": { "via": "file", "source": "upload" } }),
        ),
    );
    out
}

/// A plugin's launch-args schema with the kit's parts in it.
pub fn with_connection_parts(schema: &Json) -> Json {
    with_connection_parts_for(schema, ALL_TYPES)
}

/// [`with_connection_parts`] for the back-ends `types` names.
pub fn with_connection_parts_for(schema: &Json, types: &[&str]) -> Json {
    let mut schema = schema.clone();
    let properties = schema["properties"].as_object_mut().expect("properties");
    for (k, v) in schema_properties_for(types) {
        properties.insert(k, v);
    }
    schema
}

/// The package test's check: `path` (a launch-args schema) has the kit's
/// parts; `FLWRS_UPDATE=1` writes them in.
pub fn check_schema_file(path: &Path) {
    check_schema_file_for(path, ALL_TYPES)
}

/// [`check_schema_file`] for the back-ends `types` names.
pub fn check_schema_file_for(path: &Path, types: &[&str]) {
    let text = std::fs::read_to_string(path).expect("the schema");
    let schema: Json = serde_json::from_str(&text).expect("JSON");
    let expected = with_connection_parts_for(&schema, types);
    if expected != schema {
        if std::env::var_os("FLWRS_UPDATE").is_some() {
            let text = serde_json::to_string_pretty(&expected).expect("JSON") + "\n";
            std::fs::write(path, text).expect("written");
        } else {
            panic!(
                "{}: the connection parts differ from the kit's (FLWRS_UPDATE=1 rewrites)",
                path.display()
            );
        }
    }
}

/// Runs `f` on a runtime of its own (the configurators are synchronous).
pub fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(f)
}

/// A pre-flight problem from a database error: retryable ones may pass
/// later (the server is down, a connection broke).
pub fn problem(what: &str, e: &SqlError) -> Problem {
    let message = format!("{what}: {}", e.message);
    if e.retryable {
        Problem::retryable(message)
    } else {
        Problem::permanent(message)
    }
}

/// The environment variable, named for messages.
pub fn password_note() -> String {
    format!("the password comes in {PASSWORD_ENV}")
}
