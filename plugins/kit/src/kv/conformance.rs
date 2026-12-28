//! What every backend must do alike: run against SQLite always, and against
//! Redis when `FLWRS_TEST_REDIS` names a server.

use super::*;

fn get(key: &str) -> Step {
    Step {
        key: key.into(),
        op: Op::Get { required: false },
    }
}

fn set(key: &str, value: &[u8], when: When) -> Step {
    Step {
        key: key.into(),
        op: Op::Set {
            value: value.to_vec(),
            ttl: None,
            when,
        },
    }
}

fn incr(key: &str, by: Number) -> Step {
    Step {
        key: key.into(),
        op: Op::Incr { by, ttl: None },
    }
}

/// The suite, on keys of `ns` (left as it finds them only for "kept").
pub fn run(kv: &mut dyn KvBackend, ns: &str) {
    let none = Duration::ZERO;
    let window = Duration::from_secs(60);
    let mut apply = |id: Option<&str>, steps: &[Step]| {
        kv.apply(ns, id, if id.is_some() { window } else { none }, steps)
            .unwrap()
    };
    // A clean slate.
    apply(
        None,
        &[
            Step {
                key: "a".into(),
                op: Op::Delete,
            },
            Step {
                key: "n".into(),
                op: Op::Delete,
            },
            Step {
                key: "f".into(),
                op: Op::Delete,
            },
            Step {
                key: "kept".into(),
                op: Op::Delete,
            },
            Step {
                key: "ttl".into(),
                op: Op::Delete,
            },
        ],
    );

    // Steps in order see each other's writes.
    let r = apply(
        None,
        &[
            get("a"),
            set("a", b"\x00\xffbytes", When::IfPresent),
            set("a", b"\x00\xffbytes", When::IfAbsent),
            set("a", b"other", When::IfAbsent),
            get("a"),
            Step {
                key: "a".into(),
                op: Op::Exists,
            },
        ],
    );
    assert_eq!(
        r,
        [
            StepResult::Value(None),
            StepResult::Done(false),
            StepResult::Done(true),
            StepResult::Done(false),
            StepResult::Value(Some(b"\x00\xffbytes".to_vec())),
            StepResult::Done(true),
        ]
    );

    // Counters, and exactly once by idempotency key.
    let count = [incr("n", Number::Int(2)), incr("n", Number::Int(3))];
    assert_eq!(
        apply(Some("e1"), &count),
        [
            StepResult::Number(Number::Int(2)),
            StepResult::Number(Number::Int(5))
        ]
    );
    assert_eq!(
        apply(Some("e1"), &count),
        [
            StepResult::Number(Number::Int(2)),
            StepResult::Number(Number::Int(5))
        ]
    );
    assert_eq!(
        apply(Some("e2"), &count[..1]),
        [StepResult::Number(Number::Int(7))]
    );
    assert_eq!(
        apply(None, &[get("n")]),
        [StepResult::Value(Some(b"7".to_vec()))]
    );
    let r = apply(
        None,
        &[
            incr("f", Number::Float(0.5)),
            incr("f", Number::Float(1.25)),
        ],
    );
    assert_eq!(
        r,
        [
            StepResult::Number(Number::Float(0.5)),
            StepResult::Number(Number::Float(1.75))
        ]
    );

    // A step that fails stops the batch; what came before stays done; the
    // same results on redelivery.
    let bad = [
        set("kept", b"yes", When::Always),
        incr("a", Number::Int(1)),
        Step {
            key: "kept".into(),
            op: Op::Delete,
        },
    ];
    let r = apply(Some("e3"), &bad);
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(r[0], StepResult::Done(true));
    assert!(
        matches!(&r[1], StepResult::Stopped(m) if m == "a: not an integer"),
        "{r:?}"
    );
    assert_eq!(apply(Some("e3"), &bad), r);
    let r = apply(
        None,
        &[
            Step {
                key: "zz".into(),
                op: Op::Get { required: true },
            },
            set("kept", b"no", When::Always),
        ],
    );
    assert!(
        matches!(&r[..], [StepResult::Stopped(m)] if m == "zz: missing"),
        "{r:?}"
    );
    assert_eq!(
        apply(None, &[get("kept")]),
        [StepResult::Value(Some(b"yes".to_vec()))]
    );

    // Deleting tells whether the key was there.
    assert_eq!(
        apply(
            None,
            &[
                Step {
                    key: "a".into(),
                    op: Op::Delete
                },
                Step {
                    key: "a".into(),
                    op: Op::Delete
                }
            ]
        ),
        [StepResult::Done(true), StepResult::Done(false)]
    );

    // Expiry.
    let short = Step {
        key: "ttl".into(),
        op: Op::Set {
            value: b"x".to_vec(),
            // Time enough to read it first on a busy machine.
            ttl: Some(Duration::from_millis(1000)),
            when: When::Always,
        },
    };
    apply(None, &[short]);
    assert_eq!(
        apply(None, &[get("ttl")]),
        [StepResult::Value(Some(b"x".to_vec()))]
    );
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(apply(None, &[get("ttl")]), [StepResult::Value(None)]);

    // Namespaces don't see each other.
    let other = format!("{ns}-other");
    assert_eq!(
        kv.apply(&other, None, none, &[get("kept")]).unwrap(),
        [StepResult::Value(None)]
    );
    kv.health().unwrap();
}
