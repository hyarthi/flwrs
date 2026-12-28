use super::config::DirectorConfig;
use super::engine::Engine;
use super::handle::DirectorCommand;
use super::queue::{Budget, QueueStores, SpillShared};
use super::running::Context;
use super::tunnel_log::TunnelLogs;
use crate::modules::supervisor::server_log_level;
use async_trait::async_trait;
use flwrs_core::registry;
use flwrs_core::registry::RegistryError;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// The director as a registry service: runs the [`Engine`] with the hub and
/// the scene service from start-up.
pub(crate) struct Service {
    commands: Mutex<Option<mpsc::Receiver<DirectorCommand>>>,
    /// The node queues' stores.
    stores: QueueStores,
    /// The tunnel logs' stores.
    tunnel_logs: TunnelLogs,
}

impl Service {
    pub(crate) fn new(
        commands: mpsc::Receiver<DirectorCommand>,
        stores: QueueStores,
        tunnel_logs: TunnelLogs,
    ) -> Self {
        Self {
            commands: Mutex::new(Some(commands)),
            stores,
            tunnel_logs,
        }
    }
}

#[async_trait]
impl registry::Service for Service {
    fn id(&self) -> String {
        "director".to_string()
    }

    async fn start(&self, shutdown_token: CancellationToken) -> Result<(), RegistryError> {
        let Some(commands) = self.commands.lock().await.take() else {
            log::error!("Director: started twice");
            return Ok(());
        };
        let hub = crate::modules::hub::get().clone();
        // The director owns the hub's lifetime: plugins stay reachable until
        // every scene has stopped (and got its Shutdown).
        let hub_stop = CancellationToken::new();
        let hub_task = {
            let (hub, token) = (hub.clone(), hub_stop.clone());
            tokio::spawn(async move { hub.run(token).await })
        };
        tokio::spawn(crate::modules::process_usage::run(shutdown_token.clone()));
        if let Some(blobs) = crate::modules::blobs::get() {
            tokio::spawn(blobs.sweep_now_and_then(shutdown_token.clone()));
        }
        tokio::spawn(crate::modules::plugin_state::sweep_now_and_then(
            shutdown_token.clone(),
        ));
        let config = DirectorConfig::read();
        let budget = Budget::new(hub.config().max_inflight_bytes);
        {
            let budget = budget.clone();
            hub.set_queued_bytes(move || (budget.total() - budget.available()) as u64);
        }
        let ctx = Context {
            budget,
            spill: SpillShared::new(
                self.stores.clone(),
                config.spill_default,
                config.memory_soft_inflight_bytes,
                config.spill_max_bytes,
            ),
            hub,
            max_hops: config.max_hops,
            log_level: server_log_level(),
            nodes_dir: config.nodes_dir.clone(),
            files_dir: config.files_dir.clone(),
            plugin_threads: config.plugin_threads,
            preflight_retry: match config.preflight_retry.resolve() {
                Ok(_) => config.preflight_retry.clone(),
                Err(problems) => {
                    log::error!(
                        "Director: [director] preflight_retry: {}; using the defaults",
                        problems.join("; ")
                    );
                    Default::default()
                }
            },
            tunnels: Default::default(),
            tunnel_logs: self.tunnel_logs.clone(),
        };
        Engine::new(ctx, crate::modules::scene::service())
            .run(commands, shutdown_token)
            .await;
        hub_stop.cancel();
        match hub_task.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(RegistryError::ServiceError {
                msg: "hub failed".into(),
                source: Box::new(err),
            }),
            Err(err) => Err(RegistryError::ServiceError {
                msg: "hub task failed".into(),
                source: Box::new(err),
            }),
        }
    }
}
