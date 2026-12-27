//! (feature `nats`) The server's NATS connections: JetStream stores for
//! node queues (`backend = "nats"`). TLS through rustls on aws-lc-rs.

use crate::store::{NatsStore, PostgresTls, StoreError};
use std::time::Duration;

pub use async_nats;

/// A connection to `store` and its JetStream context. The first connection
/// is made at once (a bad address or login fails here); the client
/// reconnects on its own afterwards.
pub async fn connect(
    store: &NatsStore,
) -> Result<(async_nats::Client, async_nats::jetstream::Context), StoreError> {
    let mut options = async_nats::ConnectOptions::new()
        .name("flwrs")
        .connection_timeout(Duration::from_millis(store.connect_timeout_ms))
        .request_timeout(Some(Duration::from_secs(10)));
    if let Some(file) = &store.credentials_file {
        options = options
            .credentials_file(file)
            .await
            .map_err(|e| StoreError::other(format!("credentials_file {}: {e}", file.display())))?;
    }
    if let Some(token) =
        crate::tls::secret(store.token.as_ref(), store.token_file.as_deref(), "token")?
    {
        options = options.token(token);
    }
    if let Some(user) = &store.user {
        let password = crate::tls::secret(
            store.password.as_ref(),
            store.password_file.as_deref(),
            "password",
        )?
        .unwrap_or_default();
        options = options.user_and_password(user.clone(), password);
    }
    if store.tls == PostgresTls::VerifyFull {
        options = options
            .require_tls(true)
            .tls_client_config(crate::tls::client_config(
                store.ca.as_deref(),
                store
                    .client_cert
                    .as_deref()
                    .zip(store.client_key.as_deref()),
                store.client_cert.is_some() != store.client_key.is_some(),
            )?);
    }
    let servers: Vec<String> = store
        .url
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let client = options
        .connect(servers)
        .await
        .map_err(|e| StoreError::Unavailable(format!("NATS {}: {e}", store.url)))?;
    let js = async_nats::jetstream::new(client.clone());
    Ok((client, js))
}

/// Tests: the server `FLWRS_TEST_NATS` names (`nats://host:port`, plain
/// TCP), if set.
pub fn test_store() -> Option<NatsStore> {
    let url = std::env::var("FLWRS_TEST_NATS").ok()?;
    let mut store = NatsStore::at(&url);
    store.tls = PostgresTls::Disable;
    Some(store)
}

/// Tests: deletes the streams whose names start with `prefix` (a
/// [`crate::testing::test_name`]) when the returned clean-up is dropped, and
/// stale test streams with them.
#[doc(hidden)]
pub fn drop_streams_later(store: &NatsStore, prefix: &str) -> crate::testing::Cleanup {
    use futures_util::TryStreamExt;
    let store = store.clone();
    let prefix = prefix.to_string();
    crate::testing::Cleanup::new(async move {
        let Ok((_, js)) = connect(&store).await else {
            return;
        };
        let Ok(names) = js.stream_names().try_collect::<Vec<String>>().await else {
            return;
        };
        for name in names {
            if name.starts_with(&prefix) || crate::testing::stale(&name) {
                let _ = js.delete_stream(&name).await;
            }
        }
    })
}
