//! Plugin registry: plugin packages (ZIP with `manifest.json`) uploaded over
//! REST, validated, unpacked into `[plugins] dir`, and tracked in `plugins`.

pub(crate) mod api;
mod bundled;
pub(crate) mod config;
pub(crate) mod definition;
pub(crate) mod manifest;
pub(crate) mod node_rules;
pub(crate) mod package;
pub(crate) mod service;

use crate::db::main_db;
use crate::modules::director::DirectorHandle;
use service::Service;
use tokio::sync::OnceCell;

static SERVICE: OnceCell<Service> = OnceCell::const_new();

/// Creates the plugin service, prepares its folders and checks registered
/// packages. Called once at start-up, before the HTTP server is built.
pub(crate) async fn init(director: DirectorHandle) -> &'static Service {
    SERVICE
        .get_or_init(|| async {
            let env = std::env::var(config::ADMIN_TOKEN_ENV).ok();
            let config = match config::PluginsConfig::read().resolve_admin_token(env) {
                Ok(config) => config,
                Err(problem) => {
                    log::error!("[plugins]: {problem}");
                    std::process::exit(1);
                }
            };
            crate::modules::shared_packages::set_plugins_dir(&config.dir);
            let service = Service::new(main_db().await, config, director);
            if let Err(e) = service.prepare_dirs().await {
                log::error!(
                    "Plugin registry: failed to prepare [{}]: {e}",
                    service.config().dir.display()
                );
                std::process::exit(1);
            }
            if let Err(e) = service.check_installations().await {
                log::error!("Plugin registry: start-up check failed: {e}");
            }
            service
        })
        .await
}

/// Installs or upgrades the packages in `[plugins] install_dir`, if set.
/// Called at start-up after the scene service, so upgrades can run
/// configurators; a package that fails is logged and skipped.
pub(crate) async fn install_bundled() {
    bundled::install_from_dir(service()).await;
}

/// The plugin service, if [`init`] has run.
#[cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "cluster mode's shared packages")
)]
pub(crate) fn try_service() -> Option<&'static Service> {
    SERVICE.get()
}

/// The plugin service. Panics if [`init`] hasn't run.
pub(crate) fn service() -> &'static Service {
    SERVICE
        .get()
        .expect("plugin service is initialised at start-up")
}
