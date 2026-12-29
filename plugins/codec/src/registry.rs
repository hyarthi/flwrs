//! A schema registry with the Confluent REST API (Confluent Schema Registry,
//! Redpanda, Karapace, Apicurio's `ccompat` API), feature `registry`: schemas
//! by id (cached), a subject's version, and the id of the schema a node
//! writes (looked up, or registered with `auto_register`).
//!
//! Requests run on a thread of their own with its own runtime, so the
//! codec's synchronous calls (`process_event`, the configurator) can wait
//! for them on any runtime. Failures to reach the registry, its 5xx and 429
//! answers are retryable; its other refusals aren't.

use crate::formats::Failure;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

/// The `registry` settings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryOptions {
    /// The registry's base URL, e.g. `https://registry:8081` or
    /// `http://apicurio:8080/apis/ccompat/v7`.
    pub url: String,
    /// The subject a node writes under (and whose schema types the node
    /// when it declares none), e.g. `orders-value`.
    pub subject: Option<String>,
    /// The subject's version used without a schema of the node's own:
    /// `latest` (default) or a number.
    pub version: Option<SubjectVersion>,
    /// Encoding: register the node's schema under the subject when it isn't.
    #[serde(default)]
    pub auto_register: bool,
    #[serde(default)]
    pub auth: RegistryAuth,
    /// Basic authentication's user name (the password is `registry_secret`).
    pub username: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    10_000
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum SubjectVersion {
    Number(u32),
    Text(String),
}

impl RegistryOptions {
    /// The version's path segment.
    pub fn version_segment(&self) -> Result<String, String> {
        match &self.version {
            None => Ok("latest".into()),
            Some(SubjectVersion::Number(n)) => Ok(n.to_string()),
            Some(SubjectVersion::Text(t)) if t == "latest" => Ok("latest".into()),
            Some(SubjectVersion::Text(t)) => {
                Err(format!("registry.version: {t:?} (`latest` or a number)"))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistryAuth {
    #[default]
    None,
    /// `username` and the secret as its password.
    Basic,
    /// The secret as a bearer token.
    Bearer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaType {
    Avro,
    Protobuf,
    Json,
}

impl SchemaType {
    pub fn name(self) -> &'static str {
        match self {
            SchemaType::Avro => "AVRO",
            SchemaType::Protobuf => "PROTOBUF",
            SchemaType::Json => "JSON",
        }
    }
}

/// A schema from the registry, with every schema it references (by the
/// name it imports them as), references of references included.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub id: u32,
    pub text: String,
    pub schema_type: SchemaType,
    pub references: Vec<(String, String)>,
}

#[cfg(feature = "registry")]
mod imp {
    use super::*;
    use parking_lot::Mutex;
    use reqwest::{Method, StatusCode, Url};
    use serde_json::{Value as Json, json};
    use std::collections::HashMap;
    use std::sync::mpsc;
    use std::time::Duration;

    /// The most a registry answer may be.
    const MAX_RESPONSE_BYTES: usize = 16 << 20;
    /// The most schemas one schema may reference, transitively.
    const MAX_REFERENCES: usize = 256;

    struct Request {
        method: Method,
        path: Vec<String>,
        body: Option<Json>,
        reply: mpsc::Sender<Result<(StatusCode, Json), Failure>>,
    }

    pub struct Registry {
        options: RegistryOptions,
        requests: Mutex<mpsc::Sender<Request>>,
        by_id: Mutex<HashMap<u32, Arc<Fetched>>>,
    }

    impl std::fmt::Debug for Registry {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Registry({})", self.options.url)
        }
    }

    impl Registry {
        /// A client for the settings; `secret`: the password or token,
        /// `ca`: a PEM file of the registry's CA(s) (default: the bundled
        /// Mozilla roots).
        pub fn new(
            options: &RegistryOptions,
            secret: Option<String>,
            ca: Option<PathBuf>,
        ) -> Result<Registry, String> {
            let base = Url::parse(&options.url).map_err(|e| format!("registry.url: {e}"))?;
            if !matches!(base.scheme(), "http" | "https") || base.cannot_be_a_base() {
                return Err(format!(
                    "registry.url: {:?} isn't an http(s) URL",
                    options.url
                ));
            }
            options.version_segment()?;
            match (options.auth, &secret, &options.username) {
                (RegistryAuth::None, _, _) => {}
                (_, None, _) => {
                    return Err("registry_secret: the registry's auth needs it".into());
                }
                (RegistryAuth::Basic, _, None) => {
                    return Err("registry.username: basic auth needs it".into());
                }
                _ => {}
            }
            let client = client(
                ca.as_deref(),
                Duration::from_millis(options.timeout_ms.max(1)),
            )?;
            let (tx, rx) = mpsc::channel::<Request>();
            let auth = (options.auth, options.username.clone(), secret);
            std::thread::Builder::new()
                .name("schema-registry".into())
                .spawn(move || serve(client, base, auth, rx))
                .map_err(|e| format!("the registry's thread: {e}"))?;
            Ok(Registry {
                options: options.clone(),
                requests: Mutex::new(tx),
                by_id: Mutex::new(HashMap::new()),
            })
        }

        pub fn subject(&self) -> Option<&str> {
            self.options.subject.as_deref()
        }

        fn call(
            &self,
            method: Method,
            path: &[&str],
            body: Option<Json>,
        ) -> Result<(StatusCode, Json), Failure> {
            flwrs_plugin::plugin::trace::client("schema registry")
                .run_sync(|| self.ask(method, path, body))
        }

        fn ask(
            &self,
            method: Method,
            path: &[&str],
            body: Option<Json>,
        ) -> Result<(StatusCode, Json), Failure> {
            let (reply, answer) = mpsc::channel();
            let request = Request {
                method,
                path: path.iter().map(|s| s.to_string()).collect(),
                body,
                reply,
            };
            self.requests
                .lock()
                .send(request)
                .map_err(|_| Failure::retryable("the registry's thread has stopped"))?;
            let timeout = Duration::from_millis(self.options.timeout_ms.max(1) + 1000);
            wait(|| answer.recv_timeout(timeout))
                .map_err(|_| Failure::retryable("the registry didn't answer in time"))?
        }

        /// A schema by its id (cached for the node's life: ids never change).
        pub fn by_id(&self, id: u32) -> Result<Arc<Fetched>, Failure> {
            if let Some(f) = self.by_id.lock().get(&id) {
                return Ok(f.clone());
            }
            let answer = expect_ok(
                self.call(Method::GET, &["schemas", "ids", &id.to_string()], None)?,
                || format!("registry schema {id}"),
            )?;
            let fetched = Arc::new(self.fetched(id, &answer)?);
            let mut cache = self.by_id.lock();
            if cache.len() >= 1000 {
                cache.clear();
            }
            cache.insert(id, fetched.clone());
            Ok(fetched)
        }

        /// The subject's version (`registry.version`).
        pub fn subject_version(&self) -> Result<Arc<Fetched>, Failure> {
            let subject = self
                .subject()
                .ok_or("registry.subject: needed to take the schema from the registry")?;
            let version = self.options.version_segment()?;
            self.version(subject, &version)
        }

        fn version(&self, subject: &str, version: &str) -> Result<Arc<Fetched>, Failure> {
            let answer = expect_ok(
                self.call(
                    Method::GET,
                    &["subjects", subject, "versions", version],
                    None,
                )?,
                || format!("registry subject {subject:?} version {version}"),
            )?;
            let id = id_of(&answer)?;
            Ok(Arc::new(self.fetched(id, &answer)?))
        }

        fn fetched(&self, id: u32, answer: &Json) -> Result<Fetched, Failure> {
            let text = answer["schema"]
                .as_str()
                .ok_or_else(|| format!("registry schema {id}: no schema in the answer"))?
                .to_string();
            let schema_type = match answer["schemaType"].as_str() {
                None | Some("AVRO") => SchemaType::Avro,
                Some("PROTOBUF") => SchemaType::Protobuf,
                Some("JSON") => SchemaType::Json,
                Some(other) => {
                    return Err(
                        format!("registry schema {id}: an unknown schema type {other}").into(),
                    );
                }
            };
            let mut references = vec![];
            self.references(answer, &mut references, 0)?;
            Ok(Fetched {
                id,
                text,
                schema_type,
                references,
            })
        }

        /// The schemas `answer` references, theirs first.
        fn references(
            &self,
            answer: &Json,
            out: &mut Vec<(String, String)>,
            depth: usize,
        ) -> Result<(), Failure> {
            let Some(list) = answer["references"].as_array() else {
                return Ok(());
            };
            for reference in list {
                let (Some(name), Some(subject), Some(version)) = (
                    reference["name"].as_str(),
                    reference["subject"].as_str(),
                    reference["version"].as_i64(),
                ) else {
                    return Err(
                        "the registry answered a reference without name, subject or version".into(),
                    );
                };
                if out.iter().any(|(n, _)| n == name) {
                    continue;
                }
                if depth > 32 || out.len() >= MAX_REFERENCES {
                    return Err("a schema with too many references".into());
                }
                let referenced = expect_ok(
                    self.call(
                        Method::GET,
                        &["subjects", subject, "versions", &version.to_string()],
                        None,
                    )?,
                    || format!("the referenced schema {name} ({subject} version {version})"),
                )?;
                self.references(&referenced, out, depth + 1)?;
                let text = referenced["schema"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                out.push((name.to_string(), text));
            }
            Ok(())
        }

        /// The id of `text` under the subject: looked up, or registered
        /// with `auto_register`.
        pub fn writer_id(&self, text: &str, schema_type: SchemaType) -> Result<u32, Failure> {
            let subject = self
                .subject()
                .ok_or("registry.subject: needed to write through the registry")?;
            let mut body = json!({"schema": text});
            if schema_type != SchemaType::Avro {
                body["schemaType"] = json!(schema_type.name());
            }
            let (status, answer) =
                self.call(Method::POST, &["subjects", subject], Some(body.clone()))?;
            if status.is_success() {
                return id_of(&answer);
            }
            if status != StatusCode::NOT_FOUND {
                return Err(refusal(status, &answer, || {
                    format!("looking up the schema under {subject:?}")
                }));
            }
            if !self.options.auto_register {
                return Err(format!(
                    "the node's schema isn't registered under {subject:?} (register it, or turn on registry.auto_register)"
                )
                .into());
            }
            let answer = expect_ok(
                self.call(Method::POST, &["subjects", subject, "versions"], Some(body))?,
                || format!("registering the schema under {subject:?}"),
            )?;
            id_of(&answer)
        }
    }

    fn id_of(answer: &Json) -> Result<u32, Failure> {
        answer["id"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "the registry answered without a schema id".into())
    }

    fn refusal(status: StatusCode, answer: &Json, what: impl Fn() -> String) -> Failure {
        let message = answer["message"]
            .as_str()
            .map_or_else(String::new, |m| format!(": {m}"));
        let text = format!("{}: the registry answered {status}{message}", what());
        if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            Failure::retryable(text)
        } else {
            Failure::from(text)
        }
    }

    fn expect_ok(
        (status, answer): (StatusCode, Json),
        what: impl Fn() -> String,
    ) -> Result<Json, Failure> {
        if status.is_success() {
            Ok(answer)
        } else {
            Err(refusal(status, &answer, what))
        }
    }

    /// Waits for a blocking call: in place on a multi-threaded runtime
    /// (its other tasks move to other threads), else it blocks.
    fn wait<T>(f: impl FnOnce() -> T) -> T {
        match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
            _ => f(),
        }
    }

    /// The registry's thread: one request at a time, until the client goes.
    fn serve(
        client: reqwest::Client,
        base: Url,
        (auth, username, secret): (RegistryAuth, Option<String>, Option<String>),
        requests: mpsc::Receiver<Request>,
    ) {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                for request in requests {
                    let _ = request.reply.send(Err(Failure::retryable(format!(
                        "the registry's runtime: {e}"
                    ))));
                }
                return;
            }
        };
        for request in requests {
            let mut url = base.clone();
            if let Ok(mut segments) = url.path_segments_mut() {
                segments.pop_if_empty().extend(&request.path);
            }
            let mut builder = client.request(request.method, url).header(
                "Accept",
                "application/vnd.schemaregistry.v1+json, application/json",
            );
            builder = match auth {
                RegistryAuth::None => builder,
                RegistryAuth::Basic => {
                    builder.basic_auth(username.clone().unwrap_or_default(), secret.clone())
                }
                RegistryAuth::Bearer => builder.bearer_auth(secret.clone().unwrap_or_default()),
            };
            if let Some(body) = &request.body {
                builder = builder
                    .header("Content-Type", "application/vnd.schemaregistry.v1+json")
                    .body(body.to_string());
            }
            let result = runtime.block_on(async {
                let response = builder
                    .send()
                    .await
                    .map_err(|e| Failure::retryable(format!("the registry: {e}")))?;
                let status = response.status();
                let mut body = vec![];
                let mut response = response;
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|e| Failure::retryable(format!("the registry: {e}")))?
                {
                    body.extend_from_slice(&chunk);
                    if body.len() > MAX_RESPONSE_BYTES {
                        return Err(Failure::from("the registry's answer is too large"));
                    }
                }
                let json = serde_json::from_slice(&body).unwrap_or(Json::Null);
                if status.is_success() && json.is_null() {
                    return Err(Failure::from(format!(
                        "the registry answered {status} without JSON"
                    )));
                }
                Ok((status, json))
            });
            let _ = request.reply.send(result);
        }
    }

    /// rustls (aws-lc-rs), the CA file or the bundled Mozilla roots; no redirects.
    fn client(ca: Option<&std::path::Path>, timeout: Duration) -> Result<reqwest::Client, String> {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        match ca {
            Some(path) => {
                let shown = path.display();
                for cert in CertificateDer::pem_file_iter(path)
                    .map_err(|e| format!("registry_ca {shown}: {e}"))?
                {
                    roots
                        .add(cert.map_err(|e| format!("registry_ca {shown}: {e}"))?)
                        .map_err(|e| format!("registry_ca {shown}: {e}"))?;
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        reqwest::Client::builder()
            .tls_backend_preconfigured(config)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|e| e.to_string())
    }
}

#[cfg(feature = "registry")]
pub use imp::Registry;

/// Without the `registry` feature: refuses to be made.
#[cfg(not(feature = "registry"))]
#[derive(Debug)]
pub struct Registry;

#[cfg(not(feature = "registry"))]
#[cfg_attr(
    not(any(feature = "avro", feature = "protobuf")),
    allow(dead_code, reason = "used by the Avro and Protobuf codecs")
)]
impl Registry {
    pub fn new(
        _: &RegistryOptions,
        _: Option<String>,
        _: Option<PathBuf>,
    ) -> Result<Registry, String> {
        Err("this build has no schema registry support".into())
    }
    pub fn subject(&self) -> Option<&str> {
        unreachable!("never made")
    }
    pub fn by_id(&self, _: u32) -> Result<Arc<Fetched>, Failure> {
        unreachable!("never made")
    }
    pub fn subject_version(&self) -> Result<Arc<Fetched>, Failure> {
        unreachable!("never made")
    }
    pub fn writer_id(&self, _: &str, _: SchemaType) -> Result<u32, Failure> {
        unreachable!("never made")
    }
}
