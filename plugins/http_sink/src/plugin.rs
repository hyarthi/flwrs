use crate::schema::build_schema;
use crate::schema::{BODY_BLOB_KEY, BODY_KEY, HEADERS_KEY, METHOD_KEY, URL_KEY};
use bytes::Bytes;
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::core::InboundEvent;
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::field_value::Value;
use flwrs_plugin::schema::payload::{Field, FieldValue, PluginPayload};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin_kit::binary::{self, BinaryError};
use reqwest::{Client, ClientBuilder, Method, RequestBuilder};
use std::collections::HashMap;
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"),);

pub(crate) struct PluginSettings {
    pub connect_timeout: Duration,
    pub verbose_logging: bool,
    pub read_timeout: Duration,
    pub timeout: Duration,
}

pub(crate) struct Plugin {
    id: String,
    client: Client,
    blobs: Blobs,
}

impl Plugin {
    pub fn new(id: &str, settings: PluginSettings) -> Result<Self, SinkError> {
        let client = match ClientBuilder::new()
            .connect_timeout(settings.connect_timeout)
            .connection_verbose(settings.verbose_logging)
            .read_timeout(settings.read_timeout)
            .timeout(settings.timeout)
            .user_agent(APP_USER_AGENT)
            .build()
        {
            Ok(client) => client,
            Err(e) => {
                return Err(SinkError::new(e));
            }
        };
        Ok(Self {
            id: id.to_string(),
            client,
            blobs: Blobs::new(),
        })
    }

    async fn build_request(&self, payload: PluginPayload) -> Result<RequestBuilder, SinkError> {
        let mut parsed_payload = ParsedPayload::parse(payload)?;
        let body = parsed_payload.body.read(&self.blobs).await?;
        // A blob's own media type stands in for a missing Content-Type.
        if let Some(content_type) = parsed_payload.body.blob_content_type()
            && !parsed_payload
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("content-type"))
        {
            parsed_payload
                .headers
                .insert("content-type".into(), vec![content_type.to_string()]);
        }
        let mut request = self
            .client
            .request(parsed_payload.method, parsed_payload.url);
        for (key, values) in parsed_payload.headers.iter() {
            for value in values {
                request = request.header(key, value);
            }
        }
        request = request.body(body);
        Ok(request)
    }
}

impl Sink for Plugin {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        self.id = plugin_id;
        let request = InitializeRequest::new()
            .with_id(self.id.clone())
            .with_version(VERSION.to_string())
            .with_schema(build_schema());
        self.blobs = request.blobs();
        Ok(request)
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        // noop
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    /// Sends the request and waits for the response: the event is
    /// acknowledged once the server answered with a success status. A
    /// failure is rejected, and retried when it may go away (see [`classify`]).
    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let payload = event.payload;
        log::trace!("Received event (attempt {}): {:?}", event.attempt, payload);
        let mut request = self
            .build_request(payload)
            .await?
            .build()
            .map_err(classify)?;
        // Host only: a path or query may hold a token.
        let mut span = trace::client(request.method().to_string())
            .with("http.request.method", request.method().as_str())
            .with(
                "server.address",
                request.url().host_str().unwrap_or_default(),
            );
        if let Some(port) = request.url().port_or_known_default() {
            span.set("server.port", port);
        }
        let carried = request
            .headers()
            .get(TRACEPARENT)
            .and_then(|v| v.to_str().ok());
        if let Some(Ok(value)) = span.traceparent_over(carried).map(|t| t.parse()) {
            request.headers_mut().insert(TRACEPARENT, value);
        }
        let response = match self.client.execute(request).await {
            Ok(response) => response,
            Err(e) => {
                let e = classify(e);
                span.fail(&e);
                return Err(e);
            }
        };
        span.set("http.response.status_code", response.status().as_u16());
        if let Err(e) = response.error_for_status() {
            let e = classify(e);
            span.fail(&e);
            return Err(e);
        }
        log::trace!("Request sent successfully");
        Ok(())
    }
}

/// Whether a failed request is worth retrying: network errors, timeouts,
/// 408, 429 and 5xx are; an invalid request or another 4xx isn't.
fn classify(err: reqwest::Error) -> SinkError {
    let retry = match err.status() {
        Some(status) => {
            status.is_server_error()
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::REQUEST_TIMEOUT
        }
        None => !err.is_builder(),
    };
    let message = format!("HTTP request failed: {err}");
    if retry {
        SinkError::retryable(message)
    } else {
        SinkError::new(message)
    }
}

/// The W3C Trace Context header.
const TRACEPARENT: &str = "traceparent";

struct ParsedPayload {
    url: String,
    method: Method,
    headers: HashMap<String, Vec<String>>,
    body: Body,
}

/// The request body as the event gave it: `body` (bytes or text; a blob
/// reference too, from an unmapped edge) or `body_blob`, read only when
/// the request is made.
#[derive(Debug, Default)]
enum Body {
    #[default]
    Empty,
    Value(FieldValue),
}

impl Body {
    async fn read(&self, blobs: &Blobs) -> Result<Bytes, SinkError> {
        match self {
            Body::Empty => Ok(Bytes::new()),
            Body::Value(v) => match binary::read(v, blobs).await {
                Ok(data) => Ok(data.map(Bytes::from).unwrap_or_default()),
                Err(e) => Err(blob_error(e)),
            },
        }
    }

    /// The media type of a body that's a blob, if it has one.
    fn blob_content_type(&self) -> Option<&str> {
        match self {
            Body::Value(FieldValue {
                value: Some(Value::BlobRef(r)),
            }) if !r.content_type.is_empty() => Some(&r.content_type),
            _ => None,
        }
    }
}

/// A body that couldn't be read: retried when the hub's connection may
/// bring it, else final.
fn blob_error(e: BinaryError) -> SinkError {
    let message = format!("reading the body: {e}");
    if e.retryable {
        SinkError::retryable(message)
    } else {
        SinkError::new(message)
    }
}

impl ParsedPayload {
    fn parse(payload: PluginPayload) -> Result<Self, SinkError> {
        let mut url = String::new();
        let mut method = Method::GET;
        let mut headers = HashMap::new();
        let mut body = Body::Empty;
        let mut body_blob = Body::Empty;

        payload
            .fields
            .iter()
            .try_for_each(|field| match field.key.as_str() {
                URL_KEY => {
                    url = Self::parse_url(field)?;
                    Ok(())
                }
                METHOD_KEY => {
                    method = Self::parse_method(field)?;
                    Ok(())
                }
                HEADERS_KEY => {
                    headers = Self::parse_headers(field)?;
                    Ok(())
                }
                BODY_KEY => {
                    body = Self::parse_body(field)?;
                    Ok(())
                }
                BODY_BLOB_KEY => {
                    body_blob = Self::parse_body_blob(field)?;
                    Ok(())
                }
                _ => Ok(()),
            })?;
        let body = match (body, body_blob) {
            (Body::Value(_), Body::Value(_)) => {
                return Err(SinkError::new("both body and body_blob are set: send one"));
            }
            (Body::Empty, blob) => blob,
            (body, Body::Empty) => body,
        };

        Ok(Self {
            url,
            method,
            headers,
            body,
        })
    }

    fn parse_url(field: &Field) -> Result<String, SinkError> {
        match &field.value {
            None => Ok("".to_string()),
            Some(value) => match &value.value {
                None => Ok("".to_string()),
                Some(value) => match value {
                    Value::String(uri) => Ok(uri.clone()),
                    _ => Err(SinkError::new("Unsupported URL value type")),
                },
            },
        }
    }

    fn parse_method(field: &Field) -> Result<Method, SinkError> {
        match &field.value {
            None => Ok(Method::GET),
            Some(value) => match &value.value {
                None => Ok(Method::GET),
                Some(value) => match value {
                    Value::String(m) => match m.as_str() {
                        "GET" => Ok(Method::GET),
                        "HEAD" => Ok(Method::HEAD),
                        "POST" => Ok(Method::POST),
                        "PUT" => Ok(Method::PUT),
                        "PATCH" => Ok(Method::PATCH),
                        "DELETE" => Ok(Method::DELETE),
                        "OPTIONS" => Ok(Method::OPTIONS),
                        "CONNECT" => Ok(Method::CONNECT),
                        "TRACE" => Ok(Method::TRACE),
                        _ => Err(SinkError::new("Unsupported method value")),
                    },
                    _ => Err(SinkError::new("Unsupported method value type")),
                },
            },
        }
    }

    fn parse_headers(field: &Field) -> Result<HashMap<String, Vec<String>>, SinkError> {
        let mut headers = HashMap::new();

        match &field.value {
            None => Ok(headers),
            Some(value) => {
                match &value.value {
                    None => Ok(headers),
                    Some(value) => match value {
                        Value::Map(map) => {
                            map.value.iter().try_for_each(|(key, value)| match &value.value {
                                None => Ok(()),
                                Some(value) => match value {
                                    Value::Array(value) => {
                                        let mut array = vec![];
                                        value.value.iter().try_for_each(|item| match &item.value {
                                            None => Ok(()),
                                            Some(value) => match value {
                                                Value::String(s) => {
                                                    array.push(s.clone());
                                                    Ok(())
                                                }
                                                _ => Err(SinkError::new("Unsupported headers value value type"))
                                            }
                                        })?;
                                        headers.insert(key.clone(), array);
                                        Ok(())
                                    }
                                    _ => Err(SinkError::new("Unsupported headers value value type"))
                                }
                            })?;
                            Ok(headers)
                        }
                        _ => Err(SinkError::new("Unsupported headers value type")),
                    },
                }
            }
        }
    }

    /// `body`: bytes or text, or a blob reference (an unmapped edge passes
    /// a producer's blobs as they are).
    fn parse_body(field: &Field) -> Result<Body, SinkError> {
        match &field.value {
            Some(v @ FieldValue { value: Some(value) }) => match value {
                Value::String(_) | Value::Bytes(_) | Value::BlobRef(_) => {
                    Ok(Body::Value(v.clone()))
                }
                _ => Err(SinkError::new("Unsupported body value type")),
            },
            _ => Ok(Body::Empty),
        }
    }

    /// `body_blob`: a blob reference (or bytes, from a producer of bytes).
    fn parse_body_blob(field: &Field) -> Result<Body, SinkError> {
        Self::parse_body(field).map_err(|_| SinkError::new("Unsupported body_blob value type"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::payload::{ArrayValue, FieldValue, MapValue};

    fn field(key: &str, value: Value) -> Field {
        Field {
            key: key.into(),
            value: Some(FieldValue { value: Some(value) }),
        }
    }

    fn string(s: &str) -> Value {
        Value::String(s.into())
    }

    fn read_now(body: &Body) -> Bytes {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(body.read(&Blobs::new()))
            .unwrap()
    }

    fn blob(content_type: &str) -> Value {
        Value::BlobRef(flwrs_plugin::schema::payload::BlobRef {
            id: "b1".into(),
            size: 3,
            content_type: content_type.into(),
            ..Default::default()
        })
    }

    #[test]
    fn takes_the_body_from_either_field_but_not_both() {
        let parse = |fields| ParsedPayload::parse(PluginPayload { fields });
        // body_blob may carry bytes from a producer of bytes.
        let parsed = parse(vec![field(BODY_BLOB_KEY, Value::Bytes(b"abc".to_vec()))]).unwrap();
        assert_eq!(read_now(&parsed.body), Bytes::from_static(b"abc"));
        // A blob reference names its media type.
        let parsed = parse(vec![field(BODY_BLOB_KEY, blob("image/png"))]).unwrap();
        assert_eq!(parsed.body.blob_content_type(), Some("image/png"));
        let parsed = parse(vec![field(BODY_KEY, blob(""))]).unwrap();
        assert_eq!(parsed.body.blob_content_type(), None);
        // Both set: refused for good.
        let both = parse(vec![
            field(BODY_KEY, string("x")),
            field(BODY_BLOB_KEY, blob("")),
        ]);
        assert!(both.is_err_and(|e| !e.retry));
        assert!(parse(vec![field(BODY_BLOB_KEY, Value::Bool(true))]).is_err());
    }

    #[test]
    fn parses_full_payload() {
        let headers = MapValue {
            value: [(
                "accept".to_string(),
                FieldValue {
                    value: Some(Value::Array(ArrayValue {
                        value: vec![
                            FieldValue {
                                value: Some(string("text/plain")),
                            },
                            FieldValue {
                                value: Some(string("application/json")),
                            },
                        ],
                    })),
                },
            )]
            .into(),
        };
        let parsed = ParsedPayload::parse(PluginPayload {
            fields: vec![
                field(URL_KEY, string("http://example.com/x")),
                field(METHOD_KEY, string("POST")),
                field(HEADERS_KEY, Value::Map(headers)),
                field(BODY_KEY, Value::Bytes(b"raw".to_vec())),
                field("ignored", string("whatever")),
            ],
        })
        .unwrap();

        assert_eq!(parsed.url, "http://example.com/x");
        assert_eq!(parsed.method, Method::POST);
        assert_eq!(
            parsed.headers["accept"],
            vec!["text/plain", "application/json"]
        );
        assert_eq!(read_now(&parsed.body), Bytes::from_static(b"raw"));
    }

    #[test]
    fn defaults_to_get_with_empty_body() {
        let parsed = ParsedPayload::parse(PluginPayload {
            fields: vec![field(URL_KEY, string("http://example.com"))],
        })
        .unwrap();
        assert_eq!(parsed.method, Method::GET);
        assert!(read_now(&parsed.body).is_empty());
        assert!(parsed.headers.is_empty());
    }

    #[test]
    fn rejects_bad_values() {
        let bad = |f: Field| ParsedPayload::parse(PluginPayload { fields: vec![f] }).is_err();
        assert!(bad(field(METHOD_KEY, string("FETCH"))));
        assert!(bad(field(URL_KEY, Value::Bool(true))));
        assert!(bad(field(HEADERS_KEY, string("nope"))));
    }
}
