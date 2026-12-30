//! Object stores as locations (features `storage-s3`, `storage-gcs`,
//! `storage-azure`), through `object_store`: S3 and S3-compatible services
//! (a provider preset fills in the endpoint), Google Cloud Storage, Azure
//! Blob Storage. Keys are below a `prefix` of the bucket (container).
//!
//! Objects are written whole (one PUT; a file over [`MULTIPART_BYTES`] in
//! parts), so readers never see part of one. "Folders" are key prefixes.
//! Writes that mustn't replace an object use the store's conditional create
//! where it has one; elsewhere (some S3-compatible providers) the object is
//! looked for first, which only the node's reservation of its prefix makes
//! safe. A move is a copy, then a delete. There's no appending.

use super::{
    Appender, Capabilities, Entry, ErrorKind, IfExists, Location, Reservation, Result,
    StorageError, Written, check_key, join, local::numbered,
};
use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt};
use object_store::multipart::{MultipartStore, PartId};
use object_store::path::Path as ObjectPath;
use object_store::{
    GetOptions, GetRange, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload,
};
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncRead;

/// Files at least this large are uploaded in parts.
pub const MULTIPART_BYTES: u64 = 16 << 20;
/// Names tried for [`IfExists::Unique`] before giving up.
const MAX_UNIQUE: u32 = 10_000;

/// What an object store's settings leave out: secrets and uploads.
#[derive(Debug, Clone, Default)]
pub struct Secrets {
    /// S3: the secret access key; Azure: the account key, the SAS token or
    /// the client secret (by `auth`).
    pub secret: Option<String>,
    /// GCS: a service account's JSON key.
    pub credentials: Option<String>,
    /// CA certificates (PEM) to trust besides the system's.
    pub ca: Option<Vec<u8>>,
}

/// S3-compatible providers: each fills in the endpoint and what it can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum S3Provider {
    /// Amazon S3.
    #[default]
    Aws,
    /// Cloudflare R2 (`account_id`).
    R2,
    /// Backblaze B2 (`region`, e.g. us-west-004).
    B2,
    /// Wasabi (`region`).
    Wasabi,
    /// DigitalOcean Spaces (`region`, e.g. fra1).
    Spaces,
    /// MinIO (`endpoint`).
    Minio,
    /// Any other S3-compatible service (`endpoint`).
    Custom,
}

/// How an S3 location signs in. Without one: with the key if one is set, else
/// with what the environment or the machine has (`AWS_*` keys included).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum S3Auth {
    /// `access_key_id` and the secret, both from the settings.
    Key,
    /// The machine's IAM role (nothing secret): a pod's (EKS: IRSA, Pod
    /// Identity), an ECS task's or an EC2 instance's; never a key, not even
    /// one in the environment.
    Identity,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3Config {
    pub bucket: String,
    /// The key prefix everything is below (`""`: the whole bucket).
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub provider: S3Provider,
    pub region: Option<String>,
    /// The service's URL (MinIO, custom; overrides a preset's).
    pub endpoint: Option<String>,
    /// R2: the Cloudflare account id.
    pub account_id: Option<String>,
    /// Path-style addressing (`endpoint/bucket/key`); default: on for MinIO
    /// and custom endpoints.
    pub path_style: Option<bool>,
    pub auth: Option<S3Auth>,
    /// Without one (and without `auth`), credentials come from the
    /// environment, the instance or the task role (AWS).
    pub access_key_id: Option<String>,
    /// Whether the service honours `If-None-Match: *` (conditional create);
    /// default: as the provider is known to.
    pub conditional_writes: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcsConfig {
    pub bucket: String,
    #[serde(default)]
    pub prefix: String,
    /// Another service URL (an emulator).
    pub endpoint: Option<String>,
}

/// How an Azure location signs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AzureAuth {
    /// The storage account's key (the secret).
    Key,
    /// A SAS token (the secret).
    Sas,
    /// An Entra ID application: `client_id`, `tenant_id`, the secret.
    ClientSecret,
    /// A managed or workload identity, or Azure CLI's (nothing secret).
    #[default]
    Identity,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AzureConfig {
    pub account: String,
    pub container: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub auth: AzureAuth,
    pub client_id: Option<String>,
    pub tenant_id: Option<String>,
    /// Another service URL (Azurite, a sovereign cloud).
    pub endpoint: Option<String>,
}

fn check_prefix(prefix: &str, problems: &mut Vec<String>) {
    if let Err(e) = check_key(prefix.trim_matches('/')) {
        problems.push(format!("location.prefix: {e}"));
    }
}

fn check_url(name: &str, url: &Option<String>, problems: &mut Vec<String>) {
    if let Some(u) = url
        && url::Url::parse(u)
            .map(|u| !matches!(u.scheme(), "http" | "https") || u.host_str().is_none())
            .unwrap_or(true)
    {
        problems.push(format!("location.{name}: {u:?} isn't an http(s) URL"));
    }
}

impl S3Config {
    /// The endpoint the provider's preset gives, if any.
    pub fn endpoint(&self) -> std::result::Result<Option<String>, String> {
        if let Some(e) = &self.endpoint {
            return Ok(Some(e.trim_end_matches('/').to_string()));
        }
        let region = || {
            self.region
                .clone()
                .ok_or_else(|| format!("location.region: needed for provider {:?}", self.provider))
        };
        Ok(match self.provider {
            S3Provider::Aws => None,
            S3Provider::R2 => Some(format!(
                "https://{}.r2.cloudflarestorage.com",
                self.account_id
                    .as_deref()
                    .ok_or("location.account_id: needed for provider r2 (or an endpoint)")?
            )),
            S3Provider::B2 => Some(format!("https://s3.{}.backblazeb2.com", region()?)),
            S3Provider::Wasabi => Some(format!("https://s3.{}.wasabisys.com", region()?)),
            S3Provider::Spaces => Some(format!("https://{}.digitaloceanspaces.com", region()?)),
            S3Provider::Minio | S3Provider::Custom => {
                return Err(
                    format!("location.endpoint: needed for provider {:?}", self.provider)
                        .to_lowercase(),
                );
            }
        })
    }

    pub fn region(&self) -> String {
        match (&self.region, self.provider) {
            (Some(r), _) => r.clone(),
            (None, S3Provider::R2) => "auto".into(),
            (None, _) => "us-east-1".into(),
        }
    }

    pub fn path_style(&self) -> bool {
        self.path_style.unwrap_or(matches!(
            self.provider,
            S3Provider::Minio | S3Provider::Custom
        ))
    }

    /// Conditional create: what AWS (since 2024), R2 and MinIO document.
    pub fn conditional(&self) -> bool {
        self.conditional_writes.unwrap_or(matches!(
            self.provider,
            S3Provider::Aws | S3Provider::R2 | S3Provider::Minio
        ))
    }

    pub fn check(&self, problems: &mut Vec<String>) {
        if self.bucket.is_empty() || self.bucket.contains('/') {
            problems.push("location.bucket: a bucket's name".into());
        }
        check_prefix(&self.prefix, problems);
        check_url("endpoint", &self.endpoint, problems);
        if let Err(e) = self.endpoint() {
            problems.push(e);
        }
        if self.account_id.is_some() && self.provider != S3Provider::R2 {
            problems.push("location.account_id: for provider r2".into());
        }
        match (self.auth, &self.access_key_id) {
            (Some(S3Auth::Key), None) => {
                problems.push("location.access_key_id: needed for auth key".into())
            }
            (Some(S3Auth::Identity), Some(_)) => problems.push(
                "location.access_key_id: for auth key (identity signs in without one)".into(),
            ),
            _ => {}
        }
    }

    /// `s3://<endpoint host>/<bucket>/<prefix>` (AWS: `s3.amazonaws.com`).
    pub fn url(&self, prefix: &str) -> String {
        let host = self
            .endpoint()
            .ok()
            .flatten()
            .and_then(|e| url::Url::parse(&e).ok())
            .and_then(|u| {
                u.host_str().map(|h| match u.port() {
                    Some(p) => format!("{h}:{p}"),
                    None => h.to_string(),
                })
            })
            .unwrap_or_else(|| "s3.amazonaws.com".into());
        format!(
            "s3://{host}/{}",
            join(&self.bucket, &join(self.prefix.trim_matches('/'), prefix))
        )
    }
}

impl GcsConfig {
    pub fn check(&self, problems: &mut Vec<String>) {
        if self.bucket.is_empty() || self.bucket.contains('/') {
            problems.push("location.bucket: a bucket's name".into());
        }
        check_prefix(&self.prefix, problems);
        check_url("endpoint", &self.endpoint, problems);
    }

    pub fn url(&self, prefix: &str) -> String {
        format!(
            "gcs://{}/{}",
            self.bucket,
            join(self.prefix.trim_matches('/'), prefix)
        )
    }
}

impl AzureConfig {
    pub fn check(&self, problems: &mut Vec<String>) {
        if self.account.is_empty() || !self.account.chars().all(|c| c.is_ascii_alphanumeric()) {
            problems.push("location.account: a storage account's name (letters and digits)".into());
        }
        if self.container.is_empty() || self.container.contains('/') {
            problems.push("location.container: a container's name".into());
        }
        check_prefix(&self.prefix, problems);
        check_url("endpoint", &self.endpoint, problems);
        let app = self.client_id.is_some() || self.tenant_id.is_some();
        match self.auth {
            AzureAuth::ClientSecret if self.client_id.is_none() || self.tenant_id.is_none() => {
                problems.push("location: auth client_secret needs client_id and tenant_id".into())
            }
            AzureAuth::Key | AzureAuth::Sas if app => problems.push(
                "location: client_id and tenant_id are for auth client_secret or identity".into(),
            ),
            _ => {}
        }
    }

    pub fn url(&self, prefix: &str) -> String {
        format!(
            "azure://{}/{}",
            self.account,
            join(
                &self.container,
                &join(self.prefix.trim_matches('/'), prefix)
            )
        )
    }
}

fn client_options(secrets: &Secrets, http: bool) -> Result<object_store::ClientOptions> {
    let mut options = object_store::ClientOptions::new().with_allow_http(http);
    if let Some(pem) = &secrets.ca {
        let certs = object_store::Certificate::from_pem_bundle(pem)
            .map_err(|e| StorageError::refused(format!("location CA: {e}")))?;
        for cert in certs {
            options = options.with_root_certificate(cert);
        }
    }
    Ok(options)
}

/// Retries inside one request: a few, within 30 s. Longer outages are the
/// hub's to retry (a retryable NACK), so an event isn't held for minutes.
fn retry() -> object_store::RetryConfig {
    object_store::RetryConfig {
        max_retries: 3,
        retry_timeout: std::time::Duration::from_secs(30),
        ..Default::default()
    }
}

fn is_http(endpoint: &Option<String>) -> bool {
    endpoint
        .as_deref()
        .is_some_and(|e| e.starts_with("http://"))
}

fn config_error(e: object_store::Error) -> StorageError {
    StorageError::refused(format!("location: {}", with_causes(&e)))
}

/// An error with what caused it: an HTTP client that can't be made only says
/// "builder error" itself (e.g. on a system without CA certificates).
fn with_causes(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(e) = cause {
        let message = e.to_string();
        if !text.contains(&message) {
            text = format!("{text}: {message}");
        }
        cause = e.source();
    }
    text
}

/// The process' environment, but for what isn't text.
#[cfg(any(feature = "storage-s3", feature = "storage-azure"))]
fn process_env() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
}

#[cfg(feature = "storage-s3")]
pub fn open_s3(config: &S3Config, secrets: &Secrets) -> Result<ObjectLocation> {
    open_s3_in(config, secrets, process_env())
}

/// [`open_s3`] with `env` as the environment.
#[cfg(feature = "storage-s3")]
fn open_s3_in(
    config: &S3Config,
    secrets: &Secrets,
    env: impl Iterator<Item = (String, String)>,
) -> Result<ObjectLocation> {
    use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey, S3ConditionalPut};
    let endpoint = config.endpoint().map_err(StorageError::refused)?;
    match config.auth {
        Some(S3Auth::Key) if config.access_key_id.is_none() || secrets.secret.is_none() => {
            return Err(StorageError::refused(
                "location: auth key needs access_key_id and the secret",
            ));
        }
        Some(S3Auth::Identity) if config.access_key_id.is_some() || secrets.secret.is_some() => {
            return Err(StorageError::refused(
                "location: auth identity takes no access_key_id and no secret",
            ));
        }
        _ => {}
    }
    // The environment's AWS_* settings first, ours over them. Its key (with a
    // session token) must not mix with ours, nor stand in for a role.
    let own_key = config.access_key_id.is_some() && secrets.secret.is_some();
    let no_env_key = own_key || config.auth == Some(S3Auth::Identity);
    let mut b = AmazonS3Builder::new();
    for (name, value) in env.filter(|(name, _)| name.starts_with("AWS_")) {
        let Ok(key) = name.to_ascii_lowercase().parse::<AmazonS3ConfigKey>() else {
            continue;
        };
        let is_key = matches!(
            key,
            AmazonS3ConfigKey::AccessKeyId
                | AmazonS3ConfigKey::SecretAccessKey
                | AmazonS3ConfigKey::Token
        );
        if !(is_key && no_env_key) {
            b = b.with_config(key, value);
        }
    }
    // On AWS, the environment knows the region where the settings don't (EKS
    // and ECS set AWS_REGION).
    if config.region.is_some()
        || config.provider != S3Provider::Aws
        || b.get_config_value(&AmazonS3ConfigKey::Region).is_none()
    {
        b = b.with_region(config.region());
    }
    let mut b = b
        .with_bucket_name(&config.bucket)
        .with_virtual_hosted_style_request(!config.path_style())
        .with_client_options(client_options(secrets, is_http(&endpoint))?)
        .with_retry(retry())
        .with_conditional_put(if config.conditional() {
            S3ConditionalPut::ETagMatch
        } else {
            S3ConditionalPut::Disabled
        });
    if let Some(e) = &endpoint {
        b = b.with_endpoint(e);
    }
    if let Some(id) = &config.access_key_id {
        b = b.with_access_key_id(id);
    }
    if let Some(secret) = &secrets.secret {
        b = b.with_secret_access_key(secret);
    }
    let store = Arc::new(b.build().map_err(config_error)?);
    Ok(ObjectLocation::new(
        store.clone(),
        &config.prefix,
        config.url(""),
        config.conditional(),
    )
    .with_multipart(store.clone())
    .with_signer(store))
}

#[cfg(feature = "storage-gcs")]
pub fn open_gcs(config: &GcsConfig, secrets: &Secrets) -> Result<ObjectLocation> {
    use object_store::gcp::GoogleCloudStorageBuilder;
    let mut b = GoogleCloudStorageBuilder::from_env()
        .with_bucket_name(&config.bucket)
        .with_client_options(client_options(secrets, is_http(&config.endpoint))?)
        .with_retry(retry());
    if let Some(e) = &config.endpoint {
        b = b.with_base_url(e);
    }
    if let Some(key) = &secrets.credentials {
        b = b.with_service_account_key(key);
    }
    let store = Arc::new(b.build().map_err(config_error)?);
    Ok(
        ObjectLocation::new(store.clone(), &config.prefix, config.url(""), true)
            .with_multipart(store.clone())
            .with_signer(store),
    )
}

#[cfg(feature = "storage-azure")]
pub fn open_azure(config: &AzureConfig, secrets: &Secrets) -> Result<ObjectLocation> {
    open_azure_in(config, secrets, process_env())
}

/// [`open_azure`] with `env` as the environment.
#[cfg(feature = "storage-azure")]
fn open_azure_in(
    config: &AzureConfig,
    secrets: &Secrets,
    env: impl Iterator<Item = (String, String)>,
) -> Result<ObjectLocation> {
    use object_store::azure::{AzureConfigKey, MicrosoftAzureBuilder};
    let mut b = MicrosoftAzureBuilder::new();
    for (name, value) in env {
        if name == "IDENTITY_ENDPOINT" {
            b = b.with_msi_endpoint(value);
        } else if name.starts_with("AZURE_")
            && let Ok(key) = name.to_ascii_lowercase().parse::<AzureConfigKey>()
        {
            b = b.with_config(key, value);
        }
    }
    b = b
        .with_account(&config.account)
        .with_container_name(&config.container)
        .with_client_options(client_options(secrets, is_http(&config.endpoint))?)
        .with_retry(retry());
    if let Some(e) = &config.endpoint {
        b = b
            .with_endpoint(e.clone())
            .with_allow_http(is_http(&config.endpoint));
    }
    let secret = || {
        secrets.secret.clone().ok_or_else(|| {
            StorageError::refused(
                format!("location: auth {:?} needs the secret", config.auth).to_lowercase(),
            )
        })
    };
    // Said outright: left to itself, the store prefers an identity it finds
    // in the environment (a pod's) to a SAS token or a client secret.
    let kind = match config.auth {
        AzureAuth::Key => Some("access_key"),
        AzureAuth::Sas => Some("sas_token"),
        AzureAuth::ClientSecret => Some("client_secret"),
        AzureAuth::Identity => None,
    };
    if let Some(kind) = kind {
        b = b.with_config(AzureConfigKey::CredentialType, kind);
    }
    b = match config.auth {
        AzureAuth::Key => b.with_access_key(secret()?),
        AzureAuth::Sas => {
            let pairs: Vec<(String, String)> =
                url::form_urlencoded::parse(secret()?.trim_start_matches('?').as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
            b.with_sas_authorization(pairs)
        }
        AzureAuth::ClientSecret => b.with_client_secret_authorization(
            config.client_id.clone().unwrap_or_default(),
            secret()?,
            config.tenant_id.clone().unwrap_or_default(),
        ),
        AzureAuth::Identity => {
            let mut b = b;
            if let Some(id) = &config.client_id {
                b = b.with_client_id(id);
            }
            if let Some(t) = &config.tenant_id {
                b = b.with_tenant_id(t);
            }
            b
        }
    };
    let store = Arc::new(b.build().map_err(config_error)?);
    Ok(
        ObjectLocation::new(store.clone(), &config.prefix, config.url(""), true)
            .with_multipart(store.clone())
            .with_signer(store),
    )
}

/// An object store's error: not found, exists, refused (permissions,
/// configuration, a 4xx answer), else retryable (the network, 5xx, 429).
pub fn error(what: &str, e: object_store::Error) -> StorageError {
    use object_store::Error as E;
    let kind = match &e {
        E::NotFound { .. } => ErrorKind::NotFound,
        E::AlreadyExists { .. } | E::Precondition { .. } => ErrorKind::Exists,
        E::PermissionDenied { .. }
        | E::Unauthenticated { .. }
        | E::InvalidPath { .. }
        | E::NotSupported { .. }
        | E::NotImplemented { .. }
        | E::UnknownConfigurationKey { .. } => ErrorKind::Refused,
        other => match status_of(&other.to_string()) {
            Some(s) if (400..500).contains(&s) && s != 408 && s != 429 => ErrorKind::Refused,
            _ => ErrorKind::Retryable,
        },
    };
    StorageError::new(kind, format!("{what}: {e}"))
}

/// The HTTP status a client error names (`… status code: 403 Forbidden …`).
fn status_of(message: &str) -> Option<u16> {
    let at = message.find("status code: ")? + "status code: ".len();
    message.get(at..at + 3)?.parse().ok()
}

/// Parts of an upload that resumes (S3 wants at least 5 MiB but the last).
pub const PART_BYTES: u64 = 8 << 20;

fn remove_consumed(file: &Path) {
    if let Err(e) = std::fs::remove_file(file) {
        log::warn!("{}: not removed after its upload: {e}", file.display());
    }
}

/// Which file an upload's state is about: its size and modify time.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
struct Stamp {
    size: u64,
    modify_ns: u64,
}

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Stamp {
        Stamp {
            size: meta.len(),
            modify_ns: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as u64),
        }
    }
}

/// An upload in parts, as its state file keeps it.
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
struct Upload {
    /// The key it writes (chosen once, by `if_exists`).
    key: String,
    /// The store's upload id.
    id: String,
    stamp: Stamp,
    part_bytes: u64,
    /// The parts done, in order.
    parts: Vec<String>,
}

impl Upload {
    fn load(state: &Path) -> Option<Upload> {
        let text = std::fs::read_to_string(state).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Written beside, synced, renamed: a crash leaves the old or the new.
    fn save(&self, state: &Path) -> Result<()> {
        let io = |e: std::io::Error| StorageError::io(&state.display().to_string(), &e);
        let mut tmp = state.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        let text = serde_json::to_vec(self).expect("an upload's state");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp).map_err(io)?;
            f.write_all(&text).map_err(io)?;
            f.sync_data().map_err(io)?;
        }
        std::fs::rename(&tmp, state).map_err(io)
    }
}

/// An object store below a prefix, as a [`Location`].
pub struct ObjectLocation {
    store: Arc<dyn ObjectStore>,
    /// The prefix, without slashes at its ends (`""`: the whole bucket).
    root: String,
    /// The location's URL (for messages and reservations).
    url: String,
    conditional: bool,
    /// The same store's parts API, for uploads that resume.
    multipart: Option<Arc<dyn MultipartStore>>,
    /// The same store's URL signer (S3, GCS, Azure).
    signer: Option<Arc<dyn object_store::signer::Signer>>,
}

impl ObjectLocation {
    pub fn new(store: Arc<dyn ObjectStore>, prefix: &str, url: String, conditional: bool) -> Self {
        ObjectLocation {
            store,
            root: prefix.trim_matches('/').to_string(),
            url,
            conditional,
            multipart: None,
            signer: None,
        }
    }

    /// Signed URLs ([`Location::signed_url`]) through `signer` (the same
    /// store's).
    pub fn with_signer(mut self, signer: Arc<dyn object_store::signer::Signer>) -> Self {
        self.signer = Some(signer);
        self
    }

    /// Uploads resume through `store` (the same store's parts API).
    pub fn with_multipart(mut self, store: Arc<dyn MultipartStore>) -> Self {
        self.multipart = Some(store);
        self
    }

    fn path(&self, key: &str) -> Result<ObjectPath> {
        check_key(key)?;
        Ok(ObjectPath::from(join(&self.root, key)))
    }

    fn key_of(&self, path: &ObjectPath) -> Option<String> {
        let full = path.as_ref();
        if self.root.is_empty() {
            return Some(full.to_string());
        }
        full.strip_prefix(&self.root)?
            .strip_prefix('/')
            .map(str::to_string)
    }

    fn entry(&self, meta: &object_store::ObjectMeta) -> Option<Entry> {
        Some(Entry {
            key: self.key_of(&meta.location)?,
            size: meta.size,
            modify_time: Some(meta.last_modified.timestamp_millis()),
            etag: meta.e_tag.clone(),
        })
    }

    async fn exists(&self, path: &ObjectPath, key: &str) -> Result<bool> {
        match self.store.head(path).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(error(key, e)),
        }
    }

    /// One attempt at `key` that mustn't replace an object: `Ok(false)` if
    /// one is there.
    async fn create(&self, key: &str, data: &PutPayload) -> Result<bool> {
        let path = self.path(key)?;
        if !self.conditional && self.exists(&path, key).await? {
            return Ok(false);
        }
        let mode = if self.conditional {
            PutMode::Create
        } else {
            PutMode::Overwrite
        };
        match self
            .store
            .put_opts(
                &path,
                data.clone(),
                PutOptions {
                    mode,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => Ok(false),
            Err(e) => Err(error(key, e)),
        }
    }

    async fn write(&self, key: &str, data: PutPayload, if_exists: IfExists) -> Result<Written> {
        match if_exists {
            IfExists::Overwrite => {
                let path = self.path(key)?;
                self.store
                    .put(&path, data)
                    .await
                    .map_err(|e| error(key, e))?;
                Ok(Written::At(key.to_string()))
            }
            IfExists::Skip => Ok(if self.create(key, &data).await? {
                Written::At(key.to_string())
            } else {
                Written::Skipped
            }),
            IfExists::Fail => {
                if self.create(key, &data).await? {
                    Ok(Written::At(key.to_string()))
                } else {
                    Err(StorageError::new(
                        ErrorKind::Exists,
                        format!("{key}: exists"),
                    ))
                }
            }
            IfExists::Unique => {
                for n in 0..MAX_UNIQUE {
                    let candidate = if n == 0 {
                        key.to_string()
                    } else {
                        numbered(key, n)
                    };
                    if self.create(&candidate, &data).await? {
                        return Ok(Written::At(candidate));
                    }
                }
                Err(StorageError::refused(format!("{key}: no free name")))
            }
        }
    }

    /// A free key for `key` by `if_exists`, looked for (not atomic: for
    /// uploads in parts and moves, which have no conditional create).
    async fn free_key(&self, key: &str, if_exists: IfExists) -> Result<Option<String>> {
        if if_exists == IfExists::Overwrite || !self.exists(&self.path(key)?, key).await? {
            return Ok(Some(key.to_string()));
        }
        match if_exists {
            IfExists::Skip => Ok(None),
            IfExists::Fail => Err(StorageError::new(
                ErrorKind::Exists,
                format!("{key}: exists"),
            )),
            _ => {
                for n in 1..MAX_UNIQUE {
                    let candidate = numbered(key, n);
                    if !self.exists(&self.path(&candidate)?, &candidate).await? {
                        return Ok(Some(candidate));
                    }
                }
                Err(StorageError::refused(format!("{key}: no free name")))
            }
        }
    }
}

#[async_trait]
impl Location for ObjectLocation {
    fn describe(&self) -> String {
        self.url.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            ranged_reads: true,
            resumable_uploads: self.multipart.is_some(),
            ..Capabilities::default()
        }
    }

    fn reservation(&self, prefix: &str) -> Option<Reservation> {
        Some(Reservation::Location(match prefix {
            "" => self.url.clone(),
            p => format!("{}/{}", self.url.trim_end_matches('/'), p.trim_matches('/')),
        }))
    }

    async fn list(&self, prefix: &str, recursive: bool) -> Result<Vec<Entry>> {
        check_key(prefix)?;
        let base = join(&self.root, prefix);
        let base = (!base.is_empty()).then(|| ObjectPath::from(base));
        let metas: Vec<object_store::ObjectMeta> = if recursive {
            self.store
                .list(base.as_ref())
                .try_collect()
                .await
                .map_err(|e| error(&self.url, e))?
        } else {
            self.store
                .list_with_delimiter(base.as_ref())
                .await
                .map_err(|e| error(&self.url, e))?
                .objects
        };
        Ok(metas.iter().filter_map(|m| self.entry(m)).collect())
    }

    async fn stat(&self, key: &str) -> Result<Option<Entry>> {
        let path = self.path(key)?;
        match self.store.head(&path).await {
            Ok(meta) => Ok(self.entry(&meta)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(error(key, e)),
        }
    }

    async fn read(&self, key: &str, offset: u64) -> Result<Box<dyn AsyncRead + Send + Unpin>> {
        self.read_version(key, offset, None).await
    }

    async fn read_version(
        &self,
        key: &str,
        offset: u64,
        etag: Option<&str>,
    ) -> Result<Box<dyn AsyncRead + Send + Unpin>> {
        let path = self.path(key)?;
        let changed = |e: object_store::Error| match e {
            object_store::Error::Precondition { .. } | object_store::Error::NotModified { .. } => {
                StorageError::new(ErrorKind::Changed, format!("{key}: changed since"))
            }
            e => error(key, e),
        };
        if offset > 0 {
            // A range at or past the end is an error to the stores.
            let meta = self.store.head(&path).await.map_err(|e| error(key, e))?;
            if etag.is_some_and(|t| meta.e_tag.as_deref() != Some(t)) {
                return Err(StorageError::new(
                    ErrorKind::Changed,
                    format!("{key}: changed since"),
                ));
            }
            if offset >= meta.size {
                return Ok(Box::new(tokio::io::empty()));
            }
        }
        let options = GetOptions {
            range: (offset > 0).then_some(GetRange::Offset(offset)),
            if_match: etag.map(str::to_string),
            ..Default::default()
        };
        let got = self.store.get_opts(&path, options).await.map_err(changed)?;
        // Also checked here: some S3-compatible services ignore If-Match.
        if let (Some(want), Some(have)) = (etag, got.meta.e_tag.as_deref())
            && want != have
        {
            return Err(StorageError::new(
                ErrorKind::Changed,
                format!("{key}: changed since"),
            ));
        }
        let key = key.to_string();
        let stream = got
            .into_stream()
            .map(move |r| r.map_err(|e| std::io::Error::other(error(&key, e))));
        Ok(Box::new(tokio_util::io::StreamReader::new(stream)))
    }

    fn local_path(&self, _: &str) -> Option<std::path::PathBuf> {
        None
    }

    async fn put(&self, key: &str, data: Vec<u8>, if_exists: IfExists) -> Result<Written> {
        self.write(key, PutPayload::from(data), if_exists).await
    }

    async fn put_file(&self, key: &str, file: &Path, if_exists: IfExists) -> Result<Written> {
        let size = std::fs::metadata(file)
            .map_err(|e| StorageError::io(&file.display().to_string(), &e))?
            .len();
        let written = if size < MULTIPART_BYTES {
            let data = tokio::fs::read(file)
                .await
                .map_err(|e| StorageError::io(&file.display().to_string(), &e))?;
            self.put(key, data, if_exists).await?
        } else {
            let Some(target) = self.free_key(key, if_exists).await? else {
                return Ok(Written::Skipped);
            };
            let path = self.path(&target)?;
            let upload = self
                .store
                .put_multipart(&path)
                .await
                .map_err(|e| error(&target, e))?;
            let mut writer = object_store::WriteMultipart::new(upload);
            let mut f = tokio::fs::File::open(file)
                .await
                .map_err(|e| StorageError::io(&file.display().to_string(), &e))?;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                use tokio::io::AsyncReadExt;
                let n = f
                    .read(&mut buf)
                    .await
                    .map_err(|e| StorageError::io(&file.display().to_string(), &e))?;
                if n == 0 {
                    break;
                }
                writer
                    .wait_for_capacity(8)
                    .await
                    .map_err(|e| error(&target, e))?;
                writer.write(&buf[..n]);
            }
            writer.finish().await.map_err(|e| error(&target, e))?;
            Written::At(target)
        };
        remove_consumed(file);
        Ok(written)
    }

    async fn put_file_resumable(
        &self,
        key: &str,
        file: &Path,
        if_exists: IfExists,
        state: &Path,
    ) -> Result<Written> {
        let meta = std::fs::metadata(file)
            .map_err(|e| StorageError::io(&file.display().to_string(), &e))?;
        let Some(parts_api) = self
            .multipart
            .clone()
            .filter(|_| meta.len() >= MULTIPART_BYTES)
        else {
            let _ = std::fs::remove_file(state);
            return self.put_file(key, file, if_exists).await;
        };
        let stamp = Stamp::of(&meta);
        let kept = Upload::load(state);
        let mut upload = match kept {
            Some(u) if u.stamp == stamp && u.part_bytes == PART_BYTES => {
                log::debug!("{}: upload resumed after {} part(s)", u.key, u.parts.len());
                u
            }
            other => {
                if let Some(old) = other {
                    // Another file now: its upload is dropped.
                    if let Ok(path) = self.path(&old.key) {
                        let _ = parts_api.abort_multipart(&path, &old.id).await;
                    }
                }
                let Some(target) = self.free_key(key, if_exists).await? else {
                    let _ = std::fs::remove_file(state);
                    remove_consumed(file);
                    return Ok(Written::Skipped);
                };
                let id = parts_api
                    .create_multipart(&self.path(&target)?)
                    .await
                    .map_err(|e| error(&target, e))?;
                let u = Upload {
                    key: target,
                    id,
                    stamp,
                    part_bytes: PART_BYTES,
                    parts: vec![],
                };
                u.save(state)?;
                u
            }
        };
        let path = self.path(&upload.key)?;
        // An upload the store forgot (expired, aborted) starts over next time.
        let gone = |e: object_store::Error, state: &Path| {
            if matches!(e, object_store::Error::NotFound { .. }) {
                let _ = std::fs::remove_file(state);
                StorageError::new(
                    ErrorKind::Retryable,
                    format!(
                        "{}: the upload in parts is gone; it starts over",
                        upload.key
                    ),
                )
            } else {
                error(&upload.key, e)
            }
        };
        let size = meta.len();
        let count = size.div_ceil(PART_BYTES) as usize;
        let mut source = std::fs::File::open(file)
            .map_err(|e| StorageError::io(&file.display().to_string(), &e))?;
        for index in upload.parts.len()..count {
            let start = index as u64 * PART_BYTES;
            let len = PART_BYTES.min(size - start) as usize;
            let mut chunk = vec![0u8; len];
            {
                use std::io::{Read, Seek};
                source
                    .seek(std::io::SeekFrom::Start(start))
                    .and_then(|_| source.read_exact(&mut chunk))
                    .map_err(|e| StorageError::io(&file.display().to_string(), &e))?;
            }
            let part = parts_api
                .put_part(&path, &upload.id, index, PutPayload::from(chunk))
                .await
                .map_err(|e| gone(e, state))?;
            upload.parts.push(part.content_id);
            upload.save(state)?;
        }
        let parts = upload
            .parts
            .iter()
            .map(|id| PartId {
                content_id: id.clone(),
            })
            .collect();
        parts_api
            .complete_multipart(&path, &upload.id, parts)
            .await
            .map_err(|e| gone(e, state))?;
        let _ = std::fs::remove_file(state);
        remove_consumed(file);
        Ok(Written::At(upload.key))
    }

    async fn appender(&self, key: &str) -> Result<Box<dyn Appender>> {
        Err(StorageError::refused(format!(
            "{key}: {} can't append (objects are written whole)",
            self.url
        )))
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let path = self.path(key)?;
        match self.store.delete(&path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(error(key, e)),
        }
    }

    async fn rename(&self, from: &str, to: &str, if_exists: IfExists) -> Result<Written> {
        let source = self.path(from)?;
        let Some(target) = self.free_key(to, if_exists).await? else {
            return Ok(Written::Skipped);
        };
        self.store
            .copy(&source, &self.path(&target)?)
            .await
            .map_err(|e| error(from, e))?;
        self.delete(from).await?;
        Ok(Written::At(target))
    }

    async fn signed_url(
        &self,
        key: &str,
        write: bool,
        expires: std::time::Duration,
    ) -> Result<Option<String>> {
        let Some(signer) = &self.signer else {
            return Ok(None);
        };
        let method = if write {
            object_store::signer::Method::PUT
        } else {
            object_store::signer::Method::GET
        };
        let url = signer
            .signed_url(method, &self.path(key)?, expires)
            .await
            .map_err(|e| error(key, e))?;
        Ok(Some(url.to_string()))
    }

    async fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.store
            .copy(&self.path(from)?, &self.path(to)?)
            .await
            .map_err(|e| error(from, e))
    }
}

#[cfg(all(
    test,
    feature = "s3-test-server",
    feature = "storage-azure",
    feature = "http"
))]
#[path = "identity_tests.rs"]
mod identity_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> ObjectLocation {
        ObjectLocation::new(
            Arc::new(object_store::memory::InMemory::new()),
            "base/dir",
            "s3://mem/bucket/base/dir".into(),
            true,
        )
    }

    #[test]
    fn a_wrong_setting_names_its_cause() {
        let cause = std::io::Error::other("no CA certificates");
        let error = object_store::Error::Generic {
            store: "S3",
            source: Box::new(Hidden(cause)),
        };
        let text = config_error(error).to_string();
        assert!(text.contains("builder error: no CA certificates"), "{text}");
    }

    /// An error that doesn't show its cause, as reqwest's.
    #[derive(Debug)]
    struct Hidden(std::io::Error);

    impl std::fmt::Display for Hidden {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("builder error")
        }
    }

    impl std::error::Error for Hidden {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[tokio::test]
    async fn conformance() {
        super::super::conformance::run(&memory()).await;
        let mut unconditional = memory();
        unconditional.conditional = false;
        super::super::conformance::run(&unconditional).await;
    }

    #[tokio::test]
    async fn large_files_go_in_parts() {
        let loc = memory();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big");
        std::fs::write(&file, vec![7u8; MULTIPART_BYTES as usize + 5]).unwrap();
        loc.put_file("big.bin", &file, IfExists::Fail)
            .await
            .unwrap();
        assert!(!file.exists());
        assert_eq!(
            loc.stat("big.bin").await.unwrap().unwrap().size,
            MULTIPART_BYTES + 5
        );
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            loc.put_file("big.bin", &file, IfExists::Unique)
                .await
                .unwrap(),
            Written::At("big-1.bin".into())
        );
        assert!(loc.appender("x").await.is_err());
        assert_eq!(
            loc.reservation("in"),
            Some(Reservation::Location("s3://mem/bucket/base/dir/in".into()))
        );
    }

    #[cfg(feature = "s3-test-server")]
    #[tokio::test(flavor = "multi_thread")]
    async fn conformance_over_s3() {
        use super::super::s3_test_server::{S3TestServer, SECRET_KEY};
        let dir = tempfile::tempdir().unwrap();
        let server = S3TestServer::start(dir.path()).await;
        server.bucket("data");
        let config: S3Config =
            match serde_json::from_value(server.location("data", "in/x")).unwrap() {
                super::super::LocationConfig::S3(c) => c,
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            };
        let secrets = Secrets {
            secret: Some(SECRET_KEY.into()),
            ..Default::default()
        };
        let loc = open_s3(&config, &secrets).unwrap();
        assert_eq!(
            loc.describe(),
            format!(
                "s3://{}/data/in/x",
                server.endpoint.trim_start_matches("http://")
            )
        );
        super::super::conformance::run(&loc).await;
        remote_checks(&loc, dir.path()).await;
        // Wrong key: refused, not retried.
        let bad = open_s3(
            &config,
            &Secrets {
                secret: Some("nope".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            bad.list("", true).await.unwrap_err().kind,
            ErrorKind::Refused
        );
        // A missing bucket.
        let mut missing = config.clone();
        missing.bucket = "nope".into();
        assert!(
            open_s3(&missing, &secrets)
                .unwrap()
                .list("", true)
                .await
                .is_err()
        );
    }

    /// What a remote store does beyond the conformance suite, over HTTP:
    /// files in parts, in parts that resume, a download that resumes, a read
    /// of a version that changed.
    #[cfg(any(feature = "s3-test-server", feature = "storage-azure"))]
    async fn remote_checks(loc: &ObjectLocation, dir: &Path) {
        let file = dir.join("big.tmp");
        std::fs::write(&file, vec![1u8; MULTIPART_BYTES as usize + 3]).unwrap();
        loc.put_file("big.bin", &file, IfExists::Fail)
            .await
            .unwrap();
        assert_eq!(
            loc.stat("big.bin").await.unwrap().unwrap().size,
            MULTIPART_BYTES + 3
        );
        let state = dir.join("big.upload");
        std::fs::write(&file, vec![2u8; MULTIPART_BYTES as usize + 7]).unwrap();
        loc.put_file_resumable("parts.bin", &file, IfExists::Fail, &state)
            .await
            .unwrap();
        assert!(!state.exists());
        assert_eq!(
            loc.stat("parts.bin").await.unwrap().unwrap().size,
            MULTIPART_BYTES + 7
        );
        let dest = dir.join("parts.part");
        std::fs::write(&dest, vec![2u8; 3]).unwrap();
        let etag = loc.stat("parts.bin").await.unwrap().unwrap().etag.unwrap();
        std::fs::write(dir.join("parts.part.version"), &etag).unwrap();
        let got = super::super::transfer::download(loc, "parts.bin", &dest)
            .await
            .unwrap();
        assert_eq!(got.metadata().unwrap().len(), MULTIPART_BYTES + 7);
        drop(got);
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            vec![2u8; MULTIPART_BYTES as usize + 7]
        );
        let e = loc
            .read_version("parts.bin", 0, Some("\"other\""))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind, ErrorKind::Changed);
    }

    /// A name no other run uses (buckets and containers outlive a test).
    #[cfg(any(feature = "storage-gcs", feature = "storage-azure"))]
    fn run_name(what: &str) -> String {
        format!(
            "flwrs-{what}-{}",
            ulid::Ulid::generate().to_string().to_lowercase()
        )
    }

    /// Against fake-gcs-server at `FLWRS_TEST_GCS` (`http://127.0.0.1:4443`,
    /// started with `-scheme http`); skipped without it.
    #[cfg(feature = "storage-gcs")]
    #[tokio::test(flavor = "multi_thread")]
    async fn conformance_over_gcs() {
        let Ok(base) = std::env::var("FLWRS_TEST_GCS") else {
            eprintln!("FLWRS_TEST_GCS isn't set: skipped");
            return;
        };
        let base = base.trim_end_matches('/').to_string();
        let bucket = run_name("gcs");
        let made = reqwest::Client::new()
            .post(format!("{base}/storage/v1/b"))
            .header("content-type", "application/json")
            .body(serde_json::json!({"name": bucket}).to_string())
            .send()
            .await
            .unwrap();
        assert!(made.status().is_success(), "{:?}", made.text().await);
        let config: GcsConfig = serde_json::from_value(serde_json::json!({
            "bucket": bucket, "prefix": "in/x", "endpoint": base
        }))
        .unwrap();
        // The emulator's key: no signing, no OAuth.
        let secrets = Secrets {
            credentials: Some(
                serde_json::json!({
                    "private_key": "", "private_key_id": "", "client_email": "",
                    "disable_oauth": true, "gcs_base_url": base
                })
                .to_string(),
            ),
            ..Default::default()
        };
        let loc = open_gcs(&config, &secrets).unwrap();
        assert_eq!(loc.describe(), format!("gcs://{bucket}/in/x"));
        // fake-gcs-server takes XML-API writes only through signed URLs, so
        // objects go in through its JSON API and what's checked is reading.
        let upload = |key: &str, body: Vec<u8>| {
            let url =
                format!("{base}/upload/storage/v1/b/{bucket}/o?uploadType=media&name=in/x/{key}");
            async move {
                let r = reqwest::Client::new()
                    .post(url)
                    .body(body)
                    .send()
                    .await
                    .unwrap();
                assert!(r.status().is_success(), "{:?}", r.text().await);
            }
        };
        upload("a.csv", b"x,y\n1,2\n".to_vec()).await;
        upload("sub/b.csv", b"b".to_vec()).await;
        let big = vec![3u8; 3 << 20];
        upload("big.bin", big.clone()).await;
        let keys = |entries: Vec<Entry>| entries.into_iter().map(|e| e.key).collect::<Vec<_>>();
        let mut all = keys(loc.list("", true).await.unwrap());
        all.sort();
        assert_eq!(all, ["a.csv", "big.bin", "sub/b.csv"]);
        let top = keys(loc.list("", false).await.unwrap());
        assert!(!top.contains(&"sub/b.csv".to_string()), "{top:?}");
        assert_eq!(keys(loc.list("sub", false).await.unwrap()), ["sub/b.csv"]);
        let a = loc.stat("a.csv").await.unwrap().unwrap();
        assert_eq!(a.size, 8);
        assert!(a.modify_time.is_some() && a.etag.is_some());
        assert!(loc.stat("nope").await.unwrap().is_none());
        assert_eq!(
            super::super::conformance::text(&loc, "a.csv", 4).await,
            "1,2\n"
        );
        assert_eq!(
            loc.read("nope", 0).await.err().unwrap().kind,
            ErrorKind::NotFound
        );
        // A download that resumes.
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.part");
        std::fs::write(&dest, &big[..1000]).unwrap();
        let etag = loc.stat("big.bin").await.unwrap().unwrap().etag.unwrap();
        std::fs::write(dir.path().join("big.part.version"), &etag).unwrap();
        drop(
            super::super::transfer::download(&loc, "big.bin", &dest)
                .await
                .unwrap(),
        );
        assert_eq!(std::fs::read(&dest).unwrap(), big);
        let e = loc
            .read_version("big.bin", 0, Some("\"other\""))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind, ErrorKind::Changed);
        // A missing bucket.
        let mut missing = config.clone();
        missing.bucket = run_name("missing");
        assert!(
            open_gcs(&missing, &secrets)
                .unwrap()
                .list("", true)
                .await
                .is_err()
        );
    }

    /// Azurite's well-known development account.
    #[cfg(feature = "storage-azure")]
    const AZURITE_ACCOUNT: &str = "devstoreaccount1";
    #[cfg(feature = "storage-azure")]
    const AZURITE_KEY: &str =
        "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";

    /// A container, made with a Shared Key request (`object_store` can't).
    #[cfg(feature = "storage-azure")]
    async fn azurite_container(endpoint: &str, name: &str) {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD;
        let date = jiff::Timestamp::now()
            .strftime("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let version = "2021-08-06";
        // VERB, eleven empty standard headers, ours, the resource.
        let to_sign = format!(
            "PUT{}\nx-ms-date:{date}\nx-ms-version:{version}\n/{AZURITE_ACCOUNT}/{AZURITE_ACCOUNT}/{name}\nrestype:container",
            "\n".repeat(11)
        );
        let key = aws_lc_rs::hmac::Key::new(
            aws_lc_rs::hmac::HMAC_SHA256,
            &b64.decode(AZURITE_KEY).unwrap(),
        );
        let signature = b64.encode(aws_lc_rs::hmac::sign(&key, to_sign.as_bytes()).as_ref());
        let made = reqwest::Client::new()
            .put(format!("{endpoint}/{name}?restype=container"))
            .header("x-ms-date", date)
            .header("x-ms-version", version)
            .header("content-length", "0")
            .header(
                "authorization",
                format!("SharedKey {AZURITE_ACCOUNT}:{signature}"),
            )
            .send()
            .await
            .unwrap();
        assert!(made.status().is_success(), "{:?}", made.text().await);
    }

    /// Against Azurite's blob service at `FLWRS_TEST_AZURITE`
    /// (`http://127.0.0.1:10000/devstoreaccount1`); skipped without it.
    #[cfg(feature = "storage-azure")]
    #[tokio::test(flavor = "multi_thread")]
    async fn conformance_over_azure() {
        let Ok(endpoint) = std::env::var("FLWRS_TEST_AZURITE") else {
            eprintln!("FLWRS_TEST_AZURITE isn't set: skipped");
            return;
        };
        let endpoint = endpoint.trim_end_matches('/').to_string();
        let container = run_name("az");
        azurite_container(&endpoint, &container).await;
        let config: AzureConfig = serde_json::from_value(serde_json::json!({
            "account": AZURITE_ACCOUNT, "container": container, "prefix": "in/x",
            "auth": "key", "endpoint": endpoint
        }))
        .unwrap();
        let secrets = Secrets {
            secret: Some(AZURITE_KEY.into()),
            ..Default::default()
        };
        let loc = open_azure(&config, &secrets).unwrap();
        assert_eq!(
            loc.describe(),
            format!("azure://{AZURITE_ACCOUNT}/{container}/in/x")
        );
        super::super::conformance::run(&loc).await;
        let dir = tempfile::tempdir().unwrap();
        remote_checks(&loc, dir.path()).await;
        // Wrong key: refused, not retried.
        let bad = open_azure(
            &config,
            &Secrets {
                secret: Some(base64_of(b"not the key")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            bad.list("", true).await.unwrap_err().kind,
            ErrorKind::Refused
        );
        // The secret is needed.
        assert!(open_azure(&config, &Secrets::default()).is_err());
    }

    #[cfg(feature = "storage-azure")]
    fn base64_of(b: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(b)
    }

    /// The in-memory store's parts API, failing one `put_part` call.
    #[derive(Debug)]
    struct Flaky {
        inner: Arc<object_store::memory::InMemory>,
        fail_at: parking_lot::Mutex<Option<usize>>,
        calls: parking_lot::Mutex<Vec<usize>>,
    }

    #[async_trait]
    impl MultipartStore for Flaky {
        async fn create_multipart(&self, path: &ObjectPath) -> object_store::Result<String> {
            self.inner.create_multipart(path).await
        }
        async fn put_part(
            &self,
            path: &ObjectPath,
            id: &String,
            index: usize,
            data: PutPayload,
        ) -> object_store::Result<PartId> {
            self.calls.lock().push(index);
            if *self.fail_at.lock() == Some(index) {
                *self.fail_at.lock() = None;
                return Err(object_store::Error::Generic {
                    store: "flaky",
                    source: "the connection dropped".into(),
                });
            }
            self.inner.put_part(path, id, index, data).await
        }
        async fn complete_multipart(
            &self,
            path: &ObjectPath,
            id: &String,
            parts: Vec<PartId>,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.complete_multipart(path, id, parts).await
        }
        async fn abort_multipart(
            &self,
            path: &ObjectPath,
            id: &String,
        ) -> object_store::Result<()> {
            self.inner.abort_multipart(path, id).await
        }
    }

    #[tokio::test]
    async fn uploads_resume_after_the_last_part_done() {
        let memory = Arc::new(object_store::memory::InMemory::new());
        let flaky = Arc::new(Flaky {
            inner: memory.clone(),
            fail_at: parking_lot::Mutex::new(Some(1)),
            calls: Default::default(),
        });
        let loc = ObjectLocation::new(memory.clone(), "p", "s3://mem/b/p".into(), true)
            .with_multipart(flaky.clone());
        assert!(loc.capabilities().resumable_uploads);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("batch.out");
        let state = dir.path().join("batch.upload");
        let data: Vec<u8> = (0..PART_BYTES * 2 + 5).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file, &data).unwrap();
        let e = loc
            .put_file_resumable("big.bin", &file, IfExists::Unique, &state)
            .await
            .unwrap_err();
        assert!(e.retryable(), "{e}");
        assert!(file.exists() && state.exists());
        assert!(loc.stat("big.bin").await.unwrap().is_none());
        // Again (as after a restart): part 0 isn't sent twice.
        let written = loc
            .put_file_resumable("big.bin", &file, IfExists::Unique, &state)
            .await
            .unwrap();
        assert_eq!(written, Written::At("big.bin".into()));
        assert_eq!(*flaky.calls.lock(), [0, 1, 1, 2]);
        assert!(!file.exists() && !state.exists());
        let mut got = vec![];
        tokio::io::AsyncReadExt::read_to_end(&mut loc.read("big.bin", 0).await.unwrap(), &mut got)
            .await
            .unwrap();
        assert!(got == data);
        // A changed file starts a new upload (under a new name: unique).
        std::fs::write(&file, &data[..MULTIPART_BYTES as usize + 1]).unwrap();
        *flaky.fail_at.lock() = Some(1);
        loc.put_file_resumable("big.bin", &file, IfExists::Unique, &state)
            .await
            .unwrap_err();
        std::fs::write(&file, &data[..MULTIPART_BYTES as usize + 2]).unwrap();
        flaky.calls.lock().clear();
        let written = loc
            .put_file_resumable("big.bin", &file, IfExists::Unique, &state)
            .await
            .unwrap();
        assert_eq!(written, Written::At("big-1.bin".into()));
        assert_eq!(*flaky.calls.lock(), [0, 1, 2]);
    }

    /// A location recording where reads start.
    struct Recording {
        inner: ObjectLocation,
        offsets: parking_lot::Mutex<Vec<u64>>,
    }

    #[async_trait]
    impl Location for Recording {
        fn describe(&self) -> String {
            self.inner.describe()
        }
        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }
        fn reservation(&self, p: &str) -> Option<Reservation> {
            self.inner.reservation(p)
        }
        async fn list(&self, p: &str, r: bool) -> Result<Vec<Entry>> {
            self.inner.list(p, r).await
        }
        async fn stat(&self, k: &str) -> Result<Option<Entry>> {
            self.inner.stat(k).await
        }
        async fn read(&self, k: &str, o: u64) -> Result<Box<dyn AsyncRead + Send + Unpin>> {
            self.read_version(k, o, None).await
        }
        async fn read_version(
            &self,
            k: &str,
            o: u64,
            t: Option<&str>,
        ) -> Result<Box<dyn AsyncRead + Send + Unpin>> {
            self.offsets.lock().push(o);
            self.inner.read_version(k, o, t).await
        }
        fn local_path(&self, _: &str) -> Option<std::path::PathBuf> {
            None
        }
        async fn put(&self, k: &str, d: Vec<u8>, i: IfExists) -> Result<Written> {
            self.inner.put(k, d, i).await
        }
        async fn put_file(&self, k: &str, f: &Path, i: IfExists) -> Result<Written> {
            self.inner.put_file(k, f, i).await
        }
        async fn appender(&self, k: &str) -> Result<Box<dyn Appender>> {
            self.inner.appender(k).await
        }
        async fn delete(&self, k: &str) -> Result<()> {
            self.inner.delete(k).await
        }
        async fn rename(&self, f: &str, t: &str, i: IfExists) -> Result<Written> {
            self.inner.rename(f, t, i).await
        }
    }

    #[tokio::test]
    async fn downloads_resume_while_the_object_is_the_same() {
        use super::super::transfer::{discard, download};
        use std::io::Read;
        let loc = Recording {
            inner: memory(),
            offsets: Default::default(),
        };
        loc.put("a.bin", b"0123456789".to_vec(), IfExists::Overwrite)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a.part");
        let mut text = String::new();
        download(&loc, "a.bin", &dest)
            .await
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "0123456789");
        // Cut short (an interrupted copy): the rest is read from byte 4.
        std::fs::write(&dest, "0123").unwrap();
        let mut text = String::new();
        download(&loc, "a.bin", &dest)
            .await
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "0123456789");
        // The object replaced: read again from the start.
        std::fs::write(&dest, "0123").unwrap();
        loc.put("a.bin", b"abcdefghijkl".to_vec(), IfExists::Overwrite)
            .await
            .unwrap();
        let mut text = String::new();
        download(&loc, "a.bin", &dest)
            .await
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "abcdefghijkl");
        assert_eq!(*loc.offsets.lock(), [0, 4, 0]);
        // A version check that fails is a change.
        let etag = loc.stat("a.bin").await.unwrap().unwrap().etag.unwrap();
        loc.put("a.bin", b"x".to_vec(), IfExists::Overwrite)
            .await
            .unwrap();
        let e = loc
            .read_version("a.bin", 0, Some(&etag))
            .await
            .err()
            .unwrap();
        assert_eq!(e.kind, ErrorKind::Changed);
        discard(&dest);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn presets_and_urls() {
        let c = |j: serde_json::Value| -> S3Config { serde_json::from_value(j).unwrap() };
        let aws = c(serde_json::json!({"bucket": "b", "prefix": "/p/"}));
        assert_eq!(aws.endpoint().unwrap(), None);
        assert_eq!(aws.url("x"), "s3://s3.amazonaws.com/b/p/x");
        let r2 = c(serde_json::json!({"bucket": "b", "provider": "r2", "account_id": "acc"}));
        assert_eq!(
            r2.endpoint().unwrap().unwrap(),
            "https://acc.r2.cloudflarestorage.com"
        );
        assert_eq!(r2.region(), "auto");
        assert!(r2.conditional());
        let b2 = c(serde_json::json!({"bucket": "b", "provider": "b2", "region": "us-west-004"}));
        assert_eq!(b2.url(""), "s3://s3.us-west-004.backblazeb2.com/b");
        assert!(!b2.conditional() && !b2.path_style());
        let minio = c(
            serde_json::json!({"bucket": "b", "provider": "minio", "endpoint": "http://127.0.0.1:9000/"}),
        );
        assert_eq!(minio.url(""), "s3://127.0.0.1:9000/b");
        assert!(minio.path_style());
        let mut problems = vec![];
        c(serde_json::json!({"bucket": "a/b", "provider": "custom", "prefix": "../x", "endpoint": "ftp://h"})).check(&mut problems);
        assert_eq!(problems.len(), 3, "{problems:?}");
        let az: AzureConfig = serde_json::from_value(serde_json::json!({"account": "acct", "container": "c", "prefix": "in", "auth": "client_secret"})).unwrap();
        let mut problems = vec![];
        az.check(&mut problems);
        assert_eq!(problems.len(), 1);
        assert_eq!(az.url("x"), "azure://acct/c/in/x");
        assert_eq!(
            status_of("Server returned non-2xx status code: 403 Forbidden: no"),
            Some(403)
        );
    }
}
