//! Lua hooks (feature `serial-lua`), for what the packet schema can't say.
//! Each is a code field: the body of a function, run in the `flwrs-types`
//! sandbox with its limits. Every hook gets `state`, a table of its own that
//! lasts as long as the plugin (counters, sequence numbers).
//!
//! - `decode(bytes, body, state)`: a message from the device (`bytes`: the
//!   whole message; `body`: without the framing's parts) → a table of the
//!   fields the packet schema declares (with message types, plus `message`,
//!   the type's name), or `nil` to drop it. An error is a decoding error.
//! - `filter(event, state)`: an event about to be sent (read-only) → true to
//!   send it. Messages nobody asked for only (not replies).
//! - `encode(command, values, state)`: a command event (`command`: its type's
//!   name; `values`: its fields, read-only) → the command's body as a
//!   string; the command framing goes around it.

use super::decode::{Decoded, body};
use super::encode::{Encoded, finish, read_event};
use super::event::field_type;
use super::link::{Hooked, Hooks};
use super::packet::{Field, Layout, Message, Packet};
use flwrs_plugin::schema::payload::{FieldDefinition, FieldValue, PluginPayload};
use flwrs_types::lua::{Arg, Chunk, Limits, Runtime, from_lua, truthy};
use flwrs_types::value::{Value as TreeValue, from_field_value, into_field_value};

pub use super::args::{DECODE_PARAMS, ENCODE_PARAMS, FILTER_PARAMS};

/// Checks a hook's syntax (the configurator), as the plugin compiles it.
pub fn check(label: &str, code: &str, params: &[&str]) -> Result<(), String> {
    let params: Vec<String> = params.iter().map(|p| p.to_string()).collect();
    flwrs_types::lua::check_syntax(label, code, &params)
}

struct Hook {
    runtime: Runtime,
    chunk: Chunk,
    state: mlua::Table,
}

impl Hook {
    fn new(label: &str, code: &str, params: &[&str]) -> Result<Self, String> {
        let runtime = Runtime::new(Limits::default())?;
        let chunk = runtime
            .chunk_with(label, code, params)
            .map_err(|e| format!("{label}: {e}"))?;
        let state = runtime
            .lua()
            .create_table()
            .map_err(|e| format!("{label}: {e}"))?;
        Ok(Self {
            runtime,
            chunk,
            state,
        })
    }

    fn bytes(&self, b: &[u8]) -> Result<Arg<'static>, String> {
        self.runtime
            .lua()
            .create_string(b)
            .map(|s| Arg::Lua(mlua::Value::String(s)))
            .map_err(|e| e.to_string())
    }

    fn state(&self) -> Arg<'static> {
        Arg::Lua(mlua::Value::Table(self.state.clone()))
    }

    fn call(&self, args: Vec<Arg>) -> Result<mlua::Value, String> {
        let results = self.runtime.call_with(&self.chunk, args)?;
        Ok(results.into_iter().next().unwrap_or(mlua::Value::Nil))
    }
}

/// `decode` and `filter`, on the link's reader thread.
pub struct LuaHooks {
    decode: Option<Hook>,
    filter: Option<Hook>,
}

impl LuaHooks {
    pub fn new(decode: Option<&str>, filter: Option<&str>) -> Result<Self, String> {
        Ok(Self {
            decode: decode
                .map(|c| Hook::new("decode", c, &DECODE_PARAMS))
                .transpose()?,
            filter: filter
                .map(|c| Hook::new("filter", c, &FILTER_PARAMS))
                .transpose()?,
        })
    }
}

fn definition(f: &Field) -> FieldDefinition {
    FieldDefinition {
        key: f.name.clone(),
        r#type: field_type(f.wire_type, f) as i32,
        ..Default::default()
    }
}

/// The script's table as a message of a declared type.
fn decoded_from(packet: &Packet, value: mlua::Value) -> Result<Decoded, String> {
    let mlua::Value::Table(t) = value else {
        return Err(format!(
            "decode must return a table or nil, not {}",
            value.type_name()
        ));
    };
    let (name, message): (Option<String>, &Message) = match &packet.layout {
        Layout::Single(m) => (None, m),
        Layout::Messages(list) => {
            let name: String = t
                .get::<Option<String>>("message")
                .map_err(|e| format!("message: {e}"))?
                .ok_or("decode's table needs message: the message type's name")?;
            let m = list
                .iter()
                .find(|m| m.name == name)
                .ok_or_else(|| format!("message: no message type {name:?}"))?;
            (Some(name), m)
        }
        Layout::Raw => return Err("the packet schema declares no fields".into()),
    };
    let mut values = Vec::new();
    for f in &message.fields {
        let v: mlua::Value = t
            .get(f.name.as_str())
            .map_err(|e| format!("{}: {e}", f.name))?;
        let tree = from_lua(v, Some(&definition(f))).map_err(|e| format!("{}: {e}", f.name))?;
        let value = match tree {
            TreeValue::Null => None,
            other => into_field_value(other).value,
        };
        values.push((f.name.clone(), value));
    }
    Ok(Decoded {
        message: name,
        values,
    })
}

impl Hooks for LuaHooks {
    fn decode(&mut self, packet: &Packet, message: &[u8]) -> Hooked {
        let Some(hook) = &self.decode else {
            return Hooked::Decoded(super::decode::decode(packet, message));
        };
        let result = (|| {
            let args = vec![
                hook.bytes(message)?,
                hook.bytes(body(&packet.framing, message))?,
                hook.state(),
            ];
            hook.call(args)
        })();
        match result {
            Ok(mlua::Value::Nil) => Hooked::Dropped,
            Ok(v) => Hooked::Decoded(Some(decoded_from(packet, v))),
            Err(e) => Hooked::Decoded(Some(Err(e))),
        }
    }

    fn keep(&mut self, event: &PluginPayload) -> Result<bool, String> {
        let Some(hook) = &self.filter else {
            return Ok(true);
        };
        let tree = TreeValue::from_payload(event);
        hook.call(vec![Arg::ReadOnly(&tree), hook.state()])
            .map(|v| truthy(&v))
    }
}

/// `encode`, where commands are written.
pub struct LuaEncoder {
    hook: Hook,
}

impl LuaEncoder {
    pub fn new(code: &str) -> Result<Self, String> {
        Ok(Self {
            hook: Hook::new("encode", code, &ENCODE_PARAMS)?,
        })
    }

    pub fn encode(&self, packet: &Packet, payload: &PluginPayload) -> Result<Encoded, String> {
        let event = read_event(packet, payload)?;
        let name = event
            .name
            .clone()
            .ok_or("the encode script needs command types")?;
        let values = TreeValue::Object(
            event
                .values
                .iter()
                .map(|(k, v)| {
                    let fv = FieldValue { value: v.clone() };
                    (k.clone(), from_field_value(Some(&fv)))
                })
                .collect(),
        );
        let hook = &self.hook;
        let command = hook.bytes(name.as_bytes())?;
        let result = hook.call(vec![command, Arg::ReadOnly(&values), hook.state()])?;
        let body = match result {
            mlua::Value::String(s) => s.as_bytes().to_vec(),
            other => {
                return Err(format!(
                    "encode must return the command's bytes as a string, not {}",
                    other.type_name()
                ));
            }
        };
        finish(packet, event, &body)
    }
}

#[cfg(test)]
mod tests {
    use super::super::packet::Codec;
    use super::*;
    use flwrs_plugin::schema::payload::Field as PayloadField;
    use flwrs_plugin::schema::payload::MapValue;
    use flwrs_plugin::schema::payload::field_value::Value;
    use serde_json::json;

    fn lua_packet() -> Packet {
        Packet::parse_with(
            &json!({
                "framing": {"type": "delimited", "start": "7E", "end": "7E"},
                "messages": [
                    {"name": "status", "fields": [{"name": "temp", "type": "float"}, {"name": "flags", "type": "bytes"}]},
                    {"name": "hello", "fields": [{"name": "id", "type": "uint"}]}
                ],
                "commands": [{"name": "move", "fields": [{"name": "steps", "type": "int"}]}]
            }),
            Codec { lua_decode: true, lua_encode: true },
        )
        .unwrap()
    }

    #[test]
    fn decode_and_filter() {
        let p = lua_packet();
        let mut hooks = LuaHooks::new(
            Some(
                r#"
                state.seen = (state.seen or 0) + 1
                local kind = body:byte(1)
                if kind == nil then error("an empty message") end
                if kind == 0 then return nil end
                if kind == 1 then
                    return { message = "status", temp = (body:byte(2) * 256 + body:byte(3)) / 10, flags = body:sub(4) }
                end
                return { message = "hello", id = state.seen }
                "#,
            ),
            Some("return event.status == nil or event.status.temp < 100"),
        )
        .unwrap();
        let Hooked::Decoded(Some(Ok(d))) = hooks.decode(&p, &[0x7E, 1, 0x01, 0x02, 0xAA, 0x7E])
        else {
            panic!()
        };
        assert_eq!(d.message.as_deref(), Some("status"));
        assert_eq!(d.values[0].1, Some(Value::F64(25.8)));
        assert_eq!(d.values[1].1, Some(Value::Bytes(vec![0xAA])));
        assert!(matches!(
            hooks.decode(&p, &[0x7E, 0, 0x7E]),
            Hooked::Dropped
        ));
        let Hooked::Decoded(Some(Ok(d))) = hooks.decode(&p, &[0x7E, 2, 0x7E]) else {
            panic!()
        };
        // The state lasts: the third call.
        assert_eq!(d.values[0].1, Some(Value::U64(3)));
        let Hooked::Decoded(Some(Err(e))) = hooks.decode(&p, &[0x7E, 0x7E]) else {
            panic!()
        };
        assert!(e.contains("decode"), "{e}");

        let event = |temp: f64| PluginPayload {
            fields: vec![PayloadField {
                key: "status".into(),
                value: Some(FieldValue {
                    value: Some(Value::Object(MapValue {
                        value: [(
                            "temp".to_string(),
                            FieldValue {
                                value: Some(Value::F64(temp)),
                            },
                        )]
                        .into(),
                    })),
                }),
            }],
        };
        assert!(hooks.keep(&event(20.0)).unwrap());
        assert!(!hooks.keep(&event(200.0)).unwrap());
    }

    #[test]
    fn encode() {
        let p = lua_packet();
        let encoder = LuaEncoder::new(
            r#"
            state.seq = ((state.seq or 0) + 1) % 256
            local n = values.steps
            if n < 0 then n = n + 65536 end
            return string.char(0x10, state.seq, n // 256, n % 256)
            "#,
        )
        .unwrap();
        let payload = PluginPayload {
            fields: vec![
                PayloadField {
                    key: "command".into(),
                    value: Some(FieldValue {
                        value: Some(Value::String("move".into())),
                    }),
                },
                PayloadField {
                    key: "move".into(),
                    value: Some(FieldValue {
                        value: Some(Value::Object(MapValue {
                            value: [(
                                "steps".to_string(),
                                FieldValue {
                                    value: Some(Value::I64(-2)),
                                },
                            )]
                            .into(),
                        })),
                    }),
                },
            ],
        };
        assert_eq!(
            encoder.encode(&p, &payload).unwrap().bytes,
            [0x7E, 0x10, 1, 0xFF, 0xFE, 0x7E]
        );
        assert_eq!(encoder.encode(&p, &payload).unwrap().bytes[2], 2);
        assert!(LuaEncoder::new("return (").is_err());
        assert!(check("encode", "return x", &ENCODE_PARAMS).is_ok());
        assert!(check("encode", "return (", &ENCODE_PARAMS).is_err());
    }
}
