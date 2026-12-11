//! What every location backend does alike (tests): writes by `IfExists`,
//! listings, reads from an offset, stat, moves, deletes, files put whole.

use super::*;
use tokio::io::AsyncReadExt;

pub async fn text(loc: &dyn Location, key: &str, offset: u64) -> String {
    let mut s = String::new();
    loc.read(key, offset)
        .await
        .unwrap()
        .read_to_string(&mut s)
        .await
        .unwrap();
    s
}

pub async fn run(loc: &dyn Location) {
    assert!(loc.list("", true).await.unwrap().is_empty());
    assert_eq!(
        loc.put("in/a.csv", b"x,y\n".to_vec(), IfExists::Fail)
            .await
            .unwrap(),
        Written::At("in/a.csv".into())
    );
    assert_eq!(
        loc.put("in/a.csv", b"z".to_vec(), IfExists::Skip)
            .await
            .unwrap(),
        Written::Skipped
    );
    assert_eq!(
        loc.put("in/a.csv", b"z".to_vec(), IfExists::Fail)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Exists
    );
    assert_eq!(
        loc.put("in/a.csv", b"z".to_vec(), IfExists::Unique)
            .await
            .unwrap(),
        Written::At("in/a-1.csv".into())
    );
    loc.put("top.txt", b"hello".to_vec(), IfExists::Overwrite)
        .await
        .unwrap();
    loc.put("top.txt", b"hello".to_vec(), IfExists::Overwrite)
        .await
        .unwrap();
    let mut keys: Vec<String> = loc
        .list("", true)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.key)
        .collect();
    keys.sort();
    assert_eq!(keys, ["in/a-1.csv", "in/a.csv", "top.txt"]);
    assert_eq!(loc.list("", false).await.unwrap().len(), 1);
    assert_eq!(loc.list("in", false).await.unwrap().len(), 2);
    assert_eq!(text(loc, "in/a.csv", 2).await, "y\n");
    assert_eq!(text(loc, "in/a.csv", 4).await, "");
    let entry = loc.stat("top.txt").await.unwrap().unwrap();
    assert_eq!((entry.size, entry.name()), (5, "top.txt"));
    assert!(entry.modify_time.is_some());
    assert_eq!(loc.stat("nope").await.unwrap(), None);
    assert_eq!(
        loc.read("nope", 0).await.err().unwrap().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        loc.put("../x", vec![], IfExists::Overwrite)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Refused
    );

    // Moves: into a new folder; refused onto an existing file.
    loc.rename("in/a.csv", "done/a.csv", IfExists::Fail)
        .await
        .unwrap();
    assert!(loc.stat("in/a.csv").await.unwrap().is_none());
    loc.put("in/b.csv", b"b".to_vec(), IfExists::Fail)
        .await
        .unwrap();
    assert!(
        loc.rename("in/b.csv", "done/a.csv", IfExists::Fail)
            .await
            .is_err()
    );
    assert_eq!(text(loc, "in/b.csv", 0).await, "b"); // still there
    assert_eq!(
        loc.rename("in/b.csv", "done/a.csv", IfExists::Unique)
            .await
            .unwrap(),
        Written::At("done/a-1.csv".into())
    );
    loc.delete("done/a.csv").await.unwrap();
    loc.delete("done/a.csv").await.unwrap();

    // A file from elsewhere.
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("batch.tmp");
    std::fs::write(&outside, "rolled").unwrap();
    loc.put_file("out/batch.csv", &outside, IfExists::Unique)
        .await
        .unwrap();
    assert!(!outside.exists());
    assert_eq!(text(loc, "out/batch.csv", 0).await, "rolled");
}
