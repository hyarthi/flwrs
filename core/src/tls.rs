//! TLS clients of the server's stores (Postgres, NATS; Kafka takes only
//! its secrets from here: krafka builds its own rustls config, on
//! aws-lc-rs too).

use crate::store::StoreError;
#[cfg(any(feature = "postgres", feature = "nats"))]
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::path::Path;

/// A client config: certificates chaining to `ca` (else the public roots),
/// and a client certificate and key if given (`half`: only one of the two
/// was configured, refused).
#[cfg(any(feature = "postgres", feature = "nats"))]
pub(crate) fn client_config(
    ca: Option<&Path>,
    client: Option<(&Path, &Path)>,
    half: bool,
) -> Result<rustls::ClientConfig, StoreError> {
    let bad = |what: &str, path: &Path, e: &dyn std::fmt::Display| {
        StoreError::other(format!("{what} {}: {e}", path.display()))
    };
    let mut roots = rustls::RootCertStore::empty();
    match ca {
        Some(ca) => {
            for cert in CertificateDer::pem_file_iter(ca).map_err(|e| bad("ca", ca, &e))? {
                roots
                    .add(cert.map_err(|e| bad("ca", ca, &e))?)
                    .map_err(|e| bad("ca", ca, &e))?;
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    let builder = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| StoreError::other(e.to_string()))?
    .with_root_certificates(roots);
    if half {
        return Err(StoreError::other(
            "client_cert and client_key go together".to_string(),
        ));
    }
    match client {
        Some((cert, key)) => {
            let chain = CertificateDer::pem_file_iter(cert)
                .map_err(|e| bad("client_cert", cert, &e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| bad("client_cert", cert, &e))?;
            let key = PrivateKeyDer::from_pem_file(key).map_err(|e| bad("client_key", key, &e))?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| StoreError::other(format!("client certificate: {e}")))
        }
        None => Ok(builder.with_no_client_auth()),
    }
}

/// A secret given inline or in a file (trailing whitespace ignored).
#[cfg_attr(
    not(any(feature = "nats", feature = "kafka")),
    allow(dead_code, reason = "used by the broker stores")
)]
pub(crate) fn secret(
    inline: Option<&String>,
    file: Option<&Path>,
    what: &str,
) -> Result<Option<String>, StoreError> {
    if let Some(value) = inline {
        return Ok(Some(value.clone()));
    }
    let Some(file) = file else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(file)
        .map_err(|e| StoreError::other(format!("{what}_file {}: {e}", file.display())))?;
    Ok(Some(text.trim_end().to_string()))
}
