//! The Redis backend (Valkey, KeyDB and other compatible servers):
//! standalone, Sentinel or Cluster, over TCP or TLS (rustls on aws-lc-rs; a CA,
//! and a client certificate for mTLS, as PEM). A batch is one Lua script
//! (`batch.lua`, sent by its SHA after the first time), so it's atomic, and
//! its results are kept under the idempotency key for the window.
//!
//! Keys are `{namespace}:key`: the namespace is a hash tag, so a batch's
//! keys share a cluster slot. The idempotency keys are
//! `{namespace}#applied:<id>`. Values are plain Redis strings, readable by
//! other clients. The connection is made at the first batch and again after
//! it breaks.

use super::{
    KvBackend, KvError, Number, Op, RedisAuth, RedisConfig, RedisMode, Step, StepResult, When,
};
use redis::{ConnectionLike, RedisError, Value};
use std::time::Duration;

const SCRIPT: &str = include_str!("batch.lua");
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Boxed: both are large, and one lives per node.
enum Conn {
    Single(Box<redis::Connection>),
    Cluster(Box<redis::cluster::ClusterConnection>),
}

impl Conn {
    fn like(&mut self) -> &mut dyn ConnectionLike {
        match self {
            Conn::Single(c) => c.as_mut(),
            Conn::Cluster(c) => c.as_mut(),
        }
    }
}

pub struct RedisKv {
    config: RedisConfig,
    auth: RedisAuth,
    timeout: Duration,
    script: redis::Script,
    conn: Option<Conn>,
}

fn error(e: RedisError) -> KvError {
    use redis::RetryMethod as R;
    let retryable = e.is_io_error()
        || e.is_timeout()
        || e.is_connection_dropped()
        || e.is_connection_refusal()
        || !matches!(e.retry_method(), R::NoRetry);
    KvError {
        message: format!("redis: {e}"),
        retryable,
    }
}

fn install_ring() {
    // rustls picks the process's provider: aws-lc-rs, as everywhere in flwrs.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

impl RedisKv {
    pub fn new(config: &RedisConfig, auth: RedisAuth) -> Result<RedisKv, KvError> {
        install_ring();
        if auth.cert.is_some() != auth.key.is_some() {
            return Err(KvError::refused(
                "a client certificate needs its key, and the key its certificate",
            ));
        }
        Ok(RedisKv {
            timeout: config
                .timeout_ms
                .map_or(DEFAULT_TIMEOUT, Duration::from_millis),
            config: config.clone(),
            auth,
            script: redis::Script::new(SCRIPT),
            conn: None,
        })
    }

    fn certificates(&self) -> Option<redis::TlsCertificates> {
        if self.auth.ca.is_none() && self.auth.cert.is_none() {
            return None;
        }
        Some(redis::TlsCertificates {
            client_tls: match (&self.auth.cert, &self.auth.key) {
                (Some(cert), Some(key)) => Some(redis::ClientTlsConfig {
                    client_cert: cert.clone(),
                    client_key: key.clone(),
                }),
                _ => None,
            },
            root_cert: self.auth.ca.clone(),
        })
    }

    /// A URL's connection info with the credentials.
    fn info(&self, url: &str) -> Result<redis::ConnectionInfo, RedisError> {
        use redis::IntoConnectionInfo;
        let url = url
            .replacen("valkeys://", "rediss://", 1)
            .replacen("valkey://", "redis://", 1);
        let info = url.as_str().into_connection_info()?;
        let mut redis = info.redis_settings().clone();
        if let Some(user) = &self.config.username {
            redis = redis.set_username(user);
        }
        if let Some(password) = &self.auth.password {
            redis = redis.set_password(password);
        }
        Ok(info.set_redis_settings(redis))
    }

    fn connect(&self) -> Result<Conn, RedisError> {
        let tls = |url: &str| url.starts_with("rediss://") || url.starts_with("valkeys://");
        match self.config.mode {
            RedisMode::Standalone => {
                let url = &self.config.urls[0];
                let info = self.info(url)?;
                let client = match self.certificates() {
                    Some(certs) if tls(url) => redis::Client::build_with_tls(info, certs)?,
                    _ => redis::Client::open(info)?,
                };
                let conn = client.get_connection_with_timeout(self.timeout)?;
                conn.set_read_timeout(Some(self.timeout))?;
                conn.set_write_timeout(Some(self.timeout))?;
                Ok(Conn::Single(Box::new(conn)))
            }
            RedisMode::Cluster => {
                let infos = self
                    .config
                    .urls
                    .iter()
                    .map(|u| self.info(u))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut builder = redis::cluster::ClusterClientBuilder::new(infos)
                    .connection_timeout(self.timeout)
                    .response_timeout(self.timeout);
                if let Some(user) = &self.config.username {
                    builder = builder.username(user);
                }
                if let Some(password) = &self.auth.password {
                    builder = builder.password(password);
                }
                if self.config.urls.iter().any(|u| tls(u)) {
                    builder = builder.tls(redis::TlsMode::Secure);
                    if let Some(certs) = self.certificates() {
                        builder = builder.certs(certs);
                    }
                }
                Ok(Conn::Cluster(Box::new(builder.build()?.get_connection()?)))
            }
            RedisMode::Sentinel => {
                use redis::sentinel::{SentinelClientBuilder, SentinelServerType};
                let addrs = self
                    .config
                    .urls
                    .iter()
                    .map(|u| self.info(u).map(|i| i.addr().clone()))
                    .collect::<Result<Vec<_>, _>>()?;
                let secure = self.config.urls.iter().any(|u| tls(u));
                let master = self.config.master.as_deref().unwrap_or_default();
                let mut builder =
                    SentinelClientBuilder::new(addrs, master, SentinelServerType::Master)?;
                if let Some(user) = &self.config.username {
                    builder = builder
                        .set_client_to_redis_username(user)
                        .set_client_to_sentinel_username(user);
                }
                if let Some(password) = &self.auth.password {
                    builder = builder
                        .set_client_to_redis_password(password)
                        .set_client_to_sentinel_password(password);
                }
                if secure {
                    builder = builder
                        .set_client_to_redis_tls_mode(redis::TlsMode::Secure)
                        .set_client_to_sentinel_tls_mode(redis::TlsMode::Secure);
                    if let Some(certs) = self.certificates() {
                        builder = builder
                            .set_client_to_redis_certificates(certs.clone())
                            .set_client_to_sentinel_certificates(certs);
                    }
                }
                let conn = builder.build()?.get_connection()?;
                conn.set_read_timeout(Some(self.timeout))?;
                conn.set_write_timeout(Some(self.timeout))?;
                Ok(Conn::Single(Box::new(conn)))
            }
        }
    }

    /// Runs `f` on the connection, made first if there's none; a broken
    /// connection is dropped (made again next time).
    fn with<T>(
        &mut self,
        f: impl FnOnce(&mut dyn ConnectionLike, &redis::Script) -> Result<T, RedisError>,
    ) -> Result<T, KvError> {
        if self.conn.is_none() {
            self.conn = Some(self.connect().map_err(error)?);
        }
        let conn = self.conn.as_mut().expect("just made");
        let result = f(conn.like(), &self.script);
        if let Err(e) = &result
            && (e.is_io_error()
                || e.is_connection_dropped()
                || e.is_timeout()
                || matches!(e.retry_method(), redis::RetryMethod::Reconnect))
        {
            self.conn = None;
        }
        result.map_err(error)
    }
}

fn ttl_ms(ttl: &Option<Duration>) -> String {
    ttl.map(|t| t.as_millis().max(1).to_string())
        .unwrap_or_default()
}

/// The script's reply as results, read by what each step was.
fn results(reply: Value, steps: &[Step]) -> Result<Vec<StepResult>, KvError> {
    let bad = |why: &str| KvError::refused(format!("redis: an unexpected reply ({why})"));
    let Value::Array(items) = reply else {
        return Err(bad("not a list"));
    };
    let mut out = Vec::with_capacity(items.len());
    for (item, step) in items.into_iter().zip(steps) {
        let Value::Array(pair) = item else {
            return Err(bad("an entry isn't a list"));
        };
        let mut pair = pair.into_iter();
        let bytes = |v: Option<Value>| match v {
            Some(Value::BulkString(b)) => Ok(b),
            Some(Value::SimpleString(s)) => Ok(s.into_bytes()),
            Some(Value::Int(n)) => Ok(n.to_string().into_bytes()),
            _ => Err(bad("an entry's data")),
        };
        let tag = bytes(pair.next())?;
        let data = bytes(pair.next())?;
        let text = String::from_utf8_lossy(&data);
        out.push(match tag.as_slice() {
            b"v" => StepResult::Value(Some(data)),
            b"n" => StepResult::Value(None),
            b"b" => StepResult::Done(text != "0"),
            b"x" => match &step.op {
                Op::Incr { by, .. } => {
                    StepResult::Number(by.parse_like(&text).ok_or_else(|| bad("a number"))?)
                }
                _ => return Err(bad("a number for another step")),
            },
            b"s" => StepResult::Stopped(text.into_owned()),
            _ => return Err(bad("an unknown tag")),
        });
    }
    Ok(out)
}

impl KvBackend for RedisKv {
    fn describe(&self) -> String {
        // The URLs without credentials.
        let urls: Vec<String> = self
            .config
            .urls
            .iter()
            .map(|u| match (u.find("://"), u.rfind('@')) {
                (Some(s), Some(at)) if at > s => format!("{}{}", &u[..s + 3], &u[at + 1..]),
                _ => u.clone(),
            })
            .collect();
        format!("redis {}", urls.join(","))
    }

    fn apply(
        &mut self,
        namespace: &str,
        idempotency_key: Option<&str>,
        window: Duration,
        steps: &[Step],
    ) -> Result<Vec<StepResult>, KvError> {
        let window = if idempotency_key.is_some() {
            window
        } else {
            Duration::ZERO
        };
        let applied = format!("{{{namespace}}}#applied:{}", idempotency_key.unwrap_or(""));
        let reply = self.with(|conn, script| {
            let mut call = script.prepare_invoke();
            call.key(&applied)
                .arg(window.as_millis().to_string())
                .arg(steps.len());
            for step in steps {
                call.key(format!("{{{namespace}}}:{}", step.key));
                let (op, x, y, z): (&str, Vec<u8>, String, &str) = match &step.op {
                    Op::Get { required } => (
                        "get",
                        if *required {
                            b"1".to_vec()
                        } else {
                            b"0".to_vec()
                        },
                        String::new(),
                        "",
                    ),
                    Op::Set { value, ttl, when } => (
                        "set",
                        value.clone(),
                        ttl_ms(ttl),
                        match when {
                            When::Always => "always",
                            When::IfAbsent => "nx",
                            When::IfPresent => "xx",
                        },
                    ),
                    Op::Delete => ("del", vec![], String::new(), ""),
                    Op::Exists => ("exists", vec![], String::new(), ""),
                    Op::Incr { by, ttl } => (
                        "incr",
                        by.text().into_bytes(),
                        ttl_ms(ttl),
                        match by {
                            Number::Int(_) => "i",
                            Number::Float(_) => "f",
                        },
                    ),
                };
                call.arg(op).arg(x).arg(y).arg(z);
            }
            call.invoke::<Value>(conn)
        })?;
        // Messages name keys as the steps do, without the namespace.
        let prefix = format!("{{{namespace}}}:");
        Ok(results(reply, steps)?
            .into_iter()
            .map(|r| match r {
                StepResult::Stopped(m) => {
                    StepResult::Stopped(m.strip_prefix(&prefix).map(str::to_string).unwrap_or(m))
                }
                other => other,
            })
            .collect())
    }

    fn health(&mut self) -> Result<(), KvError> {
        self.with(|conn, _| redis::cmd("PING").query::<String>(conn).map(|_| ()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against the server `FLWRS_TEST_REDIS` names (`redis://127.0.0.1:6379`);
    /// skipped without it.
    #[test]
    fn conformance() {
        let Ok(url) = std::env::var("FLWRS_TEST_REDIS") else {
            eprintln!("FLWRS_TEST_REDIS isn't set: skipped");
            return;
        };
        let config = RedisConfig {
            mode: RedisMode::Standalone,
            urls: vec![url],
            master: None,
            username: None,
            timeout_ms: None,
        };
        let mut kv = RedisKv::new(&config, RedisAuth::default()).unwrap();
        let ns = format!("flwrs-test-{}", std::process::id());
        crate::kv::conformance::run(&mut kv, &ns);
    }

    #[test]
    fn an_unreachable_server_is_retryable() {
        let config = RedisConfig {
            mode: RedisMode::Standalone,
            urls: vec!["redis://127.0.0.1:1".into()],
            master: None,
            username: None,
            timeout_ms: Some(500),
        };
        let mut kv = RedisKv::new(&config, RedisAuth::default()).unwrap();
        let e = kv.health().unwrap_err();
        assert!(e.retryable, "{e:?}");
        assert_eq!(kv.describe(), "redis redis://127.0.0.1:1");
    }
}
