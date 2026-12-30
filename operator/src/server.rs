//! A cluster's API, for the resources kept on it.

use crate::cluster::namespaced;
use crate::crd::FlwrsCluster;
use crate::objects;
use k8s_openapi::api::core::v1::Secret;
use kube::{Api, Client, ResourceExt};
use reqwest::{Method, RequestBuilder};
use serde_json::Value;
use std::time::Duration;

/// A cluster's API as pods reach it.
pub const SERVER_URL: &str = "http://{name}.{namespace}.svc:8080";

/// Why the server didn't do what it was asked.
#[derive(thiserror::Error, Debug)]
pub enum Failure {
    #[error("the server doesn't answer: {0}")]
    Unreachable(String),
    #[error("{message}")]
    Refused { status: u16, message: String },
}

/// Why there's no server to talk to: a condition's reason and message.
pub type NoServer = (&'static str, String);

/// How the clusters' servers are reached.
pub struct Servers {
    client: Client,
    http: reqwest::Client,
    url: String,
}

impl Servers {
    pub fn new(client: Client, url: String) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            // Configurators may run in a request.
            .timeout(Duration::from_secs(120))
            .no_proxy()
            .build()
            .expect("an HTTP client");
        Self { client, http, url }
    }

    /// The server of the cluster `name` in `resource`'s namespace.
    pub async fn of(
        &self,
        resource: &impl ResourceExt,
        name: &str,
    ) -> Result<Result<Server, NoServer>, kube::Error> {
        let namespace = resource.namespace().unwrap_or_default();
        let clusters: Api<FlwrsCluster> = namespaced(resource, &self.client);
        let Some(cluster) = clusters.get_opt(name).await? else {
            return Ok(Err((
                "ClusterNotFound",
                format!("there's no FlwrsCluster {name} in the namespace {namespace}"),
            )));
        };
        let secrets: Api<Secret> = namespaced(resource, &self.client);
        let keys = secrets.get_opt(&objects::keys_name(&cluster)).await?;
        let mut keys = keys.and_then(|s| s.data).unwrap_or_default();
        let mut text = |name: &str| String::from_utf8(keys.remove(name)?.0).ok();
        let (Some(key), Some(admin_token)) = (text("secret-key"), text("admin-token")) else {
            return Ok(Err((
                "ClusterUnavailable",
                format!("the FlwrsCluster {name} isn't set up yet"),
            )));
        };
        let url = self
            .url
            .replace("{name}", name)
            .replace("{namespace}", &namespace);
        let base = match reqwest::Url::parse(&url) {
            Ok(base) if !base.cannot_be_a_base() => base,
            _ => {
                return Ok(Err((
                    "ClusterUnavailable",
                    format!("{url:?} is no server URL"),
                )));
            }
        };
        Ok(Ok(Server {
            http: self.http.clone(),
            base,
            key,
            admin_token,
        }))
    }
}

/// The API of one cluster.
pub struct Server {
    pub http: reqwest::Client,
    pub base: reqwest::Url,
    pub key: String,
    pub admin_token: String,
}

impl Server {
    /// Calls `/api/<path>`; the answer's JSON.
    pub async fn call(
        &self,
        method: Method,
        path: &[&str],
        fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
    ) -> Result<Value, Failure> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("checked: a base URL")
            .pop_if_empty()
            .push("api")
            .extend(path);
        let request = self.http.request(method, url).bearer_auth(&self.key);
        let unreachable = |e: reqwest::Error| {
            let e = e.without_url();
            let cause = std::error::Error::source(&e).map(|c| format!(": {c}"));
            Failure::Unreachable(format!("{e}{}", cause.unwrap_or_default()))
        };
        let response = fill(request).send().await.map_err(unreachable)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(unreachable)?;
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(answer);
        }
        let error = answer["error"].as_str().unwrap_or("no reason given");
        let details = texts(&answer["details"]);
        // Instances starting or stopping, and proxies.
        if matches!(status.as_u16(), 502..=504) {
            return Err(Failure::Unreachable(format!("{status}: {error}")));
        }
        Err(Failure::Refused {
            status: status.as_u16(),
            message: match details.is_empty() {
                true => format!("{error} ({status})"),
                false => format!("{error}: {}", details.join("; ")),
            },
        })
    }
}

/// The texts of a JSON list.
pub fn texts(list: &Value) -> Vec<String> {
    let items = list.as_array().into_iter().flatten();
    items.filter_map(|v| v.as_str().map(String::from)).collect()
}
