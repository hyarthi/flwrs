//! Per event: the steps' keys and values made from the payload, the batch
//! applied by the backend (atomically; the event's id as its idempotency
//! key), the results added to the payload as the out schema says.

use crate::settings::{By, Encoding, OnStopped, Settings, Source, StepOp};
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::{FieldDefinition, PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::kv::{KvBackend, Number, Op, Step, StepResult};
use flwrs_types::value::{Value, coerce_payload, from_json};
use serde_json::Value as Json;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Out(PluginPayload),
    /// Left out (`on_stopped: drop`): why.
    Dropped(String),
    /// Refused: why, and whether a redelivery may work.
    Refused {
        message: String,
        retry: bool,
    },
}

pub struct Engine {
    kv: Box<dyn KvBackend>,
    settings: Settings,
    output: SchemaDefinition,
    /// Each step's output field, as the out schema has it.
    defs: Vec<Option<FieldDefinition>>,
    drops: Drops,
}

/// Drops are logged at most once a minute.
struct Drops {
    last: Option<Instant>,
    since: u64,
}

impl Engine {
    pub fn new(kv: Box<dyn KvBackend>, settings: Settings, output: SchemaDefinition) -> Engine {
        let defs = settings
            .steps
            .iter()
            .map(|s| {
                s.output
                    .as_ref()
                    .and_then(|o| output.fields.iter().find(|f| &f.key == o).cloned())
            })
            .collect();
        Engine {
            kv,
            settings,
            output,
            defs,
            drops: Drops {
                last: None,
                since: 0,
            },
        }
    }

    pub fn describe(&self) -> String {
        self.kv.describe()
    }

    /// [`process`](Self::process) for an event of `slot` (a keyed node's
    /// partition, a partitioned scene's slot): the server's store is asked
    /// in that slot.
    pub fn process_in(&mut self, payload: Value, event_id: &str, slot: Option<u32>) -> Outcome {
        self.kv.set_slot(slot);
        self.process(payload, event_id)
    }

    pub fn process(&mut self, payload: Value, event_id: &str) -> Outcome {
        let (steps, stopped) = match self.steps(&payload, event_id) {
            Ok(steps) => (steps, None),
            Err(why) => (vec![], Some(why)),
        };
        let mut fields: Vec<(String, Value)> = vec![];
        let stopped = match stopped {
            Some(why) => Some(why),
            None => {
                let id = (!event_id.is_empty()).then_some(event_id);
                let applied = trace::client("apply")
                    .with("db.system.name", self.settings.backend.type_name())
                    .with("db.operation.batch.size", steps.len())
                    .run_sync(|| {
                        self.kv.apply(
                            &self.settings.namespace,
                            id,
                            self.settings.applied_window,
                            &steps,
                        )
                    });
                let results = match applied {
                    Ok(r) => r,
                    Err(e) => {
                        return Outcome::Refused {
                            message: e.message,
                            retry: e.retryable,
                        };
                    }
                };
                self.outputs(results, &mut fields)
            }
        };
        if let Some(why) = &stopped {
            match self.settings.on_stopped {
                OnStopped::Nack => {
                    return Outcome::Refused {
                        message: why.clone(),
                        retry: false,
                    };
                }
                OnStopped::Drop => {
                    self.drops.since += 1;
                    if self
                        .drops
                        .last
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
                    {
                        log::warn!("{} event(s) dropped; the last: {why}", self.drops.since);
                        self.drops = Drops {
                            last: Some(Instant::now()),
                            since: 0,
                        };
                    }
                    return Outcome::Dropped(why.clone());
                }
                OnStopped::Emit => {
                    fields.push((
                        self.settings.error_field.clone(),
                        Value::String(why.clone()),
                    ));
                }
            }
        }
        let Value::Object(mut out) = payload else {
            return Outcome::Refused {
                message: "the payload isn't an object".into(),
                retry: false,
            };
        };
        for (key, value) in fields {
            match out.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = value,
                None => out.push((key, value)),
            }
        }
        match coerce_payload(Value::Object(out), &self.output).and_then(Value::into_payload) {
            Ok(p) => Outcome::Out(p),
            Err(e) => Outcome::Refused {
                message: format!("the output doesn't fit the out schema: {e}"),
                retry: false,
            },
        }
    }

    /// The batch for one event, or why it can't be made.
    fn steps(&self, payload: &Value, event_id: &str) -> Result<Vec<Step>, String> {
        let mut steps = Vec::with_capacity(self.settings.steps.len());
        for spec in &self.settings.steps {
            let key = spec.key.render(payload, event_id)?;
            let op = match &spec.op {
                StepOp::Get { required, .. } => Op::Get {
                    required: *required,
                },
                StepOp::Delete => Op::Delete,
                StepOp::Exists => Op::Exists,
                StepOp::Set {
                    source,
                    encoding,
                    ttl,
                    when,
                } => Op::Set {
                    value: match source {
                        Source::Value(v) => encode_json(v, *encoding),
                        Source::Payload => flwrs_types::json::encode(payload)?.into_bytes(),
                        Source::Field(path) => match path.get(payload) {
                            None | Some(Value::Null) => {
                                return Err(format!("{key}: the event has no {path}"));
                            }
                            Some(v) => {
                                encode(v, *encoding).map_err(|e| format!("{key}: {path}: {e}"))?
                            }
                        },
                    },
                    ttl: *ttl,
                    when: *when,
                },
                StepOp::Incr { by, float, ttl } => Op::Incr {
                    by: match by {
                        By::Int(n) => Number::Int(*n),
                        By::Float(f) => Number::Float(*f),
                        By::Field(path) => match path.get(payload) {
                            None | Some(Value::Null) => {
                                return Err(format!("{key}: the event has no {path}"));
                            }
                            Some(v) => number(v, *float).ok_or_else(|| {
                                format!(
                                    "{key}: {path} isn't {}",
                                    if *float { "a number" } else { "an integer" }
                                )
                            })?,
                        },
                    },
                    ttl: *ttl,
                },
            };
            steps.push(Step { key, op });
        }
        Ok(steps)
    }

    /// The results as output fields; why the batch stopped, if it did.
    fn outputs(
        &self,
        results: Vec<StepResult>,
        fields: &mut Vec<(String, Value)>,
    ) -> Option<String> {
        for ((spec, def), result) in self.settings.steps.iter().zip(&self.defs).zip(results) {
            let value = match result {
                StepResult::Stopped(why) => return Some(why),
                StepResult::Done(b) => Value::Bool(b),
                StepResult::Number(Number::Int(n)) => Value::I64(n),
                StepResult::Number(Number::Float(f)) => Value::F64(f),
                StepResult::Value(None) => match &spec.op {
                    StepOp::Get {
                        default: Some(d), ..
                    } => from_json(d, def.as_ref()).unwrap_or(Value::Null),
                    _ => Value::Null,
                },
                StepResult::Value(Some(bytes)) => match &spec.op {
                    StepOp::Get { encoding, .. } => match decode(&bytes, *encoding, def.as_ref()) {
                        Ok(v) => v,
                        Err(e) => {
                            return Some(format!(
                                "{}: {e}",
                                spec.output.as_deref().unwrap_or("value")
                            ));
                        }
                    },
                    _ => Value::Null,
                },
            };
            if let Some(name) = &spec.output {
                fields.push((name.clone(), value));
            }
        }
        None
    }
}

fn encode_json(v: &Json, encoding: Encoding) -> Vec<u8> {
    match (encoding, v) {
        (Encoding::String, Json::String(s)) => s.as_bytes().to_vec(),
        (Encoding::Integer | Encoding::Number, Json::Number(n)) => n.to_string().into_bytes(),
        _ => v.to_string().into_bytes(),
    }
}

fn encode(v: &Value, encoding: Encoding) -> Result<Vec<u8>, String> {
    Ok(match encoding {
        Encoding::Json => flwrs_types::json::encode(v)?.into_bytes(),
        Encoding::String => match v {
            Value::String(s) => s.clone().into_bytes(),
            other => return Err(format!("a {}, not text", other.type_name())),
        },
        Encoding::Bytes => match v {
            Value::Bytes(b) => b.clone(),
            other => return Err(format!("a {}, not bytes", other.type_name())),
        },
        Encoding::Integer => number(v, false)
            .ok_or("not an integer")?
            .text()
            .into_bytes(),
        Encoding::Number => number(v, true).ok_or("not a number")?.text().into_bytes(),
    })
}

/// A payload value as a number (`float`: any number; else an integer).
fn number(v: &Value, float: bool) -> Option<Number> {
    let int = |n: i64| {
        Some(if float {
            Number::Float(n as f64)
        } else {
            Number::Int(n)
        })
    };
    match v {
        Value::I32(n) => int(i64::from(*n)),
        Value::I64(n) => int(*n),
        Value::U32(n) => int(i64::from(*n)),
        Value::U64(n) => int(i64::try_from(*n).ok()?),
        Value::F32(f) if float => Some(Number::Float(f64::from(*f))),
        Value::F64(f) if float => Some(Number::Float(*f)),
        _ => None,
    }
}

fn decode(
    bytes: &[u8],
    encoding: Encoding,
    def: Option<&FieldDefinition>,
) -> Result<Value, String> {
    let text = || std::str::from_utf8(bytes).map_err(|_| "not UTF-8 text".to_string());
    Ok(match encoding {
        Encoding::Json => flwrs_types::json::decode(bytes, def)?,
        Encoding::String => Value::String(text()?.to_string()),
        Encoding::Bytes => Value::Bytes(bytes.to_vec()),
        Encoding::Integer => Value::I64(text()?.trim().parse().map_err(|_| "not an integer")?),
        Encoding::Number => Value::F64(text()?.trim().parse().map_err(|_| "not a number")?),
    })
}

#[cfg(test)]
mod tests;
