//! The events sent, and reading an arrival back.

use super::spec::Payload;
use super::tracker::Clock;
use serde_json::Value;

/// One event: its id and the time it counts as sent.
#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub bid: u64,
    pub bt: u64,
}

pub struct Maker {
    spec: Payload,
    pad: String,
}

impl Maker {
    pub fn new(spec: Payload) -> Self {
        // Cut to fit each body (the fixed fields' length varies a little).
        let pad = "x".repeat(spec.bytes);
        Self { spec, pad }
    }

    pub fn device(&self, bid: u64) -> String {
        format!("d{}", bid % self.spec.keys.max(1) as u64)
    }

    pub fn body(&self, e: Event) -> Vec<u8> {
        let mut s = String::with_capacity(self.spec.bytes + 64);
        let v = (e.bid % 1000) as f64 / 10.0 + 0.5;
        s.push_str(&format!(
            "{{\"bid\":{},\"bt\":{},\"device\":\"{}\",\"v\":{v}",
            e.bid,
            e.bt,
            self.device(e.bid)
        ));
        if self.spec.readings > 0 {
            s.push_str(",\"readings\":[");
            for i in 0..self.spec.readings {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&format!("{{\"t\":{i},\"v\":{}.25}}", i % 100));
            }
            s.push(']');
        }
        s.push_str(",\"pad\":\"");
        let room = self.spec.bytes.saturating_sub(s.len() + 2);
        s.push_str(&self.pad[..room]);
        s.push_str("\"}");
        s.into_bytes()
    }
}

/// What an arrival says: its id (if it has one) and when it was sent, on
/// this clock.
pub fn read(bytes: &[u8], clock: &Clock, offset_ns: i64) -> Option<(Option<u64>, Option<i128>)> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    find(&v, clock, offset_ns, 0)
}

fn find(
    v: &Value,
    clock: &Clock,
    offset_ns: i64,
    depth: u32,
) -> Option<(Option<u64>, Option<i128>)> {
    let o = v.as_object()?;
    if let (Some(bid), Some(bt)) = (
        o.get("bid").and_then(Value::as_u64),
        o.get("bt").and_then(Value::as_u64),
    ) {
        return Some((Some(bid), Some(bt as i128)));
    }
    // A ticker's tick: the target's clock.
    if let Some(t) = o.get("tick_time").and_then(Value::as_str) {
        let sent = t
            .parse::<jiff::Timestamp>()
            .ok()
            .map(|ts| clock.wall_to_clock(ts.as_nanosecond() - offset_ns as i128));
        return Some((None, sent));
    }
    if depth < 3 {
        // Wrapped: an envelope's `data`, a string holding JSON.
        for key in ["data", "payload", "body"] {
            match o.get(key) {
                Some(Value::String(s)) => {
                    if let Some(r) = serde_json::from_str::<Value>(s)
                        .ok()
                        .and_then(|inner| find(&inner, clock, offset_ns, depth + 1))
                    {
                        return Some(r);
                    }
                }
                Some(inner @ Value::Object(_)) => {
                    if let Some(r) = find(inner, clock, offset_ns, depth + 1) {
                        return Some(r);
                    }
                }
                _ => {}
            }
        }
    }
    Some((None, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_are_json_of_about_the_size_asked() {
        for (bytes, readings) in [(100, 0), (1024, 4), (16384, 32)] {
            let m = Maker::new(Payload {
                bytes,
                keys: 10,
                readings,
            });
            let b = m.body(Event { bid: 123, bt: 456 });
            let v: Value = serde_json::from_slice(&b).unwrap();
            assert_eq!(v["device"], "d3");
            assert!(
                (b.len() as i64 - bytes as i64).abs() < 8,
                "{} vs {bytes}",
                b.len()
            );
            let c = Clock::new();
            assert_eq!(read(&b, &c, 0), Some((Some(123), Some(456))));
        }
    }

    #[test]
    fn wrapped_and_ticker_arrivals_are_read() {
        let c = Clock::new();
        let env = br#"{"id":"x","data":"{\"bid\":5,\"bt\":9}"}"#;
        assert_eq!(read(env, &c, 0), Some((Some(5), Some(9))));
        let tick = br#"{"tick_time":"2026-12-04T10:00:00Z","seq":3}"#;
        assert!(read(tick, &c, 0).unwrap().1.is_some());
    }
}
