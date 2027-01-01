//! What every tunnel log backend does alike (its tests run this). `a` and
//! `b` are two instances' backends of one store (the same one where that
//! can't be shared).

use super::{TunnelLogBackend, now_ms};
use crate::modules::hub::wire::DataEvent;
use crate::modules::tunnel::StartFrom;
use flwrs_core::store::StoreError;

fn event(n: usize) -> (DataEvent, usize) {
    (
        DataEvent {
            body: format!("e{n}").into(),
            attempt: 1,
            ..Default::default()
        },
        10,
    )
}

fn bodies(read: &super::Read) -> Vec<String> {
    read.rows
        .iter()
        .map(|r| String::from_utf8_lossy(&r.event.as_ref().unwrap().body).into_owned())
        .collect()
}

pub(crate) async fn run(a: &dyn TunnelLogBackend, b: &dyn TunnelLogBackend) {
    // Unique per run: a shared database may hold earlier runs' tunnels.
    let id = format!("plant/line:{}", ulid::Ulid::generate());
    let log = a.open(&id).await.unwrap();
    assert!(a.tunnels().await.unwrap().contains(&id));

    // Dense seqs, in batches.
    let now = now_ms();
    assert_eq!(
        log.append(&[event(1), event(2)], now, None).await.unwrap(),
        2
    );
    assert_eq!(log.append(&[event(3)], now, None).await.unwrap(), 3);
    let read = log.read(0, 10, u64::MAX).await.unwrap();
    assert_eq!(bodies(&read), ["e1", "e2", "e3"]);
    assert_eq!(
        read.rows.iter().map(|r| r.seq).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!((read.skipped, read.last_seq), (0, 3));
    let read = log.read(1, 1, u64::MAX).await.unwrap();
    assert_eq!(bodies(&read), ["e2"]);
    // By bytes: at least one.
    assert_eq!(bodies(&log.read(0, 10, 15).await.unwrap()), ["e1"]);
    assert_eq!(bodies(&log.read(0, 10, 1).await.unwrap()), ["e1"]);
    assert!(log.read(3, 10, u64::MAX).await.unwrap().rows.is_empty());
    let figures = log.figures().await.unwrap();
    assert_eq!((figures.last_seq, figures.bytes), (3, 30));

    // Readers: where they start, then where they are.
    assert_eq!(
        log.open_reader("late", StartFrom::Latest, None)
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        log.open_reader("all", StartFrom::Earliest, None)
            .await
            .unwrap(),
        0
    );
    log.confirm("all", 2, None).await.unwrap();
    log.confirm("all", 1, None).await.unwrap(); // never back
    assert_eq!(
        log.open_reader("all", StartFrom::Latest, None)
            .await
            .unwrap(),
        2
    );
    assert!(log.confirm("nobody", 1, None).await.is_err());
    let readers = log.readers().await.unwrap();
    assert_eq!(
        readers
            .iter()
            .map(|r| (r.reader.as_str(), r.position))
            .collect::<Vec<_>>(),
        [("all", 2), ("late", 3)]
    );
    log.drop_readers(&["late".into()]).await.unwrap();
    assert_eq!(log.readers().await.unwrap().len(), 1);

    // Retention by age, then by size: what a reader behind it skips.
    let later = now + 60_000;
    log.append(&[event(4), event(5), event(6)], later, None)
        .await
        .unwrap();
    assert_eq!(log.trim(now + 1, u64::MAX).await.unwrap(), 3);
    let read = log.read(2, 10, u64::MAX).await.unwrap();
    assert_eq!(
        (bodies(&read), read.skipped),
        (vec!["e4".into(), "e5".into(), "e6".into()], 1)
    );
    assert_eq!(log.trim(0, 20).await.unwrap(), 1);
    let read = log.read(2, 10, u64::MAX).await.unwrap();
    assert_eq!(
        (bodies(&read), read.skipped),
        (vec!["e5".into(), "e6".into()], 2)
    );
    assert_eq!(log.figures().await.unwrap().bytes, 20);
    // Earliest after a trim: before the oldest kept.
    assert_eq!(
        log.open_reader("new", StartFrom::Earliest, None)
            .await
            .unwrap(),
        4
    );
    // Everything trimmed: the reader skips to the end.
    assert_eq!(log.trim(later + 1, u64::MAX).await.unwrap(), 2);
    let read = log.read(4, 10, u64::MAX).await.unwrap();
    assert!(read.rows.is_empty());
    assert_eq!((read.skipped, read.last_seq), (2, 6));
    assert_eq!(
        log.open_reader("empty", StartFrom::Earliest, None)
            .await
            .unwrap(),
        6
    );

    // Fencing: a writer and a reader taken over by a higher epoch.
    fn fenced<T>(r: Result<T, StoreError>) -> bool {
        matches!(r, Err(StoreError::Fenced(_)))
    }
    let other = b.open(&id).await.unwrap();
    log.claim_writer(Some(2)).await.unwrap();
    assert_eq!(log.append(&[event(7)], later, Some(2)).await.unwrap(), 7);
    other.claim_writer(Some(3)).await.unwrap();
    assert!(fenced(log.append(&[event(8)], later, Some(2)).await));
    assert!(fenced(log.claim_writer(Some(2)).await));
    assert!(fenced(log.claim_writer(Some(0)).await));
    assert_eq!(other.append(&[event(8)], later, Some(3)).await.unwrap(), 8);
    assert_eq!(
        log.open_reader("src", StartFrom::Latest, Some(4))
            .await
            .unwrap(),
        8
    );
    log.confirm("src", 8, Some(4)).await.unwrap();
    assert_eq!(
        other
            .open_reader("src", StartFrom::Latest, Some(5))
            .await
            .unwrap(),
        8
    );
    assert!(fenced(log.confirm("src", 9, Some(4)).await));
    assert!(fenced(
        log.open_reader("src", StartFrom::Latest, Some(4)).await
    ));
    other.confirm("src", 9, Some(5)).await.unwrap();

    // Gone: dropped, and open again from nothing.
    a.drop_tunnel(&id).await.unwrap();
    a.drop_tunnel(&id).await.unwrap();
    assert!(!a.tunnels().await.unwrap().contains(&id));
    let again = b.open(&id).await.unwrap();
    assert_eq!(again.figures().await.unwrap().last_seq, 0);
    assert!(again.readers().await.unwrap().is_empty());
    b.drop_tunnel(&id).await.unwrap();
}

/// Events appended while they're read are all read, none taken for a gap:
/// every backend. `a` and `b` share the store; initialized.
pub(crate) async fn check_reading_while_appending(
    a: &dyn TunnelLogBackend,
    b: &dyn TunnelLogBackend,
) {
    const EVENTS: i64 = 300;
    let id = format!("busy-{}", ulid::Ulid::generate());
    let (writer, reader) = (a.open(&id).await.unwrap(), b.open(&id).await.unwrap());
    let append = async {
        for _ in 0..EVENTS {
            writer.append(&[event(1)], now_ms(), None).await.unwrap();
        }
    };
    let read = async {
        let mut position = 0;
        while position < EVENTS {
            let read = reader.read(position, 10, u64::MAX).await.unwrap();
            assert_eq!(read.skipped, 0, "after {position}");
            for row in &read.rows {
                assert_eq!(row.seq, position + 1);
                position = row.seq;
            }
            assert!(read.last_seq >= position);
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(append, read)
    })
    .await
    .expect("everything appended is read");
    drop((writer, reader));
    a.drop_tunnel(&id).await.unwrap();
}

/// Several writers (a partitioned scene's hosts), each with its slots:
/// every database backend. `b`: initialized.
#[cfg_attr(
    not(any(feature = "postgres", feature = "mysql")),
    allow(dead_code, reason = "several writers: cluster mode's stores only")
)]
pub(crate) async fn check_writers(b: &dyn TunnelLogBackend) {
    let id = format!("writers-{}", ulid::Ulid::generate());
    let fenced = |r: Result<i64, StoreError>| matches!(r, Err(StoreError::Fenced(_)));
    let (one, two) = (b.open(&id).await.unwrap(), b.open(&id).await.unwrap());
    let now = now_ms();
    // The only host of a scene that isn't partitioned yet.
    one.claim_writer(Some(4)).await.unwrap();
    assert_eq!(one.append(&[event(1)], now, Some(4)).await.unwrap(), 1);
    // Two hosts, their slots' epochs apart; one numbering.
    let a = [(0, 5), (1, 5)];
    assert_eq!(two.append_slots(&[event(2)], now, &a).await.unwrap(), 2);
    let b2 = [(2, 1), (3, 1)];
    assert_eq!(one.append_slots(&[event(3)], now, &b2).await.unwrap(), 3);
    assert_eq!(two.append_slots(&[event(4)], now, &a).await.unwrap(), 4);
    // The former only host is fenced out by slot 0's.
    assert!(fenced(one.append(&[event(9)], now, Some(4)).await));
    // Slot 2 moves: its previous host can't append it any more, nothing of
    // such a batch is kept, and it goes on with what it still holds.
    let moved = [(2, 2)];
    assert_eq!(two.append_slots(&[event(5)], now, &moved).await.unwrap(), 5);
    assert!(fenced(one.append_slots(&[event(9)], now, &b2).await));
    let left = [(3, 1)];
    assert_eq!(one.append_slots(&[event(6)], now, &left).await.unwrap(), 6);
    assert!(fenced(one.append_slots(&[event(9)], now, &[(7, 0)]).await));
    let read = one.read(0, 10, u64::MAX).await.unwrap();
    assert_eq!(bodies(&read), ["e1", "e2", "e3", "e4", "e5", "e6"]);
    // Whole again: above slot 0's epoch.
    two.claim_writer(Some(6)).await.unwrap();
    assert_eq!(two.append(&[event(7)], now, Some(6)).await.unwrap(), 7);
    drop((one, two));
    b.drop_tunnel(&id).await.unwrap();
    // Made again, it starts over: its slots' epochs went too.
    let log = b.open(&id).await.unwrap();
    assert_eq!(log.append_slots(&[event(1)], now, &left).await.unwrap(), 1);
    b.drop_tunnel(&id).await.unwrap();
}
