//! The serial plugins' configurators (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): each derives its node's payload schemas from the
//! packet schema and the settings that shape events. Run by the server in a
//! temporary folder: `--request request.json --response response.json`.

use super::args::{DECODE_PARAMS, ENCODE_PARAMS, FILTER_PARAMS, LUA, Scripts};
use super::event::OnDecodeError;
use super::packet::{Codec, Packet};
use serde_json::Value;

/// What the payload schemas follow from, read from a node's launch args.
#[derive(Debug)]
pub struct Settings {
    pub packet: Packet,
    pub scripts: Scripts,
    pub include_raw: bool,
    pub on_decode_error: OnDecodeError,
    pub warnings: Vec<String>,
}

fn code(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

/// The settings from the launch args; every problem.
pub fn read(args: &Value) -> Result<Settings, Vec<String>> {
    let mut errors = Vec::new();
    let scripts = Scripts {
        decode: code(args, "decode"),
        filter: code(args, "filter"),
        encode: code(args, "encode"),
    };
    if scripts.any() && !LUA {
        errors.push("decode, filter and encode scripts need a build with Lua".into());
    }
    #[cfg(feature = "serial-lua")]
    for (code, label, params) in [
        (&scripts.decode, "decode", &DECODE_PARAMS[..]),
        (&scripts.filter, "filter", &FILTER_PARAMS[..]),
        (&scripts.encode, "encode", &ENCODE_PARAMS[..]),
    ] {
        if let Some(code) = code
            && let Err(e) = super::script::check(label, code, params)
        {
            errors.push(format!("{label}: {e}"));
        }
    }
    #[cfg(not(feature = "serial-lua"))]
    let _ = (DECODE_PARAMS, ENCODE_PARAMS, FILTER_PARAMS);
    let codec = Codec {
        lua_decode: scripts.decode.is_some(),
        lua_encode: scripts.encode.is_some(),
    };
    let packet = match args.get("packet").filter(|v| !v.is_null()) {
        None if codec != Codec::default() => {
            errors.push(
                "decode and encode scripts need a packet schema: the fields they fill or read"
                    .into(),
            );
            None
        }
        None => Some(Packet::raw()),
        Some(p) => match Packet::parse_with(p, codec) {
            Ok(p) => Some(p),
            Err(e) => {
                errors.extend(e);
                None
            }
        },
    };
    let on_decode_error = match args.get("on_decode_error") {
        None | Some(Value::Null) => OnDecodeError::default(),
        Some(v) => match serde_json::from_value(v.clone()) {
            Ok(o) => o,
            Err(e) => {
                errors.push(format!("on_decode_error: {e}"));
                OnDecodeError::default()
            }
        },
    };
    match packet {
        Some(packet) if errors.is_empty() => Ok(Settings {
            packet,
            scripts,
            include_raw: args
                .get("include_raw")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            on_decode_error,
            warnings: Vec::new(),
        }),
        _ => Err(errors),
    }
}

pub use crate::configurator::{main, schema_value};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_and_reports() {
        // Any speed: only the port's driver knows what it takes.
        let s = read(&json!({"device": "/dev/x", "baud": 7, "include_raw": true})).unwrap();
        assert!(s.include_raw);
        assert!(s.warnings.is_empty());
        let e = read(&json!({"packet": {"framing": {"type": "smoke"}}, "on_decode_error": "x"}))
            .unwrap_err();
        assert_eq!(e.len(), 2, "{e:?}");
        let e = read(&json!({"decode": "return {}"})).unwrap_err();
        assert!(
            e.iter().any(|e| e.contains("need a packet schema")),
            "{e:?}"
        );
    }

    #[cfg(feature = "serial-lua")]
    #[test]
    fn checks_scripts() {
        let e = read(&json!({
            "packet": {"framing": {"type": "lines"}, "fields": [{"name": "a", "type": "str"}]},
            "decode": "return ("
        }))
        .unwrap_err();
        assert!(e.iter().any(|e| e.starts_with("decode:")), "{e:?}");
        let s = read(&json!({
            "packet": {"framing": {"type": "lines"}, "fields": [{"name": "a", "type": "str"}]},
            "decode": "return {a = bytes}"
        }))
        .unwrap();
        assert!(s.scripts.decode.is_some());
    }
}
