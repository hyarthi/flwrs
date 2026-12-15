//! The replication connection on the wire: connecting (each host of the URL
//! in turn, TLS through rustls on aws-lc-rs), the startup with
//! `replication=database`, authentication (SCRAM-SHA-256, MD5, plain), and
//! the backend's messages framed by hand (tokio-postgres has no replication
//! protocol, and postgres-protocol's parser doesn't know CopyBoth).

use crate::sql::postgres::{retryable_code, tls_config};
use crate::sql::{Credentials, PostgresConfig, SqlError, TlsMode};
use bytes::{Buf, Bytes, BytesMut};
use postgres_protocol::authentication::sasl::{ChannelBinding, SCRAM_SHA_256, ScramSha256};
use postgres_protocol::message::frontend;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// A backend message larger than this ends the connection (a row's change
/// is one message: this bounds one row, not a transaction).
pub(super) const MAX_MESSAGE: usize = 1 << 30;

pub(super) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// A backend message: its tag and body.
pub(super) struct Message {
    pub tag: u8,
    pub body: Bytes,
}

/// Reads backend messages from `io`.
pub(super) struct Reader<R> {
    io: R,
    buf: BytesMut,
}

impl<R: AsyncRead + Unpin> Reader<R> {
    pub fn new(io: R) -> Self {
        Reader {
            io,
            buf: BytesMut::with_capacity(64 * 1024),
        }
    }

    pub async fn read(&mut self) -> Result<Message, SqlError> {
        loop {
            if self.buf.len() >= 5 {
                let len = u32::from_be_bytes(self.buf[1..5].try_into().expect("4 bytes")) as usize;
                if !(4..=MAX_MESSAGE).contains(&len) {
                    return Err(SqlError::permanent(format!(
                        "the replication connection: a message of {len} bytes"
                    )));
                }
                if self.buf.len() > len {
                    let mut message = self.buf.split_to(len + 1);
                    let tag = message[0];
                    message.advance(5);
                    return Ok(Message {
                        tag,
                        body: message.freeze(),
                    });
                }
                self.buf.reserve(len + 1 - self.buf.len());
            }
            let n = self
                .io
                .read_buf(&mut self.buf)
                .await
                .map_err(|e| SqlError::retryable(format!("the replication connection: {e}")))?;
            if n == 0 {
                return Err(SqlError::retryable(
                    "the replication connection was closed by the server",
                ));
            }
        }
    }
}

pub(super) async fn write(
    io: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
) -> Result<(), SqlError> {
    io.write_all(bytes)
        .await
        .map_err(|e| SqlError::retryable(format!("the replication connection: {e}")))?;
    io.flush()
        .await
        .map_err(|e| SqlError::retryable(format!("the replication connection: {e}")))
}

/// An ErrorResponse's message, with its SQLSTATE deciding whether trying
/// again may help.
pub(super) fn server_error(body: &[u8]) -> SqlError {
    let mut code = String::new();
    let mut message = String::new();
    let mut detail = String::new();
    let mut hint = String::new();
    let mut rest = body;
    while let Some((&kind, tail)) = rest.split_first() {
        if kind == 0 {
            break;
        }
        let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        let value = String::from_utf8_lossy(&tail[..end]).into_owned();
        rest = tail.get(end + 1..).unwrap_or(&[]);
        match kind {
            b'C' => code = value,
            b'M' => message = value,
            b'D' => detail = value,
            b'H' => hint = value,
            _ => {}
        }
    }
    let mut text = format!("{message} ({code})");
    if !detail.is_empty() {
        text.push_str(&format!(": {detail}"));
    }
    if !hint.is_empty() {
        text.push_str(&format!(" (hint: {hint})"));
    }
    SqlError {
        message: text,
        retryable: retryable_code(&code),
    }
}

fn protocol(what: impl std::fmt::Display) -> SqlError {
    SqlError::permanent(format!("the replication connection: {what}"))
}

/// Where and how to connect: from the same settings as the other SQL
/// plugins' connections.
#[derive(Clone)]
pub(super) struct Target {
    hosts: Vec<(Host, u16)>,
    user: String,
    database: String,
    password: Option<Vec<u8>>,
    options: Option<String>,
    application_name: String,
    connect_timeout: Duration,
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
}

#[derive(Clone, Debug)]
enum Host {
    Tcp(String),
    #[cfg(unix)]
    Unix(std::path::PathBuf),
}

impl Target {
    pub fn new(config: &PostgresConfig, credentials: &Credentials) -> Result<Target, SqlError> {
        let pg: tokio_postgres::Config = config
            .url
            .parse()
            .map_err(|e| SqlError::permanent(format!("connection.url: {e}")))?;
        let user = pg
            .get_user()
            .ok_or_else(|| {
                SqlError::permanent("connection.url: name the user (postgres://user@host/db)")
            })?
            .to_string();
        let database = pg.get_dbname().unwrap_or(&user).to_string();
        let ports = pg.get_ports();
        let mut hosts = vec![];
        for (i, host) in pg.get_hosts().iter().enumerate() {
            let port = match ports.len() {
                0 => 5432,
                1 => ports[0],
                _ => ports.get(i).copied().unwrap_or(5432),
            };
            hosts.push((
                match host {
                    tokio_postgres::config::Host::Tcp(h) => Host::Tcp(h.clone()),
                    #[cfg(unix)]
                    tokio_postgres::config::Host::Unix(p) => Host::Unix(p.clone()),
                },
                port,
            ));
        }
        for addr in pg.get_hostaddrs() {
            if hosts.is_empty() {
                hosts.push((
                    Host::Tcp(addr.to_string()),
                    ports.first().copied().unwrap_or(5432),
                ));
            }
        }
        if hosts.is_empty() {
            return Err(SqlError::permanent("connection.url: name the host"));
        }
        let password = credentials
            .password
            .as_ref()
            .map(|p| p.as_bytes().to_vec())
            .or_else(|| pg.get_password().map(<[u8]>::to_vec));
        let tls = match config.tls {
            TlsMode::Disable => None,
            TlsMode::VerifyFull => Some(std::sync::Arc::new(tls_config(credentials)?)),
        };
        Ok(Target {
            hosts,
            user,
            database,
            password,
            options: pg.get_options().map(str::to_string),
            application_name: config
                .application_name
                .clone()
                .or_else(|| pg.get_application_name().map(str::to_string))
                .unwrap_or_else(|| "flwrs".into()),
            connect_timeout: Duration::from_millis(config.connect_timeout_ms.unwrap_or(10_000)),
            tls,
        })
    }

    /// A replication connection, authenticated and ready for commands:
    /// each host in turn; the last one's error if none answers.
    pub async fn connect(&self) -> Result<Box<dyn Io>, SqlError> {
        let mut last = None;
        for (host, port) in &self.hosts {
            match tokio::time::timeout(self.connect_timeout, self.connect_to(host, *port)).await {
                Ok(Ok(io)) => return Ok(io),
                Ok(Err(e)) => {
                    if !e.retryable {
                        return Err(e);
                    }
                    last = Some(e);
                }
                Err(_) => {
                    last = Some(SqlError::retryable(format!(
                        "{}: no answer within {:?}",
                        describe(host, *port),
                        self.connect_timeout
                    )))
                }
            }
        }
        Err(last.expect("a host"))
    }

    async fn connect_to(&self, host: &Host, port: u16) -> Result<Box<dyn Io>, SqlError> {
        let unreachable =
            |e: std::io::Error| SqlError::retryable(format!("{}: {e}", describe(host, port)));
        let mut io: Box<dyn Io> = match host {
            Host::Tcp(name) => {
                let tcp = tokio::net::TcpStream::connect((name.as_str(), port))
                    .await
                    .map_err(unreachable)?;
                let _ = tcp.set_nodelay(true);
                match &self.tls {
                    None => Box::new(tcp),
                    Some(tls) => Box::new(self.start_tls(tcp, name, tls.clone()).await?),
                }
            }
            #[cfg(unix)]
            Host::Unix(dir) => Box::new(
                tokio::net::UnixStream::connect(dir.join(format!(".s.PGSQL.{port}")))
                    .await
                    .map_err(unreachable)?,
            ),
        };
        self.startup(&mut io).await?;
        Ok(io)
    }

    async fn start_tls(
        &self,
        mut tcp: tokio::net::TcpStream,
        name: &str,
        tls: std::sync::Arc<rustls::ClientConfig>,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, SqlError> {
        let mut buf = BytesMut::new();
        frontend::ssl_request(&mut buf);
        write(&mut tcp, &buf).await?;
        let mut answer = [0u8; 1];
        tcp.read_exact(&mut answer)
            .await
            .map_err(|e| SqlError::retryable(format!("the replication connection: {e}")))?;
        if answer[0] != b'S' {
            return Err(SqlError::permanent(
                "the server doesn't offer TLS (connection.tls disable, for a server on this machine or a private network)",
            ));
        }
        let server = rustls::pki_types::ServerName::try_from(name.to_string())
            .map_err(|e| SqlError::permanent(format!("connection.url: the host {name:?}: {e}")))?;
        tokio_rustls::TlsConnector::from(tls)
            .connect(server, tcp)
            .await
            .map_err(|e| SqlError::permanent(format!("TLS with {name}: {e}")))
    }

    async fn startup(&self, io: &mut Box<dyn Io>) -> Result<(), SqlError> {
        let mut params = vec![
            ("user", self.user.as_str()),
            ("database", self.database.as_str()),
            ("replication", "database"),
            ("application_name", self.application_name.as_str()),
            ("client_encoding", "UTF8"),
        ];
        if let Some(options) = &self.options {
            params.push(("options", options));
        }
        let mut buf = BytesMut::new();
        frontend::startup_message(params, &mut buf).map_err(protocol)?;
        write(io, &buf).await?;
        let (mut reader, mut writer) = tokio::io::split(io);
        let mut reader = Reader::new(&mut reader);
        let mut scram: Option<ScramSha256> = None;
        let password = || {
            self.password.as_deref().ok_or_else(|| {
                SqlError::permanent("the server asks for a password: set the Password setting")
            })
        };
        loop {
            let message = reader.read().await?;
            let mut buf = BytesMut::new();
            match message.tag {
                b'R' => {
                    let body = &message.body;
                    if body.len() < 4 {
                        return Err(protocol("a short authentication request"));
                    }
                    let code = i32::from_be_bytes(body[..4].try_into().expect("4 bytes"));
                    let data = &body[4..];
                    match code {
                        0 => continue,
                        3 => frontend::password_message(password()?, &mut buf).map_err(protocol)?,
                        5 => {
                            let salt: [u8; 4] = data
                                .get(..4)
                                .and_then(|s| s.try_into().ok())
                                .ok_or_else(|| protocol("a short MD5 request"))?;
                            let hash = postgres_protocol::authentication::md5_hash(
                                self.user.as_bytes(),
                                password()?,
                                salt,
                            );
                            frontend::password_message(hash.as_bytes(), &mut buf)
                                .map_err(protocol)?;
                        }
                        10 => {
                            let offered: Vec<String> = data
                                .split(|&b| b == 0)
                                .filter(|m| !m.is_empty())
                                .map(|m| String::from_utf8_lossy(m).into_owned())
                                .collect();
                            if !offered.iter().any(|m| m == SCRAM_SHA_256) {
                                return Err(SqlError::permanent(format!(
                                    "the server offers {} to log in: only SCRAM-SHA-256, MD5 and plain passwords are supported",
                                    offered.join(", ")
                                )));
                            }
                            // Without channel binding: the TLS connection is
                            // verified on its own (verify_full).
                            let s = ScramSha256::new(password()?, ChannelBinding::unsupported());
                            frontend::sasl_initial_response(SCRAM_SHA_256, s.message(), &mut buf)
                                .map_err(protocol)?;
                            scram = Some(s);
                        }
                        11 => {
                            let s = scram
                                .as_mut()
                                .ok_or_else(|| protocol("SCRAM out of order"))?;
                            s.update(data)
                                .map_err(|e| SqlError::permanent(format!("SCRAM: {e}")))?;
                            frontend::sasl_response(s.message(), &mut buf).map_err(protocol)?;
                        }
                        12 => {
                            scram
                                .as_mut()
                                .ok_or_else(|| protocol("SCRAM out of order"))?
                                .finish(data)
                                .map_err(|e| SqlError::permanent(format!("SCRAM: {e}")))?;
                            continue;
                        }
                        other => {
                            return Err(SqlError::permanent(format!(
                                "the server asks for an authentication this plugin doesn't do ({other})"
                            )));
                        }
                    }
                    write(&mut writer, &buf).await?;
                }
                b'E' => return Err(server_error(&message.body)),
                b'Z' => return Ok(()),
                // Parameter status, backend key data, notices.
                _ => {}
            }
        }
    }
}

fn describe(host: &Host, port: u16) -> String {
    match host {
        Host::Tcp(h) => format!("{h}:{port}"),
        #[cfg(unix)]
        Host::Unix(p) => format!("{}/.s.PGSQL.{port}", p.display()),
    }
}
