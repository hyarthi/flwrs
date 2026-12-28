//! The hub: the TCP endpoint plugins connect to (handshake, per-connection
//! reader and writer). The director runs it (so it outlives every scene) and
//! uses it through [`Hub::expect`] and [`NodeLink`].

pub(crate) mod config;
mod credit;
pub(crate) mod event_log;
mod link_stats;
pub(crate) mod live;
mod pending;
mod service;
pub(crate) mod slots;
#[cfg(test)]
mod tests;
#[cfg(feature = "remote")]
mod tls;
#[cfg(all(test, feature = "remote"))]
mod tls_tests;
pub(crate) mod wire;

pub(crate) use config::HubConfig;
#[cfg(test)]
pub(crate) use link_stats::{ConnectionStats, HeartbeatStats};
pub(crate) use link_stats::{HubConnections, LinkReport};
pub(crate) use service::{
    ExpectedNode, Flow, Hub, HubError, HubEvent, LinkSender, NodeAuth, NodeLink, Routed,
};
// Cluster mode's redirector and proxy.
#[cfg(feature = "cluster")]
pub(crate) use service::{
    BoxedReader, BoxedWriter, ClientCert, Located, Proxy, Redirect, Redirector, Transport,
    credentials_match_auth,
};
use std::sync::OnceLock;

static HUB: OnceLock<Hub> = OnceLock::new();

/// Binds the hub listener from the `[hub]` config. Called once at start-up,
/// so the actual port is known before plugins are launched.
pub(crate) async fn init() -> std::io::Result<&'static Hub> {
    if let Some(hub) = HUB.get() {
        return Ok(hub);
    }
    let hub = Hub::bind(HubConfig::read()).await?;
    Ok(HUB.get_or_init(|| hub))
}

/// `[hub] credit_window` and `credit_bytes`: what a producer gets when
/// neither its node nor its plugin says (the defaults before [`init`]).
pub(crate) fn flow_defaults() -> (u32, u64) {
    let config = HUB.get().map(|h| h.config().clone()).unwrap_or_default();
    (config.credit_window, config.credit_bytes)
}

/// `[hub] max_event_bytes` (`None` before [`init`]).
pub(crate) fn max_event_bytes() -> Option<usize> {
    HUB.get().map(|h| h.config().max_event_bytes)
}

/// The hub bound at start-up. Panics if [`init`] hasn't run.
pub(crate) fn get() -> &'static Hub {
    HUB.get().expect("hub is initialised at start-up")
}
