//! (feature `kafka`) The server's Kafka connections: stores for node queues
//! (`backend = "kafka"`), on krafka (TLS through rustls on aws-lc-rs).

use crate::store::{KafkaStore, PostgresTls, SaslMechanism, StoreError};
use std::time::Duration;

pub use krafka;

/// A handle on `store`'s cluster (producers, consumers and the admin client
/// are made from it); its connections open as they're needed.
pub async fn connect(store: &KafkaStore) -> Result<krafka::Kafka, StoreError> {
    use krafka::auth::{AuthConfig, TlsConfig};
    let tls = (store.tls == PostgresTls::VerifyFull).then(|| {
        let mut tls = TlsConfig::new();
        if let Some(ca) = &store.ca {
            tls = tls.with_ca_cert(ca.to_string_lossy());
        }
        if let (Some(cert), Some(key)) = (&store.client_cert, &store.client_key) {
            tls = tls.with_client_cert(cert.to_string_lossy(), key.to_string_lossy());
        }
        tls
    });
    let mut security = match &store.sasl {
        Some(sasl) => {
            let password = crate::tls::secret(
                sasl.password.as_ref(),
                sasl.password_file.as_deref(),
                "sasl.password",
            )?
            .unwrap_or_default();
            match sasl.mechanism {
                SaslMechanism::Plain => AuthConfig::sasl_plain(&sasl.username, password),
                SaslMechanism::ScramSha256 => {
                    AuthConfig::sasl_scram_sha256(&sasl.username, password)
                }
                SaslMechanism::ScramSha512 => {
                    AuthConfig::sasl_scram_sha512(&sasl.username, password)
                }
            }
        }
        None => match &tls {
            Some(_) => AuthConfig::ssl(TlsConfig::new()),
            None => AuthConfig::plaintext(),
        },
    };
    if let Some(tls) = tls {
        security = security.with_tls(tls);
    }
    let connect = Duration::from_millis(store.connect_timeout_ms);
    krafka::Kafka::builder(store.bootstrap.join(","))
        .client_id("flwrs")
        .security(security)
        .connect_timeout(connect)
        .request_timeout(connect.max(Duration::from_secs(30)))
        .allow_auto_create_topics(false)
        .connect()
        .await
        .map_err(|e| StoreError::Unavailable(format!("Kafka {}: {e}", store.bootstrap.join(","))))
}

/// Tests: the brokers `FLWRS_TEST_KAFKA` names (`host:port`, plain TCP), if
/// set.
pub fn test_store() -> Option<KafkaStore> {
    let bootstrap = std::env::var("FLWRS_TEST_KAFKA").ok()?;
    let mut store = KafkaStore::at(&bootstrap);
    store.tls = PostgresTls::Disable;
    Some(store)
}

/// Tests: deletes the topics whose names start with `prefix` (a
/// [`crate::testing::test_name`]) and the groups reading them (`flwrs-<topic>`)
/// when the returned clean-up is dropped, and stale test ones with them.
#[doc(hidden)]
pub fn drop_topics_later(store: &KafkaStore, prefix: &str) -> crate::testing::Cleanup {
    let store = store.clone();
    let prefix = prefix.to_string();
    crate::testing::Cleanup::new(async move {
        let Ok(kafka) = connect(&store).await else {
            return;
        };
        let admin = kafka.admin();
        let gone = |name: &str| name.starts_with(&prefix) || crate::testing::stale(name);
        if let Ok(by_broker) = admin.list_consumer_groups(Default::default()).await {
            let groups: Vec<String> = by_broker
                .into_values()
                .flatten()
                .flatten()
                .map(|g| g.group_id)
                .filter(|g| g.strip_prefix("flwrs-").is_some_and(gone))
                .collect();
            if !groups.is_empty() {
                let _ = admin
                    .delete_consumer_groups(groups, Default::default())
                    .await;
            }
        }
        let Ok(topics) = admin.list_topics(Default::default()).await else {
            return;
        };
        let topics: Vec<String> = topics.into_iter().filter(|t| gone(t)).collect();
        if !topics.is_empty() {
            let _ = admin.delete_topics(topics, Default::default()).await;
        }
    })
}
