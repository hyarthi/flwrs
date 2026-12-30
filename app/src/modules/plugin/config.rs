use flwrs_core::config::{self, main_config};
use serde::Deserialize;
use std::path::PathBuf;

/// The admin token, when `[plugins] admin_token` isn't set.
pub(crate) const ADMIN_TOKEN_ENV: &str = "FLWRS_ADMIN_TOKEN";

/// `[plugins]` config section. Every field is optional.
#[derive(Deserialize, Clone, Debug, serde::Serialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct PluginsConfig {
    /// Where plugin packages are installed (`<dir>/<plugin-id>/`).
    #[schema(value_type = String)]
    pub dir: PathBuf,
    /// Whether the mutating plugin endpoints (upload, upgrade, delete) are enabled.
    /// Uploading a plugin uploads code the server will run, so this is off by default.
    pub allow_upload: bool,
    /// If set, mutating endpoints require `X-Flwrs-Admin-Token: <admin_token>`
    /// (on top of the API's auth, `[http.auth]`).
    /// If not set, they only accept clients connecting from a loopback address.
    pub admin_token: Option<String>,
    /// Maximum size of an uploaded ZIP.
    pub max_upload_bytes: u64,
    /// Maximum total size of a package once unpacked.
    pub max_unpacked_bytes: u64,
    /// Maximum number of entries in a package.
    pub max_entries: usize,
    /// Maximum compression ratio of a single large entry (zip-bomb guard).
    pub max_compression_ratio: u64,
    /// A plugin's configurator (manifest `configurator`) must finish within this.
    pub configure_timeout_ms: u64,
    /// The most a configurator's `response.json` may hold.
    pub configure_max_response_bytes: u64,
    /// URL prefixes remote nodes' configurators (`config.configurator.url`)
    /// and the files they return may be at. Empty (the default): remote
    /// configurators are off. A prefix matches itself and what follows it
    /// after a `/` or `?`.
    pub remote_configurator_urls: Vec<String>,
    /// A folder of plugin packages (ZIPs) installed at start-up: a plugin
    /// that isn't installed yet is installed, one installed in an older
    /// version is upgraded; the rest are left alone. For bundles that ship
    /// the server with its plugins. Unset (the default): none.
    #[schema(value_type = Option<String>)]
    pub install_dir: Option<PathBuf>,
    /// The store keeping nodes' state for plugins that keep it on the server
    /// (manifest `state`, capability `STATE`). Unset: `[director]
    /// queue_store`'s.
    pub state_store: Option<String>,
    /// SQLite stores: the folder of the state files, one per plugin
    /// (`<state_dir>/<plugin id>.db`; relative to the store's `dir`).
    #[schema(value_type = String)]
    pub state_dir: PathBuf,
    /// Postgres and MySQL / MariaDB stores: the state of plugin `<id>` is in
    /// the schema (database) `<state_schema_prefix>_<id>`.
    pub state_schema_prefix: String,
    /// The most keys one node may keep on the server.
    pub state_max_keys: u64,
    /// The most bytes (keys and values) one node may keep on the server.
    pub state_max_bytes: u64,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("./plugins"),
            allow_upload: false,
            admin_token: None,
            max_upload_bytes: 256 * 1024 * 1024,
            max_unpacked_bytes: 1024 * 1024 * 1024,
            max_entries: 10_000,
            max_compression_ratio: 200,
            configure_timeout_ms: 30_000,
            configure_max_response_bytes: 1024 * 1024,
            remote_configurator_urls: vec![],
            install_dir: None,
            state_store: None,
            state_dir: PathBuf::from("./state"),
            state_schema_prefix: "flwrs_state".into(),
            state_max_keys: 1_000_000,
            state_max_bytes: 1024 * 1024 * 1024,
        }
    }
}

impl PluginsConfig {
    pub(crate) fn read() -> Self {
        config::read_struct::<Self>(main_config(), &["plugins".to_string()])
            .unwrap_or_default()
            .or_admin_token(std::env::var(ADMIN_TOKEN_ENV).ok())
    }

    /// The config's token, else this one (blank = none).
    fn or_admin_token(mut self, env: Option<String>) -> Self {
        self.admin_token = self
            .admin_token
            .or_else(|| env.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admin_token_may_come_from_the_environment() {
        let token = |config: Option<&str>, env: Option<&str>| {
            let config = PluginsConfig {
                admin_token: config.map(str::to_string),
                ..Default::default()
            };
            config.or_admin_token(env.map(str::to_string)).admin_token
        };
        assert_eq!(
            token(None, Some(" from-env\n")).as_deref(),
            Some("from-env")
        );
        assert_eq!(
            token(Some("mine"), Some("from-env")).as_deref(),
            Some("mine")
        );
        assert_eq!(token(None, Some(" ")), None);
        assert_eq!(token(None, None), None);
    }
}
