//! The launch-args schema's parts the NATS plugins share: the connection
//! (group *NATS connection*), and the codec settings with their uploads
//! (group *Codec*), made from the codec plugin's own schema. The plugins'
//! package tests keep their `schema/launch_args.json` equal to it
//! ([`check_schema_file`]; `FLWRS_UPDATE=1` rewrites).

use super::{NKEY_SEED_ENV, PASSWORD_ENV, TOKEN_ENV};
use serde_json::{Map, Value as Json, json};
use std::path::Path;

/// Where the connection's properties start in the form's order.
pub const CONNECTION_ORDER: u32 = 200;
/// Where the codec's start.
pub const CODEC_ORDER: u32 = 300;

fn grouped(group: &str, order: u32, advanced: bool, mut v: Json) -> Json {
    let o = v.as_object_mut().expect("an object");
    o.insert("x-flwrs-group".into(), group.into());
    o.insert("x-flwrs-order".into(), order.into());
    if advanced {
        o.insert("x-flwrs-advanced".into(), true.into());
    }
    v
}

fn upload(title: &str, description: &str) -> Json {
    json!({ "title": title, "description": description, "type": "string",
            "x-flwrs-launch": { "via": "file", "source": "upload" } })
}

fn secret(title: &str, description: &str, env: &str) -> Json {
    json!({ "title": title, "description": description, "type": "string", "writeOnly": true,
            "x-flwrs-launch": { "via": "env", "alias": env } })
}

/// The connection's properties.
pub fn connection_properties() -> Map<String, Json> {
    let g = |n: u32, advanced: bool, v: Json| {
        grouped("NATS connection", CONNECTION_ORDER + n, advanced, v)
    };
    let mut key = upload(
        "TLS key",
        "Uploaded PEM file: the client certificate's private key.",
    );
    key["writeOnly"] = true.into();
    let mut creds = upload(
        "Credentials file",
        "Uploaded .creds file: a user JWT and its nkey seed (decentralized auth with accounts).",
    );
    creds["writeOnly"] = true.into();
    let mut out = Map::new();
    out.insert("url".into(), g(0, false, json!({
        "title": "Server URL", "type": "string", "minLength": 1, "default": "nats://127.0.0.1:4222",
        "description": "nats:// (tls:// for TLS) URLs; several servers comma-separated. The client follows the cluster's other servers as the server announces them." })));
    out.insert("user".into(), g(1, false, json!({
        "title": "User", "type": "string", "minLength": 1,
        "description": "User name (with a password). One way of signing in at most: a user, a token, an nkey seed or a credentials file." })));
    out.insert(
        "password".into(),
        g(
            2,
            false,
            secret("Password", "The user's password.", PASSWORD_ENV),
        ),
    );
    out.insert(
        "token".into(),
        g(
            3,
            false,
            secret("Token", "An authentication token.", TOKEN_ENV),
        ),
    );
    out.insert(
        "nkey_seed".into(),
        g(
            4,
            false,
            secret(
                "Nkey seed",
                "An nkey seed (SU…): the client signs the server's challenge with it.",
                NKEY_SEED_ENV,
            ),
        ),
    );
    out.insert("credentials".into(), g(5, false, creds));
    out.insert("tls".into(), g(6, true, json!({
        "title": "TLS", "enum": ["auto", "required", "first"], "default": "auto",
        "description": "auto: as the URLs (tls://) and the server say; required: refuse a plain connection; first: the TLS handshake before the server's greeting (servers with handshake_first)." })));
    out.insert("tls_ca".into(), g(7, true, upload(
        "CA certificate", "Uploaded PEM file: the CA(s) the server's certificate is checked with (default: the public roots).")));
    out.insert(
        "tls_cert".into(),
        g(
            8,
            true,
            upload(
                "Client certificate",
                "Uploaded PEM file: a client certificate (mTLS), with its key.",
            ),
        ),
    );
    out.insert("tls_key".into(), g(9, true, key));
    out.insert(
        "connect_timeout_ms".into(),
        g(
            10,
            true,
            json!({
        "title": "Connect timeout (ms)", "type": "integer", "minimum": 1, "default": 10000 }),
        ),
    );
    out.insert(
        "api_timeout_ms".into(),
        g(
            11,
            true,
            json!({
        "title": "JetStream timeout (ms)", "type": "integer", "minimum": 1, "default": 10000,
        "description": "How long JetStream calls and publish acknowledgements may take." }),
        ),
    );
    out
}

/// Removes every `x-flwrs-*` key below the top level (a nested schema's
/// annotations mean nothing there).
fn strip(v: &mut Json) {
    match v {
        Json::Object(o) => {
            o.retain(|k, _| !k.starts_with("x-flwrs"));
            o.values_mut().for_each(strip);
        }
        Json::Array(a) => a.iter_mut().for_each(strip),
        _ => {}
    }
}

/// The codec property (an object delivered as a JSON file) from the codec
/// plugin's launch-args schema: its settings but those the plugin fills in
/// and the uploads, which are launch args of their own.
pub fn codec_property(codec_schema: &Json, title: &str, description: &str, order: u32) -> Json {
    let mut properties = codec_schema["properties"]
        .as_object()
        .expect("the codec's properties")
        .clone();
    for key in [
        "binary_as",
        "mode",
        "input",
        "output",
        "keep",
        "schemas",
        "sample",
        "proto_files",
        "registry_ca",
        "registry_secret",
    ] {
        properties.remove(key);
    }
    // Messages are single documents: the brokers' plugins are built without
    // the codec's file formats (spreadsheets, Parquet).
    for format in ["spreadsheet", "parquet"] {
        properties.remove(format);
    }
    if let Some(Json::Array(formats)) = properties.get_mut("format").and_then(|f| f.get_mut("enum"))
    {
        formats.retain(|f| !matches!(f.as_str(), Some("spreadsheet" | "parquet")));
    }
    if let Some(format) = properties.get_mut("format").and_then(Json::as_object_mut) {
        format.insert("description".into(), json!(
            "avro: Apache Avro (datums, single-object, container files, or through a schema registry). protobuf: Protocol Buffers messages (schema from .proto files, or a schema registry)."
        ));
    }
    let mut properties = Json::Object(properties);
    strip(&mut properties);
    grouped(
        "Codec",
        order,
        false,
        json!({
        "title": title, "description": description, "type": "object",
        "additionalProperties": false, "required": ["format"], "properties": properties,
        "x-flwrs-launch": { "via": "file" } }),
    )
}

/// The codec's uploads and secret.
pub fn codec_upload_properties() -> Map<String, Json> {
    let g = |n: u32, advanced: bool, v: Json| grouped("Codec", CODEC_ORDER + 10 + n, advanced, v);
    let mut out = Map::new();
    out.insert("codec_sample".into(), g(0, false, upload(
        "Sample", "An uploaded sample document: the decoded record's fields are inferred from it when the codec's record_schema is left out.")));
    out.insert(
        "codec_proto_files".into(),
        g(
            1,
            false,
            json!({
        "title": "Proto files", "type": "array", "uniqueItems": true, "items": { "type": "string" },
        "description": "Uploaded .proto files and descriptor sets (codec format protobuf).",
        "x-flwrs-launch": { "via": "file", "source": "upload" } }),
        ),
    );
    out.insert(
        "codec_registry_secret".into(),
        g(
            2,
            true,
            secret(
                "Registry password",
                "The schema registry's password or token.",
                super::codec::REGISTRY_SECRET_ENV,
            ),
        ),
    );
    out.insert(
        "codec_registry_ca".into(),
        g(
            3,
            true,
            upload(
                "Registry CA",
                "Uploaded PEM file: the schema registry's CA(s).",
            ),
        ),
    );
    out
}

/// `schema` with the kit's parts: the connection's properties, the codec's
/// uploads, and each of `codecs` (property names) made from the codec
/// plugin's schema (keeping the title and description the file gives).
pub fn with_parts(schema: &Json, codec_schema: &Json, codecs: &[&str]) -> Json {
    let mut schema = schema.clone();
    let properties = schema["properties"].as_object_mut().expect("properties");
    properties.extend(connection_properties());
    properties.extend(codec_upload_properties());
    for (i, key) in codecs.iter().enumerate() {
        let existing = properties.get(*key).cloned().unwrap_or(Json::Null);
        let text = |k: &str, default: &str| existing[k].as_str().unwrap_or(default).to_string();
        properties.insert(
            (*key).into(),
            codec_property(
                codec_schema,
                &text("title", "Codec"),
                &text("description", "Data decoded or encoded by a format."),
                CODEC_ORDER + i as u32,
            ),
        );
    }
    schema
}

/// The package test's check: `path` (a launch-args schema) has the kit's
/// parts; `FLWRS_UPDATE=1` writes them in.
pub fn check_schema_file(path: &Path, codec_schema: &Path, codecs: &[&str]) {
    let read = |p: &Path| -> Json {
        serde_json::from_str(&std::fs::read_to_string(p).expect("the schema")).expect("JSON")
    };
    let schema = read(path);
    let expected = with_parts(&schema, &read(codec_schema), codecs);
    if expected != schema {
        if std::env::var_os("FLWRS_UPDATE").is_some() {
            let text = serde_json::to_string_pretty(&expected).expect("JSON") + "\n";
            std::fs::write(path, text).expect("written");
        } else {
            panic!(
                "{}: the NATS parts differ from the kit's (FLWRS_UPDATE=1 rewrites)",
                path.display()
            );
        }
    }
}
