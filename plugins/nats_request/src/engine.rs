//! An event → a request → its reply as the output. Failures worth trying
//! again (no responders, no reply in time, not connected) are NACKed
//! retryably whatever `on_error` says; the others (a service's error, a
//! subject outside `allowed_subjects`, data a codec refuses) go by
//! `on_error`.

use crate::schema::{DATA, Schemas};
use crate::settings::{OnError, Settings};
use flwrs_codec::engine::Engine as Codec;
use flwrs_codec::formats::Failure as CodecFailure;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::nats::async_nats::{self, HeaderMap};
use flwrs_plugin_kit::nats::request::{self, Failure};
use flwrs_plugin_kit::nats::subject::{self, Allowed};
use flwrs_plugin_kit::nats::values::{headers_from, headers_value, now_value};
use flwrs_types::value::{Value, coerce_payload};

/// What an event came to.
#[derive(Debug)]
pub enum Outcome {
    Out(Vec<PluginPayload>),
    Dropped(String),
    Refused { message: String, retry: bool },
}

pub struct Engine {
    settings: Settings,
    client: async_nats::Client,
    allowed: Allowed,
    request_codec: Option<Codec>,
    reply_codec: Option<Codec>,
    out: SchemaDefinition,
}

fn field<'a>(fields: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .filter(|v| **v != Value::Null)
}

impl Engine {
    /// The engine for checked settings and their schemas (uploads in `dir`),
    /// on `client`.
    pub fn new(
        settings: Settings,
        schemas: &Schemas,
        dir: &std::path::Path,
        client: async_nats::Client,
    ) -> Result<Engine, Vec<String>> {
        let allowed = Allowed::new(&settings.allowed_subjects)?;
        let request_codec = match crate::schema::request_codec(&settings, dir)? {
            Some(c) => {
                Some(Codec::new(c, &schemas.input, schemas.request.clone()).map_err(|e| vec![e])?)
            }
            None => None,
        };
        let reply_codec = match crate::schema::reply_codec(&settings, dir)? {
            Some(c) => {
                Some(Codec::new(c, &schemas.reply, schemas.decoded.clone()).map_err(|e| vec![e])?)
            }
            None => None,
        };
        Ok(Engine {
            settings,
            client,
            allowed,
            request_codec,
            reply_codec,
            out: schemas.out.clone(),
        })
    }

    /// A failure that isn't worth trying again, by `on_error`; `kept`: the
    /// event's kept fields and subject, for an emitted error.
    fn failed(&self, message: String, retry: bool, kept: Vec<(String, Value)>) -> Outcome {
        match self.settings.on_error {
            OnError::Nack => Outcome::Refused { message, retry },
            OnError::Drop => {
                log::debug!("dropped: {message}");
                Outcome::Dropped(message)
            }
            OnError::Emit => {
                let mut fields = kept;
                fields.push((self.settings.error_field.clone(), Value::String(message)));
                match coerce_payload(Value::Object(fields), &self.out).and_then(Value::into_payload)
                {
                    Ok(p) => Outcome::Out(vec![p]),
                    Err(e) => Outcome::Refused {
                        message: e,
                        retry: false,
                    },
                }
            }
        }
    }

    /// The subject: the event's (within `allowed_subjects`), else the
    /// setting's.
    fn subject(&self, event: Option<&Value>) -> Result<String, String> {
        match event {
            Some(Value::String(s)) if !s.is_empty() => {
                if self.allowed.is_empty() {
                    return Err(format!(
                        "the event names subject {s:?}, but events may name their subject only within allowed_subjects, and none are set"
                    ));
                }
                subject::check(s, false)?;
                self.allowed.admit(s)?;
                Ok(s.clone())
            }
            _ => self
                .settings
                .subject
                .clone()
                .ok_or_else(|| "the event names no subject, and the node has none".into()),
        }
    }

    pub async fn process(&self, payload: &PluginPayload) -> Outcome {
        let Value::Object(input) = Value::from_payload(payload) else {
            unreachable!("a payload is an object")
        };
        let kept: Vec<(String, Value)> = self
            .settings
            .keep
            .iter()
            .map(|f| {
                (
                    f.key.clone(),
                    field(&input, &f.key).cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        let subject = match self.subject(field(&input, "subject")) {
            Ok(s) => s,
            Err(e) => return self.failed(e, false, kept),
        };
        let mut with_subject = kept.clone();
        with_subject.push(("subject".into(), Value::String(subject.clone())));
        // The request's fields, encoded by the request codec if set.
        let message = match &self.request_codec {
            None => input,
            Some(codec) => match codec.process(payload) {
                Ok(mut outcome) => {
                    if let Some(why) = outcome.dropped.into_iter().next() {
                        return self.failed(format!("request_codec: {why}"), false, with_subject);
                    }
                    if outcome.outputs.len() != 1 {
                        let n = outcome.outputs.len();
                        return self.failed(
                            format!("request_codec: {n} messages, not one"),
                            false,
                            with_subject,
                        );
                    }
                    match Value::from_payload(&outcome.outputs.remove(0)) {
                        Value::Object(fields) => fields,
                        _ => unreachable!("a payload is an object"),
                    }
                }
                Err(CodecFailure {
                    message,
                    retry: true,
                }) => {
                    return Outcome::Refused {
                        message: format!("request_codec: {message}"),
                        retry: true,
                    };
                }
                Err(CodecFailure { message, .. }) => {
                    return self.failed(format!("request_codec: {message}"), false, with_subject);
                }
            },
        };
        let mut headers: HeaderMap = self.settings.headers.clone();
        if let Some(h) = field(&message, "headers")
            && let Err(e) = headers_from(h, &mut headers)
        {
            return self.failed(e, false, with_subject);
        }
        let data = match field(&message, DATA) {
            None => vec![],
            Some(Value::Bytes(b)) => b.clone(),
            Some(Value::String(s)) => s.clone().into_bytes(),
            Some(other) => {
                return self.failed(
                    format!("data must be bytes or a string, not {}", other.type_name()),
                    false,
                    with_subject,
                );
            }
        };
        let reply = match request::request(
            &self.client,
            subject,
            headers,
            data,
            self.settings.request_timeout,
        )
        .await
        {
            Ok(reply) => reply,
            Err(Failure {
                message,
                retry: true,
                service_error: false,
            }) => {
                return Outcome::Refused {
                    message,
                    retry: true,
                };
            }
            Err(Failure {
                message,
                service_error,
                ..
            }) => return self.failed(message, service_error, with_subject),
        };
        let mut fields = with_subject.clone();
        fields.push(("headers".into(), headers_value(reply.headers.as_ref())));
        fields.push(("receive_time".into(), now_value()));
        fields.push((
            DATA.into(),
            match self.settings.as_text {
                true => Value::String(String::from_utf8_lossy(&reply.payload).into_owned()),
                false => Value::Bytes(reply.payload.to_vec()),
            },
        ));
        match &self.reply_codec {
            None => match coerce_payload(Value::Object(fields), &self.out)
                .and_then(Value::into_payload)
            {
                Ok(p) => Outcome::Out(vec![p]),
                Err(e) => self.failed(e, false, with_subject),
            },
            Some(codec) => {
                let encoded = match Value::Object(fields).into_payload() {
                    Ok(p) => p,
                    Err(e) => return self.failed(e, false, with_subject),
                };
                match codec.process(&encoded) {
                    Ok(outcome) => {
                        for why in &outcome.dropped {
                            log::warn!("a reply's record dropped: {why}");
                        }
                        Outcome::Out(outcome.outputs)
                    }
                    Err(CodecFailure {
                        message,
                        retry: true,
                    }) => Outcome::Refused {
                        message: format!("codec: {message}"),
                        retry: true,
                    },
                    Err(CodecFailure { message, .. }) => {
                        self.failed(format!("codec: {message}"), false, with_subject)
                    }
                }
            }
        }
    }
}
