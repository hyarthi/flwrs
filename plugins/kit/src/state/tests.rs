//! The operations on SQLite (an in-memory database). The server's state
//! store runs the same operations on Postgres and MySQL / MariaDB in its
//! conformance suite (`app/src/modules/plugin_state/tests.rs`).

#![cfg(feature = "state-sqlite")]

use super::*;
use rusqlite::Connection;

fn rules(max_keys: u64, max_bytes: u64, window: u64) -> Rules {
    Rules {
        limits: Limits {
            max_keys,
            max_bytes,
        },
        outbox_window: window,
        outbox_oldest: i64::MIN,
    }
}

fn put(pairs: &[(&str, &str)]) -> Commit {
    Commit {
        changes: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), Some((v.as_bytes().to_vec(), None))))
            .collect(),
        outbox: None,
    }
}

#[test]
fn a_node_keeps_reads_fences_and_sweeps_its_state() {
    let mut c = Connection::open_in_memory().unwrap();
    let a = Tables::new(None, &Tables::node_prefix("s/a")).unwrap();
    let b = Tables::new(None, &Tables::node_prefix("s/b")).unwrap();
    for t in [&a, &b] {
        sqlite::ensure(&mut c, t, "s", "n").unwrap();
        sqlite::ensure(&mut c, t, "s", "n").unwrap(); // again: nothing changes
    }
    let r = rules(10, 1000, 2);

    // Byte order, and the other node's tables apart.
    let got = sqlite::commit(
        &mut c,
        &a,
        None,
        &put(&[("b", "2"), ("a", "1"), ("é", "3")]),
        &r,
        0,
    )
    .unwrap();
    assert_eq!(
        got,
        Committed::Applied(Usage {
            keys: 3,
            bytes: 2 + 2 + 3
        })
    );
    let (page, more) = sqlite::scan(&c, &a, "", "", 2, 0).unwrap();
    assert_eq!(
        page.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(more);
    assert!(sqlite::scan(&c, &b, "", "", 10, 0).unwrap().0.is_empty());

    // The outbox: applied once; the window keeps the newest.
    for i in 1..=3 {
        let commit = Commit {
            outbox: Some((format!("e{i}"), vec![i])),
            ..put(&[("a", "x")])
        };
        assert!(matches!(
            sqlite::commit(&mut c, &a, None, &commit, &r, 0).unwrap(),
            Committed::Applied(_)
        ));
    }
    let again = Commit {
        outbox: Some(("e3".into(), vec![])),
        ..put(&[("a", "y")])
    };
    assert_eq!(
        sqlite::commit(&mut c, &a, None, &again, &r, 0).unwrap(),
        Committed::AlreadyApplied(vec![3])
    );
    assert_eq!(sqlite::outbox(&c, &a, "e1", i64::MIN).unwrap(), None);
    assert_eq!(sqlite::get(&c, &a, &["a".into()], 0).unwrap()[0].1, b"x");

    // Limits refuse growth only.
    let small = rules(3, 1000, 2);
    assert!(matches!(
        sqlite::commit(&mut c, &a, None, &put(&[("d", "4")]), &small, 0).unwrap(),
        Committed::Refused(Broken::Keys { would: 4, max: 3 })
    ));

    // Fences: a newer owner's claim refuses the older one's commits.
    assert_eq!(sqlite::claim(&mut c, &a, 1).unwrap(), 1);
    assert!(matches!(
        sqlite::commit(&mut c, &a, Some(Fence::Node(1)), &put(&[("a", "1")]), &r, 0).unwrap(),
        Committed::Applied(_)
    ));
    assert_eq!(sqlite::claim(&mut c, &a, 2).unwrap(), 2);
    assert_eq!(sqlite::claim(&mut c, &a, 1).unwrap(), 2);
    assert_eq!(
        sqlite::commit(&mut c, &a, Some(Fence::Node(1)), &put(&[("a", "2")]), &r, 0).unwrap(),
        Committed::Fenced { theirs: 2 }
    );

    // Fences per slot: each slot's own.
    let one = |k: &str, v: &str| put(&[(k, v)]);
    let at = |slot: u32, epoch: i64| Some(Fence::Slot { slot, epoch });
    assert_eq!(
        sqlite::commit(&mut c, &a, at(7, 1), &one("s7", "x"), &r, 0).unwrap(),
        Committed::Fenced { theirs: 0 },
        "a slot never claimed"
    );
    assert_eq!(
        sqlite::claim_slots(&mut c, &a, &[(7, 3), (8, 1)]).unwrap(),
        [(7, 3), (8, 1)]
    );
    assert_eq!(
        sqlite::claim_slots(&mut c, &a, &[(7, 2)]).unwrap(),
        [(7, 3)],
        "never lowered"
    );
    assert!(matches!(
        sqlite::commit(&mut c, &a, at(7, 3), &one("s7", "x"), &r, 0).unwrap(),
        Committed::Applied(_)
    ));
    assert_eq!(
        sqlite::commit(&mut c, &a, at(8, 0), &one("s8", "z"), &r, 0).unwrap(),
        Committed::Fenced { theirs: 1 }
    );
    let gone = Commit {
        changes: [("s7".to_string(), None)].into(),
        outbox: None,
    };
    sqlite::commit(&mut c, &a, at(7, 3), &gone, &r, 0).unwrap();

    // Expiry, swept with the totals.
    let expiring = Commit {
        changes: [("t".to_string(), Some((b"v".to_vec(), Some(10))))].into(),
        outbox: None,
    };
    assert!(matches!(
        sqlite::commit(&mut c, &a, Some(Fence::Node(2)), &expiring, &r, 0).unwrap(),
        Committed::Applied(Usage { keys: 4, .. })
    ));
    assert_eq!(sqlite::get(&c, &a, &["t".into()], 10).unwrap(), vec![]);
    assert_eq!(sqlite::sweep(&mut c, &a, 10).unwrap(), 1);
    let deleted = Commit {
        changes: [("a".to_string(), None)].into(),
        outbox: None,
    };
    assert_eq!(
        sqlite::commit(&mut c, &a, Some(Fence::Node(2)), &deleted, &r, 0).unwrap(),
        Committed::Applied(Usage {
            keys: 2,
            bytes: 2 + 3
        })
    );

    sqlite::drop(&mut c, &a).unwrap();
    assert!(sqlite::get(&c, &a, &["b".into()], 0).is_err());
}

#[test]
fn names_are_checked() {
    assert!(Tables::new(Some("x\"y"), "p").is_err());
    assert!(Tables::new(None, "Upper").is_err());
    assert!(Tables::new(Some("flwrs"), &Tables::node_prefix("a/b")).is_ok());
}
