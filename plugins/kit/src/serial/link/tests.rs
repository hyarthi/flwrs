//! The link over a pseudo-terminal standing in for the device.

use super::*;
use crate::serial::encode::encode;
use crate::serial::port::{FlowControl, Parity};
use flwrs_plugin::schema::payload::{Field as PayloadField, FieldValue, MapValue};
use serde_json::json;

#[tokio::test]
async fn the_queue_keeps_the_newest_and_survives_cancelled_sends() {
    let q = Queue::new(2);
    let p = |n: u32| PluginPayload {
        fields: vec![PayloadField {
            key: n.to_string(),
            value: None,
        }],
    };
    q.push(p(1));
    q.push(p(2));
    q.push(p(3));
    assert_eq!(q.dropped.load(Ordering::Relaxed), 1);
    let (seq, first) = q.front().await;
    assert_eq!(first.fields[0].key, "2");
    // Not done: still there for the next try.
    assert_eq!(q.front().await.0, seq);
    // Dropped while it was being sent: `done` leaves the next one alone.
    q.push(p(4));
    q.done(seq);
    assert_eq!(q.len(), 2);
    let (seq, third) = q.front().await;
    assert_eq!(third.fields[0].key, "3");
    q.done(seq);
    assert_eq!(q.len(), 1);
}

#[test]
fn redeliveries() {
    let r = Redeliveries::default();
    assert!(r.may_write(Some("a"), 1, false));
    // Delivered again, but this run doesn't know it was never written.
    assert!(!r.may_write(Some("a"), 2, false));
    assert!(r.may_write(Some("a"), 2, true));
    r.not_written(Some("b"));
    assert!(r.may_write(Some("b"), 2, false));
    // Once.
    assert!(!r.may_write(Some("b"), 3, false));
    assert!(!r.may_write(None, 2, false));
}

#[test]
fn classifying_replies() {
    let p = Packet::parse(&json!({
        "framing": {"type": "delimited", "end": "FF"},
        "messages": [
            {"name": "ack", "fields": [{"name": "k", "type": "u1", "mask": 240, "const": 64}]},
            {"name": "done", "fields": [{"name": "k", "type": "u1", "mask": 240, "const": 80}]},
            {"name": "error", "fields": [{"name": "k", "type": "u1", "mask": 240, "const": 96}]},
            {"name": "other", "fields": [{"name": "b", "type": "bytes", "size": "rest"}]}
        ],
        "reply": {"interim": ["ack"], "expect": ["done"], "error": ["error"]}
    }))
    .unwrap();
    let Reply::Wait(rule) = p.reply.clone() else {
        panic!()
    };
    let (tx, _rx) = mpsc::channel();
    let pending = Pending {
        rule,
        values: Vec::new(),
        echo: None,
        tx,
    };
    let m = |b: u8| Incoming {
        bytes: vec![b, 0xFF],
        time: SystemTime::now(),
        decoded: decode(&p, &[b, 0xFF]),
    };
    assert_eq!(classify(&pending, &m(0x41)), Some(Class::Interim));
    assert_eq!(classify(&pending, &m(0x51)), Some(Class::Final));
    assert_eq!(classify(&pending, &m(0x62)), Some(Class::Error));
    assert_eq!(classify(&pending, &m(0x07)), None);
}

#[cfg(unix)]
mod pty {
    use super::*;
    use std::io::{Read, Write};

    struct Device {
        master: std::fs::File,
        path: String,
        _slave: std::os::fd::OwnedFd,
    }

    fn device() -> Device {
        let pair = nix::pty::openpty(None, None).unwrap();
        let path = nix::unistd::ttyname(&pair.slave).unwrap();
        Device {
            master: std::fs::File::from(pair.master),
            path: path.to_string_lossy().into(),
            _slave: pair.slave,
        }
    }

    fn settings(path: &str, packet: Packet, unsolicited_events: bool) -> Settings {
        Settings {
            line: LineSettings {
                path: path.into(),
                baud: 9600,
                data_bits: 8,
                parity: Parity::None,
                stop_bits: 1,
                flow_control: FlowControl::None,
            },
            packet: Arc::new(packet),
            shape: Shape::default(),
            min_interval: Duration::ZERO,
            only_changes: false,
            max_buffered: 100,
            unsolicited_events,
        }
    }

    fn wait_open(link: &Link) {
        let until = Instant::now() + Duration::from_secs(10);
        while !link.is_open() {
            assert!(Instant::now() < until, "the port didn't open");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn text(t: &str) -> PluginPayload {
        PluginPayload {
            fields: vec![PayloadField {
                key: "text".into(),
                value: Some(FieldValue {
                    value: Some(Value::String(t.into())),
                }),
            }],
        }
    }

    /// A device answering each line: echo, then a reply or two.
    fn answer(
        mut master: std::fs::File,
        replies: Vec<(&'static str, &'static [u8])>,
    ) -> JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            let mut replies = replies.into_iter();
            while let Ok(1) = master.read(&mut byte) {
                buf.push(byte[0]);
                if byte[0] == b'\r' {
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    buf.clear();
                    seen.push(line.clone());
                    let Some((want, reply)) = replies.next() else {
                        break;
                    };
                    assert_eq!(line, want);
                    master.write_all(reply).unwrap();
                }
            }
            seen
        })
    }

    #[test]
    fn exchanges_echoes_and_unsolicited_messages() {
        let dev = device();
        let packet = Packet::parse(&json!({
            "framing": {"type": "lines", "delimiter": "\r"},
            "messages": [
                {"name": "ok", "pattern": "^OK$"},
                {"name": "error", "pattern": "^ERROR (?<code>[0-9]+)$", "fields": [{"name": "code", "type": "int"}]},
                {"name": "line", "pattern": "^(?<text>.*)$", "fields": [{"name": "text", "type": "str"}]}
            ],
            "reply": {"interim": ["line"], "expect": ["ok"], "error": ["error"], "timeout_ms": 500},
            "echo": true
        }))
        .unwrap();
        let link = Link::spawn(
            settings(&dev.path, packet.clone(), true),
            Box::new(SchemaHooks),
        )
        .unwrap();
        wait_open(&link);
        let device = answer(
            dev.master.try_clone().unwrap(),
            vec![
                ("ATI\r", b"ATI\r+CSQ: 9\rModem 1\rOK\r"),
                ("AT+X\r", b"AT+X\rERROR 3\r"),
            ],
        );
        let done = link
            .exchange(&encode(&packet, &text("ATI")).unwrap())
            .unwrap();
        assert_eq!(done.replies.len(), 3);
        assert_eq!(done.replies[2].type_name(), Some("ok"));
        let e = link
            .exchange(&encode(&packet, &text("AT+X")).unwrap())
            .unwrap_err();
        assert!(matches!(e, ExchangeError::Refused { .. }), "{e}");
        assert!(e.to_string().contains("error (code=3)"), "{e}");
        // Nothing asked for it: an event.
        dev.master
            .try_clone()
            .unwrap()
            .write_all(b"RING\r")
            .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let (_, event) = rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), link.queue().front()).await
            })
            .unwrap();
        let line = event.fields.iter().find(|f| f.key == "line").unwrap();
        let Some(Value::Object(MapValue { value })) = line.value.clone().unwrap().value else {
            panic!()
        };
        assert_eq!(value["text"].value, Some(Value::String("RING".into())));
        // Timeout, after a retry.
        let t0 = Instant::now();
        let mut rule_packet = packet.clone();
        if let Reply::Wait(r) = &mut rule_packet.reply {
            r.timeout = Duration::from_millis(100);
            r.retries = 1;
        }
        let e = link
            .exchange(&encode(&rule_packet, &text("AT+Y")).unwrap())
            .unwrap_err();
        assert!(matches!(e, ExchangeError::Timeout { attempts: 2 }), "{e}");
        assert!(t0.elapsed() >= Duration::from_millis(200));
        drop(link);
        drop(dev);
        let seen = device.join().unwrap();
        assert_eq!(seen[..2], ["ATI\r", "AT+X\r"]);
    }

    #[test]
    fn matching_by_field_and_no_port() {
        let packet = Packet::parse(&json!({
            "framing": {"type": "binary", "size": 3},
            "fields": [{"name": "addr", "type": "u1"}, {"name": "value", "type": "u2be"}],
            "commands": [{"name": "read", "fields": [
                {"name": "addr", "type": "u1"}, {"name": "op", "type": "u2be", "const": 1}
            ], "reply": {"match": ["addr"], "timeout_ms": 1000}}]
        }))
        .unwrap();
        let command = |addr: u32| PluginPayload {
            fields: vec![
                PayloadField {
                    key: "command".into(),
                    value: Some(FieldValue {
                        value: Some(Value::String("read".into())),
                    }),
                },
                PayloadField {
                    key: "read".into(),
                    value: Some(FieldValue {
                        value: Some(Value::Object(MapValue {
                            value: [(
                                "addr".to_string(),
                                FieldValue {
                                    value: Some(Value::U32(addr)),
                                },
                            )]
                            .into(),
                        })),
                    }),
                },
            ],
        };
        // No port: nothing written.
        let link = Link::spawn(
            settings("/dev/flwrs-no-such-port", packet.clone(), true),
            Box::new(SchemaHooks),
        )
        .unwrap();
        let e = link
            .exchange(&encode(&packet, &command(7)).unwrap())
            .unwrap_err();
        assert!(!e.written(), "{e}");
        drop(link);

        let dev = device();
        let link = Link::spawn(
            settings(&dev.path, packet.clone(), true),
            Box::new(SchemaHooks),
        )
        .unwrap();
        wait_open(&link);
        let mut master = dev.master.try_clone().unwrap();
        let device = std::thread::spawn(move || {
            let mut cmd = [0u8; 3];
            master.read_exact(&mut cmd).unwrap();
            // Another address first: not the reply.
            master.write_all(&[9, 0, 1]).unwrap();
            master.write_all(&[cmd[0], 0x12, 0x34]).unwrap();
            cmd
        });
        let done = link
            .exchange(&encode(&packet, &command(7)).unwrap())
            .unwrap();
        assert_eq!(device.join().unwrap(), [7, 0, 1]);
        assert_eq!(done.replies.len(), 1);
        assert_eq!(done.replies[0].bytes, [7, 0x12, 0x34]);
        // The other address went to the queue.
        assert_eq!(link.queue().len(), 1);
    }
}
