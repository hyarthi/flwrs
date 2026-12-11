//! Runs the steps on each event.

use crate::ops::{self, AEAD_KEY_BYTES, Encoding};
use crate::settings::{Action, Input, Keys, OnError, OnInvalid, Part, Settings, Step};
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_types::value::{self, Value};
use std::borrow::Cow;
use std::collections::BTreeSet;

/// What became of an event.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Out(PluginPayload),
    /// Left out (a WARN with the reason).
    Dropped(String),
    /// Refused: a final NACK with the reason.
    Refused(String),
}

/// Why a step stopped.
enum Stop {
    /// A failure: `on_error` decides.
    Failed(String),
    /// A signature that doesn't match: the step's `on_invalid` decides.
    Invalid(String, OnInvalid),
}

pub struct Engine {
    steps: Vec<Step>,
    keys: Keys,
    on_error: OnError,
    error_field: String,
    max_output_bytes: usize,
    output: SchemaDefinition,
    /// The fields the steps write: left out of an error output.
    written: BTreeSet<String>,
}

impl Engine {
    /// Checks that the keys the steps name are there and fit.
    pub fn new(settings: Settings, output: SchemaDefinition) -> Result<Self, Vec<String>> {
        let keys = settings.keys.clone().unwrap_or_default();
        let mut problems = vec![];
        for (i, step) in settings.steps.iter().enumerate() {
            let label = step.label(i);
            for id in step.key_ids() {
                match keys.0.get(id) {
                    None => problems.push(format!("{label}: no key {id:?} in keys")),
                    Some(k) if step.uses_aead() && k.len() != AEAD_KEY_BYTES => {
                        problems.push(format!(
                            "{label}: key {id:?} is {} bytes; {AEAD_KEY_BYTES} are needed",
                            k.len()
                        ))
                    }
                    Some(_) => {}
                }
            }
            if step.uses_keys() && step.key_ids().is_empty() {
                let usable = keys
                    .0
                    .values()
                    .any(|k| !step.uses_aead() || k.len() == AEAD_KEY_BYTES);
                if !usable {
                    problems.push(match step.uses_aead() {
                        true => format!("{label}: no {AEAD_KEY_BYTES}-byte key in keys"),
                        false => format!("{label}: no keys"),
                    });
                }
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        let written = settings
            .steps
            .iter()
            .filter_map(|s| s.output.clone())
            .collect();
        Ok(Self {
            steps: settings.steps,
            keys,
            on_error: settings.on_error,
            error_field: settings.error_field,
            max_output_bytes: settings.max_output_bytes,
            output,
            written,
        })
    }

    pub fn process(&self, payload: &PluginPayload) -> Outcome {
        let input = Value::from_payload(payload);
        let mut current = input.clone();
        for (i, step) in self.steps.iter().enumerate() {
            match self.run(step, &mut current) {
                Ok(()) => {}
                Err(Stop::Invalid(why, OnInvalid::Drop)) => {
                    return Outcome::Dropped(format!("{}: {why}", step.label(i)));
                }
                Err(Stop::Invalid(why, _)) => {
                    return Outcome::Refused(format!("{}: {why}", step.label(i)));
                }
                Err(Stop::Failed(why)) => {
                    let why = format!("{}: {why}", step.label(i));
                    return match self.on_error {
                        OnError::Nack => Outcome::Refused(why),
                        OnError::Drop => Outcome::Dropped(why),
                        OnError::Emit => self.shaped(self.error_output(input, why)),
                    };
                }
            }
        }
        self.shaped(current)
    }

    /// The input without the fields the steps write, and the message.
    fn error_output(&self, input: Value, why: String) -> Value {
        let Value::Object(fields) = input else {
            unreachable!("payloads are objects")
        };
        let mut fields: Vec<_> = fields
            .into_iter()
            .filter(|(k, _)| !self.written.contains(k) && *k != self.error_field)
            .collect();
        fields.push((self.error_field.clone(), Value::String(why)));
        Value::Object(fields)
    }

    fn shaped(&self, value: Value) -> Outcome {
        match value::coerce_payload(value, &self.output).and_then(Value::into_payload) {
            Ok(p) => Outcome::Out(p),
            Err(e) => Outcome::Refused(format!("the output doesn't fit the out schema: {e}")),
        }
    }

    fn run(&self, step: &Step, current: &mut Value) -> Result<(), Stop> {
        let failed = Stop::Failed;
        // The input; a missing (or null) single input writes null.
        let single = |current: &Value| -> Result<Option<Vec<u8>>, Stop> {
            match &step.input[..] {
                [Part::Value(input)] => match read(input, current).map_err(failed)? {
                    None => Ok(None),
                    Some(bytes) => Ok(Some(bytes.into_owned())),
                },
                parts => joined(parts, current).map(Some).map_err(failed),
            }
        };
        let result: Option<Value> = match &step.action {
            Action::Hash { algorithm } => single(current)?.map(|data| {
                let (bytes, number) = ops::hash(*algorithm, &data);
                match (step.encoding, number) {
                    (Encoding::Number, Some(n)) if algorithm.number_bits() == Some(32) => {
                        Value::U32(n as u32)
                    }
                    (Encoding::Number, Some(n)) => Value::U64(n),
                    (e, _) => written(e, bytes, ""),
                }
            }),
            Action::Hmac {
                algorithm,
                key,
                prefix,
            } => single(current)?.map(|message| {
                written(
                    step.encoding,
                    ops::hmac_sign(*algorithm, &self.keys.0[key], &message),
                    prefix,
                )
            }),
            Action::Verify {
                algorithm,
                signature,
                keys,
                prefix,
                on_invalid,
            } => {
                let invalid = |why: &str| Stop::Invalid(why.to_string(), *on_invalid);
                let message = single(current)?.unwrap_or_default();
                let verdict = match signature.get(current) {
                    None | Some(Value::Null) => Err("no signature".to_string()),
                    Some(given) => {
                        let given = bytes_of(given).map_err(failed)?;
                        let given = match given.strip_prefix(prefix.as_bytes()) {
                            Some(rest) => Ok(rest),
                            None => Err(format!("the signature doesn't start with {prefix:?}")),
                        };
                        given.and_then(|g| step.encoding.decode(g)).map(|tag| {
                            self.candidates(keys.as_deref(), false)
                                .any(|key| ops::hmac_verify(*algorithm, key, &message, &tag))
                        })
                    }
                };
                match verdict {
                    Ok(true) => Some(Value::Bool(true)),
                    Ok(false) if *on_invalid == OnInvalid::Flag => Some(Value::Bool(false)),
                    Ok(false) => return Err(invalid("the signature doesn't match")),
                    Err(_) if *on_invalid == OnInvalid::Flag => Some(Value::Bool(false)),
                    Err(why) => return Err(invalid(&why)),
                }
            }
            Action::Encrypt {
                algorithm,
                key,
                aad,
            } => match single(current)? {
                None => None,
                Some(plain) => {
                    let aad = joined(aad, current).map_err(failed)?;
                    let sealed = ops::encrypt(*algorithm, &self.keys.0[key], &plain, &aad)
                        .map_err(failed)?;
                    Some(written(step.encoding, sealed, ""))
                }
            },
            Action::Decrypt {
                algorithm,
                keys,
                aad,
            } => match single(current)? {
                None => None,
                Some(text) => {
                    let sealed = step.encoding.decode(&text).map_err(failed)?;
                    let aad = joined(aad, current).map_err(failed)?;
                    let mut plain = None;
                    for key in self.candidates(keys.as_deref(), true) {
                        if let Some(p) =
                            ops::decrypt(*algorithm, key, &sealed, &aad).map_err(failed)?
                        {
                            plain = Some(p);
                            break;
                        }
                    }
                    let plain = plain.ok_or_else(|| {
                        failed("can't be decrypted with the node's keys (another key, or the data or its associated data changed)".into())
                    })?;
                    Some(self.read_back(plain, step.as_text)?)
                }
            },
            Action::Compress { algorithm, level } => match single(current)? {
                None => None,
                Some(data) => {
                    let packed = ops::compress(*algorithm, *level, &data).map_err(failed)?;
                    Some(written(step.encoding, packed, ""))
                }
            },
            Action::Decompress { algorithm } => match single(current)? {
                None => None,
                Some(text) => {
                    let packed = step.encoding.decode(&text).map_err(failed)?;
                    let data = ops::decompress(*algorithm, &packed, self.max_output_bytes)
                        .map_err(failed)?;
                    Some(self.read_back(data, step.as_text)?)
                }
            },
            Action::Encode => single(current)?.map(|data| written(step.encoding, data, "")),
            Action::Decode => match single(current)? {
                None => None,
                Some(text) => {
                    let data = step.encoding.decode(&text).map_err(failed)?;
                    Some(self.read_back(data, step.as_text)?)
                }
            },
        };
        if let Some(output) = &step.output {
            set(current, output, result.unwrap_or(Value::Null));
        }
        Ok(())
    }

    /// The keys a step may use: the named ones, else every key (32-byte ones
    /// for ciphers).
    fn candidates<'a>(
        &'a self,
        named: Option<&'a [String]>,
        aead: bool,
    ) -> Box<dyn Iterator<Item = &'a [u8]> + 'a> {
        match named {
            Some(ids) => Box::new(ids.iter().map(|id| self.keys.0[id].as_slice())),
            None => Box::new(
                self.keys
                    .0
                    .values()
                    .filter(move |k| !aead || k.len() == AEAD_KEY_BYTES)
                    .map(Vec::as_slice),
            ),
        }
    }

    /// Bytes a reading op produced: BYTES, or UTF-8 text.
    fn read_back(&self, data: Vec<u8>, as_text: bool) -> Result<Value, Stop> {
        if data.len() > self.max_output_bytes {
            return Err(Stop::Failed(format!(
                "the result is more than {} bytes (max_output_bytes)",
                self.max_output_bytes
            )));
        }
        if as_text {
            String::from_utf8(data)
                .map(Value::String)
                .map_err(|_| Stop::Failed("the result isn't UTF-8 text (as_text)".into()))
        } else {
            Ok(Value::Bytes(data))
        }
    }
}

/// Bytes written in an encoding (text ones with a prefix).
fn written(encoding: Encoding, bytes: Vec<u8>, prefix: &str) -> Value {
    match encoding.encode(&bytes) {
        Some(text) => Value::String(format!("{prefix}{text}")),
        None => Value::Bytes(bytes),
    }
}

/// A value's bytes: BYTES as they are, STRING as UTF-8, anything else as its
/// JSON text.
fn bytes_of(value: &Value) -> Result<Cow<'_, [u8]>, String> {
    match value {
        Value::Bytes(b) => Ok(Cow::Borrowed(b)),
        Value::String(s) => Ok(Cow::Borrowed(s.as_bytes())),
        other => flwrs_types::json::encode(other).map(|t| Cow::Owned(t.into_bytes())),
    }
}

/// An input's bytes; `None` when the field is missing or null.
fn read<'a>(input: &Input, current: &'a Value) -> Result<Option<Cow<'a, [u8]>>, String> {
    match input {
        Input::Whole => bytes_of(current).map(|b| Some(Cow::Owned(b.into_owned()))),
        Input::Path(path) => match path.get(current) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => bytes_of(v).map(Some),
        },
    }
}

/// Parts joined (a missing field is an error: a signed message must be
/// whole).
fn joined(parts: &[Part], current: &Value) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    for part in parts {
        match part {
            Part::Text(t) => out.extend_from_slice(t.as_bytes()),
            Part::Value(input) => match read(input, current)? {
                Some(bytes) => out.extend_from_slice(&bytes),
                None => return Err(format!("{input}: missing")),
            },
        }
    }
    Ok(out)
}

/// A top-level field set in place, or added.
fn set(current: &mut Value, key: &str, value: Value) {
    let Value::Object(fields) = current else {
        unreachable!("payloads are objects")
    };
    match fields.iter_mut().find(|(k, _)| k == key) {
        Some((_, v)) => *v = value,
        None => fields.push((key.to_string(), value)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configure;
    use crate::settings::Form;
    use base64::Engine as _;
    use serde_json::{Value as Json, json};

    /// An engine as the plugin builds one: configured, then the keys given.
    fn engine(args: Json) -> Engine {
        let mut configured = args.clone();
        if let Some(o) = configured.as_object_mut() {
            o.remove("keys");
        }
        let (values, _) = configure::configure(&configured).unwrap();
        let mut args = args;
        args["schemas"] = values["schemas"].clone();
        let settings = Form::parse(&args).unwrap().check().unwrap();
        let output = settings.schemas.clone().unwrap().1;
        Engine::new(settings, output).unwrap()
    }

    fn payload(json: Json) -> PluginPayload {
        let Json::Object(map) = json else { panic!() };
        Value::Object(
            map.into_iter()
                .map(|(k, v)| {
                    let v = match v {
                        Json::String(s) if k == "data" => Value::Bytes(s.into_bytes()),
                        other => value::from_json(&other, None).unwrap(),
                    };
                    (k, v)
                })
                .collect(),
        )
        .into_payload()
        .unwrap()
    }

    fn out(outcome: Outcome) -> Json {
        match outcome {
            Outcome::Out(p) => flwrs_types::json::to_json(&Value::from_payload(&p)).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    fn b64(s: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(s).unwrap()
    }

    #[test]
    fn verifies_a_github_style_webhook() {
        let e = engine(json!({
            "in_schema": {"fields": [
                {"key": "data", "type": "BYTES"},
                {"key": "headers", "type": "MAP", "nested_type_definition": {"type": "STRING"}}
            ]},
            "steps": [{"op": "verify", "input": "data", "signature": "headers[\"x-hub-signature-256\"]",
                       "prefix": "sha256="}],
            "keys": {"old": "It's a Secret to Everybody", "new": "another"}
        }));
        // GitHub's documented example.
        let good = payload(json!({"data": "Hello, World!", "headers": {
            "x-hub-signature-256": "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17"}}));
        assert_eq!(
            out(e.process(&good))["data"],
            json!(base64::engine::general_purpose::STANDARD.encode("Hello, World!"))
        );
        let bad = payload(json!({"data": "Hello, World?", "headers": {
            "x-hub-signature-256": "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17"}}));
        assert_eq!(
            e.process(&bad),
            Outcome::Dropped("steps[0] (verify): the signature doesn't match".into())
        );
        let none = payload(json!({"data": "x", "headers": {}}));
        assert_eq!(
            e.process(&none),
            Outcome::Dropped("steps[0] (verify): no signature".into())
        );
    }

    #[test]
    fn signs_slack_style_and_flags() {
        let in_schema = json!({"fields": [
            {"key": "data", "type": "BYTES"},
            {"key": "ts", "type": "STRING"},
            {"key": "sig", "type": "STRING"}
        ]});
        let message = json!([{"text": "v0:"}, {"field": "ts"}, {"text": ":"}, {"field": "data"}]);
        let sign = engine(json!({
            "in_schema": in_schema,
            "steps": [{"op": "hmac", "message": message, "key": "slack", "prefix": "v0=", "output": "sig"}],
            "keys": {"slack": "8f742231b10e8888abcd99yyyzzz85a5"}
        }));
        // Slack's documented example.
        let body = "token=xyzz0WbapA4vBCDEFasx0q6G&team_id=T1DC2JH3J&team_domain=testteamnow&channel_id=G8PSS9T3V&channel_name=foobar&user_id=U2CERLKJA&user_name=roadrunner&command=%2Fwebhook-collect&text=&response_url=https%3A%2F%2Fhooks.slack.com%2Fcommands%2FT1DC2JH3J%2F397700885554%2F96rGlfmibIGlgcZRskXaIFfN&trigger_id=398738663015.47445629121.803a0bc887a14d10d2c447fce8b6703c";
        let signed = out(sign.process(&payload(json!({"data": body, "ts": "1531420618"}))));
        assert_eq!(
            signed["sig"],
            "v0=a2114d57b48eac39b9ad189dd8316235a7b4a8d21a10bd27519666489c69b503"
        );
        let verify = engine(json!({
            "in_schema": in_schema,
            "steps": [{"op": "verify", "message": message, "signature": "sig", "prefix": "v0=",
                       "on_invalid": "flag"}],
            "keys": {"slack": "8f742231b10e8888abcd99yyyzzz85a5"}
        }));
        let good = payload(json!({"data": body, "ts": "1531420618", "sig": signed["sig"]}));
        assert_eq!(out(verify.process(&good))["valid"], true);
        let late = payload(json!({"data": body, "ts": "1531420619", "sig": signed["sig"]}));
        assert_eq!(out(verify.process(&late))["valid"], false);
    }

    #[test]
    fn encrypts_compresses_and_back() {
        let key = json!({"base64": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8="});
        let forward = engine(json!({
            "in_schema": {"fields": [{"key": "data", "type": "BYTES"}, {"key": "id", "type": "STRING"}]},
            "steps": [
                {"op": "compress", "input": "data", "algorithm": "zstd"},
                {"op": "encrypt", "input": "data", "key": "k1", "aad": [{"field": "id"}], "encoding": "base64"}
            ],
            "keys": {"k1": key}
        }));
        let text = "a long text, again and again, ".repeat(50);
        let sealed = out(forward.process(&payload(json!({"data": text, "id": "e-1"}))));
        let backward_args = |aad: &str| {
            json!({
                "in_schema": {"fields": [{"key": "data", "type": "STRING"}, {"key": "id", "type": "STRING"}]},
                "steps": [
                    {"op": "decrypt", "input": "data", "aad": [{"field": "id"}], "encoding": "base64"},
                    {"op": "decompress", "input": "data", "algorithm": "zstd", "as_text": true}
                ],
                "keys": {"other": {"hex": "00".repeat(32)}, "k1": key, "hmac-only": "short"},
                "on_error": aad
            })
        };
        let back = engine(backward_args("nack"));
        let opened = out(back.process(&payload(json!({"data": sealed["data"], "id": "e-1"}))));
        assert_eq!(opened["data"], text);
        // Another id: the associated data doesn't match.
        let e = back.process(&payload(json!({"data": sealed["data"], "id": "e-2"})));
        let Outcome::Refused(why) = e else {
            panic!("{e:?}")
        };
        assert!(
            why.starts_with("steps[0] (decrypt): can't be decrypted"),
            "{why}"
        );
        // Emitted as an error: the written fields left out.
        let emit = engine(backward_args("emit"));
        let failed = out(emit.process(&payload(json!({"data": "bm9wZQ==", "id": "e-1"}))));
        assert_eq!(failed["data"], Json::Null);
        assert_eq!(failed["id"], "e-1");
        assert!(
            failed["error"].as_str().unwrap().contains("too short"),
            "{failed}"
        );
        assert_eq!(b64("bm9wZQ=="), b"nope");
    }

    #[test]
    fn hashes_and_encodings() {
        let e = engine(json!({
            "in_schema": {"fields": [{"key": "data", "type": "BYTES"}, {"key": "n", "type": "I64"}]},
            "steps": [
                {"op": "hash", "input": "data", "output": "sha", "encoding": "base64url"},
                {"op": "hash", "input": "data", "output": "crc", "algorithm": "crc32", "encoding": "number"},
                {"op": "hash", "input": "n", "output": "of_n", "algorithm": "xxh3_64"},
                {"op": "hash", "input": ".", "output": "whole", "algorithm": "sha256"},
                {"op": "encode", "input": "data", "encoding": "hex"},
                {"op": "decode", "input": "data", "output": "again", "encoding": "hex", "as_text": true}
            ]
        }));
        let o = out(e.process(&payload(json!({"data": "123456789", "n": 42}))));
        assert_eq!(o["sha"], "FeKw08M4keuw8e9gnsQZQgwg4yDOlMZfvIwzEkSOsiU");
        assert_eq!(o["crc"], 0xcbf43926u32);
        assert_eq!(
            o["of_n"],
            hex::encode(twox_hash::XxHash3_64::oneshot(b"42").to_be_bytes())
        );
        assert_eq!(o["data"], "313233343536373839");
        assert_eq!(o["again"], "123456789");
        // The whole payload as the steps left it (its JSON text): it changes
        // with any field.
        let whole = o["whole"].as_str().unwrap().to_string();
        assert_eq!(whole.len(), 64);
        let other = out(e.process(&payload(json!({"data": "123456789", "n": 43}))));
        assert_ne!(other["whole"], whole);
        assert_eq!(
            out(e.process(&payload(json!({"data": "123456789", "n": 42}))))["whole"],
            whole
        );
        // A missing input writes null.
        let o = out(e.process(&payload(json!({"n": 1}))));
        assert_eq!(o["sha"], Json::Null);
    }

    #[test]
    fn bombs_and_missing_keys_are_refused() {
        let e = engine(json!({
            "steps": [{"op": "decompress", "input": "data"}],
            "max_output_bytes": 1000
        }));
        let bomb = ops::compress(ops::Compression::Gzip, Some(9), &vec![0u8; 1 << 20]).unwrap();
        let bomb = Value::Object(vec![("data".into(), Value::Bytes(bomb))])
            .into_payload()
            .unwrap();
        let Outcome::Refused(why) = e.process(&bomb) else {
            panic!()
        };
        assert!(why.contains("more than 1000 bytes"), "{why}");
        // The plugin refuses to start without the keys its steps name.
        let settings = Form::parse(&json!({
            "steps": [
                {"op": "encrypt", "input": "data", "key": "k"},
                {"op": "hmac", "input": "data", "key": "h"},
                {"op": "decrypt", "input": "data", "output": "x"}
            ],
            "keys": {"k": "too short"}
        }))
        .unwrap()
        .check()
        .unwrap();
        let e = Engine::new(settings, SchemaDefinition::default())
            .err()
            .unwrap();
        assert_eq!(
            e,
            [
                "steps[0] (encrypt): key \"k\" is 9 bytes; 32 are needed",
                "steps[1] (hmac): no key \"h\" in keys",
                "steps[2] (decrypt): no 32-byte key in keys"
            ]
        );
    }
}
