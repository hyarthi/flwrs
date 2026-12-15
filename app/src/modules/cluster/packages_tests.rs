use super::*;
use crate::modules::cluster::config::FilesSettings;
use std::time::Duration;

fn settings(root: &Path, grace: Duration) -> FilesSettings {
    FilesSettings {
        location: serde_json::json!({"type": "local", "root": root}),
        secret: None,
        credentials: None,
        ca: None,
        grace,
        share_packages: true,
        max_package_cache_bytes: None,
        max_upload_cache_bytes: None,
    }
}

/// A package with two targets (one for this machine, one for no machine),
/// a probe and a shared file; `extra`: a third target's folder, for merges.
fn manifest(targets: &[&str]) -> String {
    let os = std::env::consts::OS;
    let entries: Vec<String> = targets
        .iter()
        .map(|key| {
            let os = if *key == "here" { os } else { "plan9" };
            format!(r#"{{"key": "{key}", "dir": "targets/{key}", "requires": {{"os": "{os}"}}}}"#)
        })
        .collect();
    format!(
        r#"{{"manifest_version": 3, "id": "pkg", "name": "Pkg", "version": "1.0.0", "type": "SINK",
            "executable": "bin/run", "payload_schemas": {{"in": "schema/in.json"}},
            "probes": [{{"executable": "probe.sh"}}],
            "targets": [{}]}}"#,
        entries.join(", ")
    )
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn unpacked(dir: &Path, targets: &[&str]) {
    write(&dir.join("manifest.json"), &manifest(targets));
    write(&dir.join("schema/in.json"), "{}");
    write(&dir.join("probe.sh"), "#!/bin/sh\necho '{}'\n");
    for key in targets {
        let program = dir.join(format!("targets/{key}/bin/run"));
        write(&program, &format!("program for {key}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

fn parsed(targets: &[&str]) -> Manifest {
    serde_json::from_str(&manifest(targets)).unwrap()
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut files: Vec<String> = scan(dir).unwrap().into_iter().map(|f| f.path).collect();
    files.sort();
    files
}

/// Publish, fetch by scope, a merge that a running node's pin survives,
/// trimming the cache, and garbage collection: one test, since the cache
/// is process-wide.
#[tokio::test]
async fn shared_packages_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    set_root(dir.path().join("plugins/.shared"));
    let root = cache().unwrap().root.clone();
    let shared = SharedFiles::open(&settings(&store, Duration::from_secs(60)))
        .await
        .unwrap();

    // Published: every file once by hash, then the index.
    let staged = dir.path().join("staged");
    unpacked(&staged, &["here", "elsewhere"]);
    let key = publish_dir(&shared, &staged, "pkg", "1.0.0", "a1")
        .await
        .unwrap();
    assert!(key.starts_with("pkg/1.0.0-"), "{key}");
    let again = publish_dir(&shared, &staged, "pkg", "1.0.0", "a1")
        .await
        .unwrap();
    assert_eq!(key, again, "the same files, the same key");

    // Probes only: nothing else.
    let (pin, fetched) = ensure(
        &shared,
        &key,
        "pkg",
        "a1",
        &parsed(&["here", "elsewhere"]),
        Scope::Probes,
    )
    .await
    .unwrap();
    assert!(fetched);
    drop(pin);
    let local = root.join(&key);
    assert_eq!(files_in(&local), ["probe.sh"]);

    // Running: the root files and this machine's target, executable.
    let (running, fetched) = ensure(
        &shared,
        &key,
        "pkg",
        "a1",
        &parsed(&["here", "elsewhere"]),
        Scope::Run,
    )
    .await
    .unwrap();
    assert!(fetched);
    assert_eq!(
        files_in(&local),
        [
            "manifest.json",
            "probe.sh",
            "schema/in.json",
            "targets/here/bin/run"
        ]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(local.join("targets/here/bin/run"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
    }
    let (_, fetched) = ensure(
        &shared,
        &key,
        "pkg",
        "a1",
        &parsed(&["here", "elsewhere"]),
        Scope::Run,
    )
    .await
    .unwrap();
    assert!(!fetched, "already here");

    // A changed file in the cache is fetched again.
    std::fs::write(local.join("schema/in.json"), "{\"changed\": true}").unwrap();
    let (_, fetched) = ensure(
        &shared,
        &key,
        "pkg",
        "a1",
        &parsed(&["here", "elsewhere"]),
        Scope::Run,
    )
    .await
    .unwrap();
    assert!(fetched);
    assert_eq!(
        std::fs::read_to_string(local.join("schema/in.json")).unwrap(),
        "{}"
    );

    // A merge: a new entry, the same archive, only the new target written.
    let upload = dir.path().join("upload");
    unpacked(&upload, &["third"]);
    let merged_manifest = manifest(&["here", "elsewhere", "third"]).into_bytes();
    let merged = publish_merge(
        &shared,
        &key,
        &upload,
        &["targets/third".into()],
        merged_manifest.clone(),
    )
    .await
    .unwrap();
    assert_ne!(merged, key);
    let index = self::index(&shared, &merged).await.unwrap();
    assert_eq!(index.archive_sha256, "a1");
    let paths: Vec<&str> = index.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "manifest.json",
            "probe.sh",
            "schema/in.json",
            "targets/elsewhere/bin/run",
            "targets/here/bin/run",
            "targets/third/bin/run"
        ]
    );
    let manifest_entry = index
        .files
        .iter()
        .find(|f| f.path == "manifest.json")
        .unwrap();
    assert_eq!(manifest_entry.sha256, hex_sha256(&merged_manifest));

    // Trimming: the old entry isn't installed any more, but a running node
    // (pinned by plugin and archive) still uses its folder.
    let live = HashSet::from([merged.clone()]);
    sweep(&live, None).await;
    assert!(local.exists(), "pinned");
    drop(running);
    sweep(&live, None).await;
    assert!(!local.exists(), "no longer installed");
    assert!(!cache().unwrap().index_file(&key).exists());

    // Over the size limit: the least recently used goes, its index stays.
    let (pin, _) = ensure(
        &shared,
        &merged,
        "pkg",
        "a1",
        &parsed(&["here", "elsewhere", "third"]),
        Scope::Run,
    )
    .await
    .unwrap();
    let merged_dir = root.join(&merged);
    assert!(merged_dir.join("targets/here/bin/run").exists());
    sweep(&live, Some(1)).await;
    assert!(merged_dir.exists(), "pinned: kept over the limit");
    drop(pin);
    sweep(&live, Some(1)).await;
    assert!(!merged_dir.exists(), "over the limit");
    assert!(cache().unwrap().index_file(&merged).exists());

    // A tampered index is refused.
    let other = format!("pkg/1.0.0-{}", "0".repeat(32));
    shared
        .put_bytes(&index_key(&other), b"{}".to_vec())
        .await
        .unwrap();
    let e = self::index(&shared, &other).await.unwrap_err();
    assert!(e.contains("doesn't match"), "{e}");
    shared.delete(&index_key(&other)).await.unwrap();

    // Garbage: within the grace nothing goes; past it, the first entry
    // (named by no row) and the files only it listed.
    assert_eq!(collect(&shared, &live).await.unwrap(), (0, 0));
    let past = SharedFiles::open(&settings(&store, Duration::ZERO))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(
        collect(&past, &live).await.unwrap(),
        (1, 1),
        "the old manifest"
    );
    let (indexes, files) = (
        past.list_all(INDEX).await.unwrap().len(),
        past.list_all(BLOBS).await.unwrap().len(),
    );
    assert_eq!((indexes, files), (1, 6));
    // Nothing installed: everything goes.
    assert_eq!(collect(&past, &HashSet::new()).await.unwrap(), (1, 6));
}
