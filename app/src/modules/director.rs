//! The director: runs scene workflows. Other services talk to it through
//! [`DirectorHandle`].

pub(crate) mod catch;
pub(crate) mod config;
mod engine;
pub(crate) mod handle;
pub(crate) mod inject;
mod keyed;
pub(crate) mod partition;
pub(crate) mod preflight;
pub(crate) mod queue;
pub(crate) mod running;
mod service;
pub(crate) mod tunnel;
pub(crate) mod tunnel_log;
#[cfg(feature = "cluster")]
pub(crate) mod tunnel_remote;
// The tests run real plugin processes through shell scripts.
#[cfg(all(test, unix))]
mod tests;

pub(crate) use handle::DirectorHandle;
use std::sync::OnceLock;

static DIRECTOR: OnceLock<(DirectorHandle, service::Service)> = OnceLock::new();

/// Creates the director and its command channel. Called once at start-up,
/// before the services that send it commands.
/// The director's handle. Fails if node queues' stores can't be set up
/// from the config (`[director] queue_store`, `[stores]`).
pub(crate) fn init() -> Result<&'static DirectorHandle, String> {
    let config = config::DirectorConfig::read();
    // Cluster mode: only stores every instance shares.
    let build = if crate::modules::cluster::enabled() {
        queue::QueueStores::shared_only
    } else {
        queue::QueueStores::new
    };
    let stores = build(
        flwrs_core::store::stores(),
        &queue::store::QueueStoreSettings {
            picks: config.store_picks(),
            spool_dir: config.spool_dir.clone(),
            min_free_bytes: config.spill_min_free_bytes,
            postgres_schema: config.queue_schema.clone(),
            postgres_tables: config.queue_tables,
            ledger: queue::ledger::Ledger::of_server(),
        },
    )?;
    // Tunnel logs: `[director] tunnel_store`, else the spill queues' store.
    let tunnel_logs = tunnel_log::TunnelLogs::new(
        flwrs_core::store::stores(),
        &tunnel_log::TunnelLogSettings {
            default_store: config
                .tunnel_store
                .clone()
                .unwrap_or_else(|| config.database_store().to_string()),
            spool_dir: config.spool_dir.clone(),
            schema: config.tunnel_schema.clone(),
        },
        crate::modules::cluster::enabled(),
    )?;
    // Plugins' state kept on the server: in `[plugins] state_store`, else
    // the spill queues' store.
    crate::modules::plugin_state::init(
        flwrs_core::store::stores(),
        &crate::modules::plugin::config::PluginsConfig::read(),
        config.database_store(),
        crate::modules::cluster::enabled(),
    )?;
    let (handle, _) = DIRECTOR.get_or_init(|| {
        let (handle, commands) = DirectorHandle::channel();
        (handle, service::Service::new(commands, stores, tunnel_logs))
    });
    Ok(handle)
}

/// The director as a registry service. Panics if [`init`] hasn't run.
/// The handle, once [`init`] has run.
pub(crate) fn handle() -> &'static DirectorHandle {
    &DIRECTOR
        .get()
        .expect("director is initialised at start-up")
        .0
}

pub(crate) fn service() -> &'static dyn flwrs_core::registry::Service {
    &DIRECTOR
        .get()
        .expect("director is initialised at start-up")
        .1
}
