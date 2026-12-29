//! A request and its reply, as the sink's `request` mode and the request
//! transform make them: failures sorted into those worth trying again and
//! those that aren't.

use async_nats::{Client, HeaderMap, Message, RequestErrorKind};
use flwrs_plugin::plugin::trace::{self, TraceContext};
use std::time::Duration;

/// How long a request waits for the connection (the first requests may
/// come before it's made) before it fails, worth trying again.
pub const CONNECT_GRACE: Duration = Duration::from_secs(1);

/// A service's error, in a reply's headers (the NATS service framework's).
pub const SERVICE_ERROR: &str = "Nats-Service-Error";
/// Its code.
pub const SERVICE_ERROR_CODE: &str = "Nats-Service-Error-Code";

/// Why a request got no usable reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    /// Worth trying again (no responders, no reply in time, the server gone).
    pub retry: bool,
    /// The service answered with an error (`Nats-Service-Error`).
    pub service_error: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Failure {
    fn new(message: impl Into<String>, retry: bool) -> Failure {
        Failure {
            message: message.into(),
            retry,
            service_error: false,
        }
    }
}

/// The service's error in a reply, if it has one.
pub fn service_error(reply: &Message) -> Option<String> {
    let headers = reply.headers.as_ref()?;
    let error = headers.get(SERVICE_ERROR)?.as_str().to_string();
    Some(match headers.get(SERVICE_ERROR_CODE) {
        Some(code) => format!("{} {error}", code.as_str()),
        None => error,
    })
}

/// The headers with a recorded trace's `traceparent`, so whoever gets the
/// message goes on with it.
pub fn carry(headers: &mut HeaderMap, context: Option<&TraceContext>) {
    const TRACEPARENT: &str = "traceparent";
    let carried = headers.get(TRACEPARENT).map(|v| v.as_str());
    if let Some(value) = context.and_then(|c| c.traceparent_over(carried)) {
        headers.insert(TRACEPARENT, value);
    }
}

/// Sends a request to `subject` and waits up to `timeout` for its reply. A
/// reply carrying a service error is a failure worth trying again (the
/// service may get over it; the hub's attempts bound it).
pub async fn request(
    client: &Client,
    subject: String,
    mut headers: HeaderMap,
    payload: Vec<u8>,
    timeout: Duration,
) -> Result<Message, Failure> {
    let mut span = trace::client("request")
        .with("messaging.system", "nats")
        .with("messaging.destination.name", &subject);
    carry(&mut headers, span.context().as_ref());
    span.run(exchange(client, subject, headers, payload, timeout))
        .await
}

async fn exchange(
    client: &Client,
    subject: String,
    headers: HeaderMap,
    payload: Vec<u8>,
    timeout: Duration,
) -> Result<Message, Failure> {
    if client.connection_state() != async_nats::connection::State::Connected
        && !super::wait_connected(client, CONNECT_GRACE).await
    {
        return Err(Failure::new("not connected to the NATS server", true));
    }
    let request = async_nats::Request::new()
        .payload(payload.into())
        .headers(headers)
        .timeout(Some(timeout));
    match client.send_request(subject.clone(), request).await {
        Ok(reply) => match service_error(&reply) {
            Some(error) => Err(Failure {
                message: format!("{subject}: the service answered with an error: {error}"),
                retry: true,
                service_error: true,
            }),
            None => Ok(reply),
        },
        Err(e) => {
            let retry = match e.kind() {
                RequestErrorKind::TimedOut | RequestErrorKind::NoResponders => true,
                RequestErrorKind::InvalidSubject | RequestErrorKind::MaxPayloadExceeded => false,
                _ => true,
            };
            Err(Failure::new(format!("{subject}: {e}"), retry))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn replies_and_failures() {
        let Some(url) = super::super::test_url() else {
            return;
        };
        let client = async_nats::connect(url.as_str()).await.unwrap();
        let subject = super::super::test_name();
        let t = Duration::from_secs(2);
        let none = request(&client, subject.clone(), HeaderMap::new(), b"x".to_vec(), t)
            .await
            .unwrap_err();
        assert!(none.retry && !none.service_error, "{none:?}");
        let mut requests = client.subscribe(subject.clone()).await.unwrap();
        client.flush().await.unwrap();
        let responder = client.clone();
        tokio::spawn(async move {
            while let Some(m) = requests.next().await {
                let reply = m.reply.unwrap();
                if m.payload.as_ref() == b"fail" {
                    let mut h = HeaderMap::new();
                    h.insert(SERVICE_ERROR, "bad input");
                    h.insert(SERVICE_ERROR_CODE, "400");
                    responder
                        .publish_with_headers(reply, h, "".into())
                        .await
                        .unwrap();
                } else {
                    responder.publish(reply, m.payload).await.unwrap();
                }
            }
        });
        let reply = request(
            &client,
            subject.clone(),
            HeaderMap::new(),
            b"hi".to_vec(),
            t,
        )
        .await
        .unwrap();
        assert_eq!(reply.payload.as_ref(), b"hi");
        let failed = request(&client, subject, HeaderMap::new(), b"fail".to_vec(), t)
            .await
            .unwrap_err();
        assert!(
            failed.service_error && failed.message.contains("400 bad input"),
            "{failed:?}"
        );
    }
}
