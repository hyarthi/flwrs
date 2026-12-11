//! The packet schema's checks.

use super::*;
use serde_json::json;

/// The serial source's thermometer template (`templates/gy906.json` there).
pub const GY906: &str = r#"{
  "framing": {"type": "binary", "sync": "5A 5A",
              "length": {"at": 1, "type": "u1", "extra": 1},
              "checksum": {"algorithm": "sum8"}, "max_size": 32},
  "fields": [
    {"name": "kind", "type": "u1", "const": 69, "emit": false},
    {"name": "length", "type": "u1", "emit": false},
    {"name": "object_c", "type": "u2be", "scale": 0.01},
    {"name": "ambient_c", "type": "u2be", "scale": 0.01}
  ]
}"#;

pub fn gy906() -> Value {
    serde_json::from_str(GY906).unwrap()
}

#[test]
fn the_template_is_valid() {
    let p = Packet::parse(&gy906()).unwrap();
    let Framing::Binary(b) = &p.framing else {
        panic!()
    };
    assert_eq!(b.sync, [0x5A, 0x5A]);
    let Layout::Single(m) = &p.layout else {
        panic!()
    };
    assert_eq!(m.fields.len(), 4);
}

#[test]
fn hex() {
    assert_eq!(parse_hex("5A 5a").unwrap(), [0x5A, 0x5A]);
    assert_eq!(parse_hex("0x01,0x03").unwrap(), [1, 3]);
    assert!(parse_hex("5").is_err());
    assert!(parse_hex("zz").is_err());
    assert!(parse_hex("").is_err());
}

#[test]
fn int_types() {
    assert_eq!(
        int_type("u2be"),
        Some(IntType {
            bytes: 2,
            signed: false,
            little: false
        })
    );
    assert_eq!(int_type("s1").map(|t| t.signed), Some(true));
    for bad in ["u2", "u1le", "u3be", "x1", "u16le", ""] {
        assert_eq!(int_type(bad), None, "{bad}");
    }
}

#[test]
fn no_packet_is_raw_by_gaps() {
    let p = Packet::raw();
    assert!(matches!(p.layout, Layout::Raw));
    assert!(matches!(p.framing, Framing::Idle { .. }));
}

/// Every problem at once, each with its path.
#[test]
fn reports_every_problem() {
    let errors = Packet::parse(&json!({
        "framing": {"type": "binary", "sync": "5A 5", "size": 2, "length": {"at": 0, "type": "u1"}},
        "fields": [
            {"name": "a", "type": "u3be"},
            {"name": "a", "type": "u1", "scale": 0},
            {"name": "raw", "type": "bytes"},
            {"name": "t", "type": "f4le", "enum": {"1": "x"}},
            {"name": "s", "type": "str", "size": "nope"}
        ],
        "init": "xyz",
        "poll": {"data": "01", "every_ms": 1}
    }))
    .unwrap_err();
    let all = errors.join("\n");
    for part in [
        "packet.framing.sync",
        "give size or length",
        "packet.fields[0].type",
        "packet.fields[1].name: \"a\" twice",
        "packet.fields[1].scale",
        "packet.fields[2].name: \"raw\" is the plugin's own",
        "packet.fields[2].size",
        "packet.fields[3].enum: only for integers",
        "packet.fields[4].size: \"nope\"",
        "packet.init",
        "packet.poll.every_ms",
    ] {
        assert!(all.contains(part), "missing {part:?} in:\n{all}");
    }
}

#[test]
fn unknown_keys_are_refused() {
    let e = Packet::parse(&json!({"framing": {"type": "idle", "gapms": 5}})).unwrap_err();
    assert!(e[0].contains("gapms"), "{e:?}");
    let e =
        Packet::parse(&json!({"fields": [{"name": "a", "type": "u1", "scal": 2}]})).unwrap_err();
    assert!(e[0].contains("scal"), "{e:?}");
}

#[test]
fn lines_need_a_pattern_with_the_groups() {
    let e = Packet::parse(&json!({
        "framing": {"type": "lines"},
        "fields": [{"name": "t", "type": "float"}]
    }))
    .unwrap_err();
    assert!(e.iter().any(|e| e.contains("packet.pattern")), "{e:?}");
    let e = Packet::parse(&json!({
        "framing": {"type": "lines"},
        "pattern": "^T=(?<temp>[0-9.]+)$",
        "fields": [{"name": "t", "type": "float"}, {"name": "x", "type": "u1"}]
    }))
    .unwrap_err();
    assert!(
        e.iter().any(|e| e.contains("no group named \"t\"")),
        "{e:?}"
    );
    assert!(e.iter().any(|e| e.contains("fields[1].type")), "{e:?}");
    Packet::parse(&json!({
        "framing": {"type": "lines"},
        "pattern": "^T=(?<temp>[0-9.]+)$",
        "fields": [{"name": "t", "type": "float", "group": "temp"}]
    }))
    .unwrap();
}

#[test]
fn messages_after_a_catch_all_are_refused() {
    let e = Packet::parse(&json!({
        "framing": {"type": "binary", "size": 2},
        "messages": [
            {"name": "any", "fields": [{"name": "a", "type": "u2le"}]},
            {"name": "b", "fields": [{"name": "k", "type": "u1", "const": 1}]}
        ]
    }))
    .unwrap_err();
    assert!(e[0].contains("never reached"), "{e:?}");
    let e = Packet::parse(&json!({
        "framing": {"type": "binary", "size": 2},
        "messages": [
            {"name": "a", "fields": [{"name": "k", "type": "u1", "const": 1}]},
            {"name": "a", "fields": [{"name": "k", "type": "u1", "const": 2}]},
            {"name": "message", "fields": []}
        ]
    }))
    .unwrap_err();
    let all = e.join("\n");
    assert!(all.contains("messages[1].name: \"a\" twice"), "{all}");
    assert!(all.contains("messages[2].name"), "{all}");
}

#[test]
fn sizes_from_earlier_fields() {
    let p = Packet::parse(&json!({
        "framing": {"type": "binary", "sync": "AA", "length": {"at": 0, "type": "u1"}},
        "fields": [
            {"name": "n", "type": "u1", "emit": false},
            {"name": "name", "type": "str", "size": "n"},
            {"name": "tail", "type": "bytes", "size": "rest"}
        ]
    }))
    .unwrap();
    let Layout::Single(m) = p.layout else {
        panic!()
    };
    assert_eq!(m.fields[1].size, Size::From(0));
    assert_eq!(m.fields[2].size, Size::Rest);
    let e = Packet::parse(&json!({
        "framing": {"type": "binary", "size": 4},
        "fields": [
            {"name": "a", "type": "bytes", "size": "rest"},
            {"name": "b", "type": "u1"}
        ]
    }))
    .unwrap_err();
    assert!(e[0].contains("only the last field"), "{e:?}");
}

#[test]
fn commands_binary_and_text() {
    let p = Packet::parse(&json!({
        "framing": {"type": "binary", "sync": "5A 5A",
                    "length": {"at": 1, "type": "u1", "extra": 1},
                    "checksum": {"algorithm": "sum8"}},
        "command_framing": {"type": "binary", "sync": "A5", "size": 3,
                            "checksum": {"algorithm": "sum8"}},
        "fields": [{"name": "kind", "type": "u1", "const": 69, "emit": false}],
        "commands": [
            {"name": "auto_output", "fields": [{"name": "op", "type": "u1", "const": 69}]},
            {"name": "set", "fields": [{"name": "value", "type": "u1", "enum": {"1": "on", "0": "off"}}],
             "reply": {"timeout_ms": 200}, "retry_on_restart": true}
        ]
    }))
    .unwrap();
    let Commands::Types(list) = &p.commands else {
        panic!()
    };
    assert_eq!(list[0].event_fields().count(), 0);
    assert!(matches!(list[0].reply, Reply::None));
    assert!(matches!(&list[1].reply, Reply::Wait(r) if r.timeout == Duration::from_millis(200)));
    assert_eq!(list[1].retry_on_restart, Some(true));

    let p = Packet::parse(&json!({
        "framing": {"type": "lines", "delimiter": "\r"},
        "messages": [
            {"name": "ok", "pattern": "^OK$"},
            {"name": "err", "pattern": "^ERR (?<code>[0-9]+)$", "fields": [{"name": "code", "type": "int"}]}
        ],
        "reply": {"expect": ["ok"], "error": ["err"]},
        "commands": [{"name": "power", "format": "PWR {state}",
                      "fields": [{"name": "state", "type": "str", "default": "ON"}]}]
    }))
    .unwrap();
    let c = p.command("power").unwrap();
    assert_eq!(
        c.format.as_ref().unwrap().0,
        [
            Piece::Text("PWR ".into()),
            Piece::Value {
                field: "state".into(),
                spec: Spec::default()
            }
        ]
    );
    assert!(
        matches!(&c.reply, Reply::Wait(r) if r.expect.as_deref() == Some(&["ok".to_string()][..]))
    );
}

#[test]
fn command_problems() {
    let e = Packet::parse(&json!({
        "framing": {"type": "binary", "sync": "AA", "length": {"at": 0, "type": "u1"}},
        "reply": {"expect": ["nope"]},
        "commands": [
            {"name": "data", "fields": []},
            {"name": "a", "fields": [{"name": "v", "type": "u1", "emit": true}]},
            {"name": "b", "format": "X {v:q} {w}", "fields": [{"name": "v", "type": "int"}, {"name": "u", "type": "int"}]},
            {"name": "c", "fields": [{"name": "len", "type": "u1", "auto": "length", "at": 1}]}
        ]
    }))
    .unwrap_err();
    let all = e.join("\n");
    for part in [
        "packet.reply.expect: names message types",
        "packet.commands[0].name",
        "packet.commands[1].fields[0].emit",
        "packet.commands[0].fields: the framing has a length field",
        "packet.commands[2].format",
        "packet.commands[3].fields: \"len\" (auto length) must be",
    ] {
        assert!(all.contains(part), "missing {part:?} in:\n{all}");
    }
    let e = Packet::parse(&json!({
        "framing": {"type": "lines"},
        "commands": [{"name": "b", "format": "X {w}", "fields": [{"name": "v", "type": "int"}]}]
    }))
    .unwrap_err();
    let all = e.join("\n");
    assert!(all.contains("no field \"w\""), "{all}");
    assert!(all.contains("\"v\" isn't in the format"), "{all}");
}

#[test]
fn delimited_framing_and_septets() {
    let p = Packet::parse(&json!({
        "framing": {"type": "delimited", "end": "FF"},
        "messages": [
            {"name": "ack", "fields": [{"name": "a", "type": "u1", "mask": 240, "const": 144}, {"name": "k", "type": "u1", "mask": 240, "const": 64}]},
            {"name": "other", "fields": [{"name": "b", "type": "bytes", "size": "rest"}]}
        ],
        "commands": [{"name": "target", "fields": [
            {"name": "op", "type": "u1", "const": 132},
            {"name": "channel", "type": "u1"},
            {"name": "target", "type": "u2le", "septets": true}
        ]}]
    }))
    .unwrap();
    let Framing::Delimited(d) = &p.framing else {
        panic!()
    };
    assert_eq!(d.end, [0xFF]);
    assert!(p.command("target").unwrap().fields[2].septets);
}

#[test]
fn lua_fields_are_value_types() {
    let codec = Codec {
        lua_decode: true,
        lua_encode: true,
    };
    let p = Packet::parse_with(
        &json!({
            "framing": {"type": "delimited", "start": "7E", "end": "7E"},
            "messages": [{"name": "status", "fields": [{"name": "t", "type": "float"}, {"name": "b", "type": "bytes"}]}],
            "commands": [{"name": "go", "fields": [{"name": "speed", "type": "int"}]}]
        }),
        codec,
    )
    .unwrap();
    assert_eq!(p.messages()[0].fields[0].wire_type, WireType::TextFloat);
    let e = Packet::parse_with(
        &json!({"commands": [{"name": "go", "format": "x", "fields": [{"name": "s", "type": "u1"}]}]}),
        codec,
    )
    .unwrap_err();
    let all = e.join("\n");
    assert!(all.contains("decode script needs fields"), "{all}");
    assert!(all.contains("encode script writes"), "{all}");
    assert!(all.contains("a script's fields"), "{all}");
}

#[test]
fn format_specs() {
    let f = parse_format("ka {set:02X} {v:<8.2f}}}{{").unwrap();
    assert_eq!(
        f.0[1],
        Piece::Value {
            field: "set".into(),
            spec: Spec {
                zero: true,
                width: 2,
                conversion: Some('X'),
                ..Spec::default()
            }
        }
    );
    assert_eq!(f.0.last(), Some(&Piece::Text("}{".into())));
    assert!(parse_format("{a").is_err());
    assert!(parse_format("a}").is_err());
    assert!(parse_format("{a:zz}").is_err());
}
