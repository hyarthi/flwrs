//! The file plugins' shared location settings beside `location` itself: the
//! secret and the uploads an object store signs in with, and the configured
//! `reservations` (a remote location's URL, which the server reserves), plus
//! the launch-args schema's parts for them.

use super::{LocationConfig, Reservation, Secrets, StorageError};
use crate::configurator::Problem;
use serde_json::{Value as Json, json};
use std::path::{Path, PathBuf};

/// The environment variable the location's secret comes in.
pub const SECRET_ENV: &str = "LOCATION_SECRET";

/// The flags (flattened into a plugin's arguments).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct LocationArgs {
    /// Uploaded file: a GCS service account's JSON key
    #[arg(long)]
    pub location_credentials: Option<PathBuf>,
    /// Uploaded PEM file: CA certificates the object store's server is checked with
    #[arg(long)]
    pub location_ca: Option<PathBuf>,
    /// JSON file: the remote location's URLs the server reserves (configured)
    #[arg(long)]
    pub reservations: Option<PathBuf>,
}

impl LocationArgs {
    /// The secrets: `LOCATION_SECRET` and the uploaded files.
    pub fn secrets(&self) -> Result<Secrets, Vec<String>> {
        secrets(
            self.location_credentials.as_deref(),
            self.location_ca.as_deref(),
        )
    }

    /// The fields as the launch args' JSON has them (problems with files
    /// read into `problems`).
    pub fn form_into(&self, out: &mut serde_json::Map<String, Json>, problems: &mut Vec<String>) {
        for (key, path) in [
            ("location_credentials", &self.location_credentials),
            ("location_ca", &self.location_ca),
        ] {
            if let Some(p) = path {
                out.insert(key.into(), json!(p.to_string_lossy()));
            }
        }
        if let Some(p) = &self.reservations {
            match std::fs::read_to_string(p)
                .map_err(|e| e.to_string())
                .and_then(|t| serde_json::from_str::<Json>(&t).map_err(|e| e.to_string()))
            {
                Ok(v) => {
                    out.insert("reservations".into(), v);
                }
                Err(e) => problems.push(format!("--reservations {}: {e}", p.display())),
            }
        }
    }
}

/// The secrets: `LOCATION_SECRET` and the uploaded files at these paths.
pub fn secrets(credentials: Option<&Path>, ca: Option<&Path>) -> Result<Secrets, Vec<String>> {
    let mut problems = vec![];
    let mut read = |key: &str, path: Option<&Path>| {
        path.and_then(|p| {
            std::fs::read(p)
                .map_err(|e| problems.push(format!("{key} {}: {e}", p.display())))
                .ok()
        })
    };
    let credentials =
        read("location_credentials", credentials).map(|b| String::from_utf8_lossy(&b).into_owned());
    let ca = read("location_ca", ca);
    if problems.is_empty() {
        Ok(Secrets {
            secret: std::env::var(SECRET_ENV).ok().filter(|s| !s.is_empty()),
            credentials,
            ca,
        })
    } else {
        Err(problems)
    }
}

/// The pre-flight check of a remote location: opened with its secrets and
/// listed. Unreachable or failing for now (the network, 5xx): retryable;
/// refused (credentials, permissions, a missing bucket): permanent. A local
/// location is the plugin's to check (`None`).
pub fn preflight(location: &LocationConfig, secrets: &Secrets) -> Option<Vec<Problem>> {
    if location.is_local() {
        return None;
    }
    let problem = |e: StorageError| {
        if e.retryable() {
            Problem::retryable(e.message)
        } else {
            Problem::permanent(e.message)
        }
    };
    let opened = match location.open_with(Path::new("."), secrets) {
        Ok(l) => l,
        Err(e) => return Some(vec![problem(e)]),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => return Some(vec![Problem::retryable(format!("the runtime: {e}"))]),
    };
    let listed = runtime
        .block_on(async { tokio::time::timeout(PREFLIGHT_TIMEOUT, opened.list("", false)).await });
    Some(match listed {
        Ok(Ok(_)) => vec![],
        Ok(Err(e)) => vec![problem(e)],
        Err(_) => vec![Problem::retryable(format!(
            "{}: no answer within {}s",
            opened.describe(),
            PREFLIGHT_TIMEOUT.as_secs()
        ))],
    })
}

/// How long the pre-flight check waits for an object store.
const PREFLIGHT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// What the configurator sets `reservations` to: the location's URL when
/// it's remote (a local root is reserved as a path by the schema).
pub fn reservations(location: &LocationConfig) -> Vec<String> {
    match location.reservation("") {
        Some(Reservation::Location(url)) => vec![url],
        _ => vec![],
    }
}

/// Checks the settings' `reservations` against the location: the
/// configurator's value, else the node must be configured again.
pub fn check_reservations(location: &LocationConfig, given: &[String]) -> Result<(), String> {
    let expected = reservations(location);
    if expected == given {
        Ok(())
    } else {
        Err(format!(
            "--reservations {given:?} doesn't fit the location (configure the node again: {expected:?})"
        ))
    }
}

/// Every problem with the location's settings and its uploads (whether
/// `location_credentials` and `location_ca` are set), before it's opened.
pub fn check(location: &LocationConfig, uploads: (bool, bool)) -> Vec<String> {
    let (credentials, ca) = uploads;
    let mut problems = location.check();
    if location.is_local() {
        for (set, key) in [(credentials, "location_credentials"), (ca, "location_ca")] {
            if set {
                problems.push(format!("{key}: for an object store"));
            }
        }
    } else if credentials && location.type_name() != "gcs" {
        problems.push("location_credentials: for gcs".into());
    }
    problems
}

fn s3_variant() -> Json {
    json!({
        "title": "S3 or S3-compatible",
        "type": "object", "additionalProperties": false, "required": ["type", "bucket"],
        "properties": {
            "type": { "const": "s3" },
            "provider": { "title": "Provider", "enum": ["aws", "r2", "b2", "wasabi", "spaces", "minio", "custom"], "default": "aws",
                "description": "Fills in the endpoint: aws (Amazon S3), r2 (Cloudflare: account_id), b2 (Backblaze), wasabi, spaces (DigitalOcean): region; minio, custom: endpoint." },
            "bucket": { "title": "Bucket", "type": "string", "minLength": 1 },
            "prefix": { "title": "Prefix", "type": "string", "default": "", "description": "Everything is below this key prefix (a \"folder\" of the bucket)." },
            "region": { "title": "Region", "type": "string", "description": "Default: aws: the environment's (AWS_REGION), else us-east-1; r2: auto; others: us-east-1." },
            "endpoint": { "title": "Endpoint", "type": "string", "description": "The service's URL, e.g. http://minio:9000 (overrides the provider's)." },
            "account_id": { "title": "Account id", "type": "string", "description": "r2: the Cloudflare account." },
            "path_style": { "title": "Path-style URLs", "type": "boolean", "description": "endpoint/bucket/key rather than bucket.endpoint/key. Default: on for minio and custom." },
            "auth": { "title": "Sign in with", "enum": ["key", "identity"],
                "description": "key: the access key id and the secret access key (Secret); identity: the IAM role of the pod, task or machine the server runs on. Default: the key if one is set, else what the environment (AWS_*) or the machine has." },
            "access_key_id": { "title": "Access key id", "type": "string", "description": "With the secret access key (Secret)." },
            "conditional_writes": { "title": "Conditional writes", "type": "boolean",
                "description": "The service refuses to replace an object on request (If-None-Match). Default: on for aws, r2 and minio. Off: a write that mustn't replace looks first." }
        }
    })
}

fn gcs_variant() -> Json {
    json!({
        "title": "Google Cloud Storage",
        "type": "object", "additionalProperties": false, "required": ["type", "bucket"],
        "properties": {
            "type": { "const": "gcs" },
            "bucket": { "title": "Bucket", "type": "string", "minLength": 1 },
            "prefix": { "title": "Prefix", "type": "string", "default": "" },
            "endpoint": { "title": "Endpoint", "type": "string", "description": "Another service URL (an emulator)." }
        }
    })
}

fn azure_variant() -> Json {
    json!({
        "title": "Azure Blob Storage",
        "type": "object", "additionalProperties": false, "required": ["type", "account", "container"],
        "properties": {
            "type": { "const": "azure" },
            "account": { "title": "Storage account", "type": "string", "minLength": 1 },
            "container": { "title": "Container", "type": "string", "minLength": 1 },
            "prefix": { "title": "Prefix", "type": "string", "default": "" },
            "auth": { "title": "Sign in with", "enum": ["identity", "key", "sas", "client_secret"], "default": "identity",
                "description": "identity: a managed or workload identity, or Azure CLI's; key: the account key, sas: a SAS token, client_secret: an Entra ID application's secret (each the Secret)." },
            "client_id": { "title": "Client id", "type": "string" },
            "tenant_id": { "title": "Tenant id", "type": "string" },
            "endpoint": { "title": "Endpoint", "type": "string", "description": "Another service URL (Azurite, a sovereign cloud)." }
        }
    })
}

/// The `location` property's object-store variants (its `oneOf` after the
/// plugin's own `local` one).
pub fn remote_variants() -> Vec<Json> {
    vec![s3_variant(), gcs_variant(), azure_variant()]
}

/// The `x-flwrs-resource` of `location` (a local root, as a path).
pub fn location_resource() -> Json {
    json!({ "type": "path", "field": "root", "when": { "type": "local" } })
}

/// The launch-args schema properties beside `location`, from `order` on.
pub fn schema_properties(order: u32) -> serde_json::Map<String, Json> {
    let group = |n: u32, advanced: bool, mut v: Json| {
        let o = v.as_object_mut().expect("an object");
        o.insert("x-flwrs-group".into(), "Location".into());
        o.insert("x-flwrs-order".into(), (order + n).into());
        if advanced {
            o.insert("x-flwrs-advanced".into(), true.into());
        }
        v
    };
    let mut out = serde_json::Map::new();
    out.insert("location_secret".into(), group(0, false, json!({
        "title": "Secret", "type": "string", "writeOnly": true,
        "description": "s3: the secret access key; azure: the account key, the SAS token or the client secret (by auth).",
        "x-flwrs-launch": { "via": "env", "alias": SECRET_ENV } })));
    out.insert("location_credentials".into(), group(1, false, json!({
        "title": "Service account key", "type": "string", "writeOnly": true,
        "description": "gcs: an uploaded JSON key. Without one: the environment's (GOOGLE_APPLICATION_CREDENTIALS) or the instance's.",
        "x-flwrs-launch": { "via": "file", "source": "upload" } })));
    out.insert("location_ca".into(), group(2, true, json!({
        "title": "CA certificate", "type": "string",
        "description": "An uploaded PEM file: CAs the object store's certificate is checked with, besides the system's.",
        "x-flwrs-launch": { "via": "file", "source": "upload" } })));
    out.insert("reservations".into(), group(3, true, json!({
        "title": "Reserved locations", "type": "array", "items": { "type": "string" },
        "description": "Set by the configurator: an object store's URL, which no other node may use while this one runs.",
        "x-flwrs-launch": { "via": "file" },
        "x-flwrs-resource": { "type": "location" } })));
    out
}

/// The order the properties beside `location` start at.
pub const SCHEMA_ORDER: u32 = 80;

/// A file plugin's launch-args schema with the kit's location parts: the
/// object-store variants after the plugin's own `local` one, the
/// reservation of a local root, the properties beside it. The plugins'
/// package tests check their schema equals this (`FLWRS_UPDATE=1` rewrites).
pub fn with_location_parts(schema: &Json) -> Json {
    let mut schema = schema.clone();
    let location = &mut schema["properties"]["location"];
    let local = location["oneOf"][0].clone();
    let mut variants = vec![local];
    variants.extend(remote_variants());
    location["oneOf"] = Json::Array(variants);
    location["x-flwrs-resource"] = location_resource();
    let properties = schema["properties"].as_object_mut().expect("properties");
    properties.extend(schema_properties(SCHEMA_ORDER));
    schema
}

/// The package test's check: `path` (a launch-args schema) has the kit's
/// parts; `FLWRS_UPDATE=1` writes them in.
pub fn check_schema_file(path: &Path) {
    let text = std::fs::read_to_string(path).expect("the schema");
    let schema: Json = serde_json::from_str(&text).expect("JSON");
    let expected = with_location_parts(&schema);
    if expected != schema {
        if std::env::var_os("FLWRS_UPDATE").is_some() {
            let text = serde_json::to_string_pretty(&expected).expect("JSON") + "\n";
            std::fs::write(path, text).expect("written");
        } else {
            panic!(
                "{}: the location parts differ from the kit's (FLWRS_UPDATE=1 rewrites)",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_follow_the_location() {
        let local: LocationConfig =
            serde_json::from_value(json!({"type": "local", "root": "x"})).unwrap();
        assert!(reservations(&local).is_empty());
        #[cfg(feature = "storage-s3")]
        {
            let s3: LocationConfig =
                serde_json::from_value(json!({"type": "s3", "bucket": "b", "prefix": "in"}))
                    .unwrap();
            assert_eq!(reservations(&s3), ["s3://s3.amazonaws.com/b/in"]);
            assert!(check_reservations(&s3, &[]).is_err());
            assert_eq!(check(&s3, (true, false)), ["location_credentials: for gcs"]);
        }
        assert_eq!(
            check(&local, (false, true)),
            ["location_ca: for an object store"]
        );
        // Unreachable: retryable; local: the plugin's.
        assert!(preflight(&local, &Secrets::default()).is_none());
        #[cfg(feature = "storage-s3")]
        {
            let down: LocationConfig = serde_json::from_value(
                json!({"type": "s3", "provider": "minio", "endpoint": "http://127.0.0.1:9", "bucket": "b", "access_key_id": "a"}),
            )
            .unwrap();
            let problems = preflight(
                &down,
                &Secrets {
                    secret: Some("k".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(problems.len() == 1 && problems[0].retryable, "{problems:?}");
        }
        // Every variant reads back as settings.
        for v in remote_variants() {
            assert!(v["properties"]["type"]["const"].is_string());
        }
    }
}
