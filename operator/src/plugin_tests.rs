use super::*;
use axum::extract::{Multipart, Path as At, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use flwrs_plugin_kit::storage::s3_test_server::{S3TestServer, SECRET_KEY};
use std::io::Write;

/// As much of a package as the operator looks at.
fn package(id: &str, version: &str) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("manifest.json", options).unwrap();
    // A field this operator can't know: the server's to judge.
    let manifest = json!({ "manifest_version": 9, "id": id, "version": version, "new": 1 });
    zip.write_all(manifest.to_string().as_bytes()).unwrap();
    zip.finish().unwrap().into_inner()
}

/// What a stand-in of the server's plugin API has and was asked.
#[derive(Default)]
struct Hub {
    installed: Mutex<Option<Value>>,
    uploads: Mutex<Vec<&'static str>>,
    /// Refuses uploads with this.
    refuses: Mutex<Option<&'static str>>,
    /// Keeps the first package's hash, as when targets are added.
    merges: Mutex<bool>,
}

type Asked = State<Arc<Hub>>;

async fn take(
    hub: &Hub,
    method: &'static str,
    headers: &HeaderMap,
    mut form: Multipart,
) -> Response {
    assert_eq!(headers["x-flwrs-admin-token"], "admin");
    hub.uploads.lock().push(method);
    let bytes = form.next_field().await.unwrap().unwrap();
    assert_eq!(bytes.name(), Some("file"));
    let bytes = bytes.bytes().await.unwrap();
    if let Some(why) = *hub.refuses.lock() {
        let body = json!({ "error": "refused", "details": [why] }).to_string();
        return (StatusCode::CONFLICT, body).into_response();
    }
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    let manifest: Value = serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
    let mut installed = hub.installed.lock();
    let first = installed.as_ref().filter(|_| *hub.merges.lock());
    let sha256 = first.map_or_else(|| hex::encode(digest), |i| text(i, "archive_sha256"));
    let info = json!({
        "id": manifest["id"], "version": manifest["version"], "archive_sha256": sha256,
    });
    *installed = Some(info.clone());
    info.to_string().into_response()
}

struct Set {
    hub: Arc<Hub>,
    server: Server,
    s3: S3TestServer,
    installer: Installer,
    wanted: Wanted,
    status: PluginStatus,
    dir: tempfile::TempDir,
}

impl Set {
    async fn up() -> Self {
        let hub = Arc::new(Hub::default());
        let app = axum::Router::new()
            .route(
                "/api/plugins/settings",
                get(|| async { json!({ "max_upload_bytes": 10_000 }).to_string() }),
            )
            .route(
                "/api/plugins",
                post(
                    |State(hub): Asked, headers: HeaderMap, form: Multipart| async move {
                        take(&hub, "POST", &headers, form).await
                    },
                ),
            )
            .route(
                "/api/plugins/by-id/{id}",
                get(|State(hub): Asked, At(id): At<String>| async move {
                    match &*hub.installed.lock() {
                        Some(i) if i["id"] == *id => i.to_string().into_response(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                })
                .put(
                    |State(hub): Asked, headers: HeaderMap, form: Multipart| async move {
                        take(&hub, "PUT", &headers, form).await
                    },
                ),
            )
            .with_state(hub.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let dir = tempfile::tempdir().unwrap();
        let s3 = S3TestServer::start(&dir.path().join("s3")).await;
        s3.bucket("packages");
        let location: LocationConfig = serde_json::from_value(s3.location("packages", "")).unwrap();
        let secrets = Secrets {
            secret: Some(SECRET_KEY.into()),
            ..Default::default()
        };
        Self {
            hub,
            server: Server {
                http: reqwest::Client::builder().no_proxy().build().unwrap(),
                base: base.parse().unwrap(),
                key: "key".into(),
                admin_token: "admin".into(),
            },
            s3,
            installer: Installer::new(dir.path().join("scratch")),
            wanted: Wanted {
                id: "readings".into(),
                uid: "u".into(),
                generation: Some(1),
                url: "s3://packages/readings.zip".into(),
                path: "readings.zip".into(),
                location: location.open_with(Path::new("."), &secrets).unwrap(),
                sha256: None,
            },
            status: PluginStatus::default(),
            dir,
        }
    }

    async fn put(&self, bytes: Vec<u8>) {
        use flwrs_plugin_kit::storage::IfExists;
        let location = &self.wanted.location;
        let put = location.put("readings.zip", bytes, IfExists::Overwrite);
        put.await.unwrap();
    }

    /// One look at the plugin; how it stands, and the uploads it took.
    async fn look(&mut self) -> (Result<String, &'static str>, Vec<&'static str>) {
        let kept = self
            .installer
            .keep(&self.wanted, &self.server, &self.status);
        let stands = match kept.await {
            Ok(status) => {
                self.status = status;
                Ok(self.status.version.clone().unwrap())
            }
            Err(p) => Err(p.reason),
        };
        (stands, std::mem::take(&mut *self.hub.uploads.lock()))
    }

    fn scratch(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("scratch")).map_or(0, |d| d.count())
    }
}

fn ok(version: &str) -> Result<String, &'static str> {
    Ok(version.into())
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_the_package() {
    let mut set = Set::up().await;
    assert_eq!(set.look().await, (Err("SourceMissing"), vec![]));
    set.put(package("readings", "1.0.0")).await;
    assert_eq!(set.look().await, (ok("1.0.0"), vec!["POST"]));
    assert_eq!(set.scratch(), 0, "what was read is gone");
    assert_eq!(set.look().await, (ok("1.0.0"), vec![]));
    // Another version, an older one too.
    for version in ["1.1.0", "0.9.0"] {
        set.put(package("readings", version)).await;
        assert_eq!(set.look().await, (ok(version), vec!["PUT"]));
        assert_eq!(set.look().await, (ok(version), vec![]));
    }
    // Changed by hand, and removed by hand: put back.
    set.hub.installed.lock().as_mut().unwrap()["archive_sha256"] = json!("else");
    assert_eq!(set.look().await, (ok("0.9.0"), vec!["PUT"]));
    *set.hub.installed.lock() = None;
    assert_eq!(set.look().await, (ok("0.9.0"), vec!["POST"]));
    // There before the resource: nothing to upload.
    set.status = PluginStatus::default();
    assert_eq!(set.look().await, (ok("0.9.0"), vec![]));
    assert!(set.status.source_etag.is_some());
    // The package goes: an error, and what's installed stays.
    set.wanted.location.delete("readings.zip").await.unwrap();
    assert_eq!(set.look().await, (Err("SourceMissing"), vec![]));
    assert!(set.hub.installed.lock().is_some());
    // The store goes.
    let _ = &set.s3;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merged_package_isnt_installed_again_and_again() {
    let mut set = Set::up().await;
    set.put(package("readings", "1.0.0")).await;
    let _ = set.look().await;
    *set.hub.merges.lock() = true;
    let first = set.status.clone();
    // The same version with something added: the server keeps the first hash.
    let mut more = package("readings", "1.0.0");
    let mut zip = zip::ZipWriter::new_append(std::io::Cursor::new(&mut more)).unwrap();
    zip.start_file("more.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.finish().unwrap();
    set.put(more).await;
    assert_eq!(set.look().await, (ok("1.0.0"), vec!["PUT"]));
    assert_eq!(set.status.installed_sha256, first.installed_sha256);
    assert_ne!(set.status.source_sha256, first.source_sha256);
    assert_eq!(set.look().await, (ok("1.0.0"), vec![]));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_isnt_wanted_isnt_installed() {
    let mut set = Set::up().await;
    set.put(package("another", "1.0.0")).await;
    assert_eq!(set.look().await, (Err("WrongPlugin"), vec![]));
    set.put(b"no ZIP".to_vec()).await;
    assert_eq!(set.look().await, (Err("InvalidPackage"), vec![]));
    set.put(vec![0; 10_001]).await;
    assert_eq!(set.look().await, (Err("Refused"), vec![]));
    let bytes = package("readings", "1.0.0");
    set.put(bytes.clone()).await;
    set.wanted.sha256 = Some("0".repeat(64));
    assert_eq!(set.look().await, (Err("ChecksumMismatch"), vec![]));
    // The right one, in a changed resource.
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
    set.wanted.sha256 = Some(hex::encode(digest));
    set.wanted.generation = Some(2);
    assert_eq!(set.look().await, (ok("1.0.0"), vec!["POST"]));
    // Another content under its name.
    set.put(package("readings", "2.0.0")).await;
    assert_eq!(set.look().await, (Err("ChecksumMismatch"), vec![]));
    assert_eq!(set.scratch(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_package_isnt_sent_again_at_once() {
    let mut set = Set::up().await;
    set.put(package("readings", "1.0.0")).await;
    *set.hub.refuses.lock() = Some("scene x: node y");
    let first = set.installer.keep(&set.wanted, &set.server, &set.status);
    let problem = first.await.unwrap_err();
    assert_eq!(problem.message, "refused: scene x: node y");
    set.hub.uploads.lock().clear();
    assert_eq!(set.look().await, (Err("Refused"), vec![]));
    // Once something changed, it is.
    set.wanted.generation = Some(2);
    assert_eq!(set.look().await, (Err("Refused"), vec!["POST"]));
    *set.hub.refuses.lock() = None;
    set.put(package("readings", "1.0.1")).await;
    assert_eq!(set.look().await, (ok("1.0.1"), vec!["POST"]));
}

fn plugin(name: &str, created: &str, spec: Value) -> Plugin {
    serde_json::from_value(json!({
        "apiVersion": "flwrs.hyarthi.github.io/v1alpha1", "kind": "Plugin",
        "metadata": { "name": name, "namespace": "apps", "creationTimestamp": created },
        "spec": spec,
    }))
    .unwrap()
}

#[test]
fn the_first_resource_has_the_plugin() {
    let source = json!({ "s3": { "bucket": "b", "path": "p.zip" } });
    let named = |cluster: &str| json!({ "clusterName": cluster, "id": "x", "source": source });
    let all: Vec<_> = [
        plugin(
            "x",
            "2026-01-02T00:00:00Z",
            json!({ "clusterName": "c", "source": source }),
        ),
        plugin("older", "2026-01-01T00:00:00Z", named("c")),
        plugin("elsewhere", "2025-01-01T00:00:00Z", named("d")),
    ]
    .map(Arc::new)
    .into();
    let first = |p: &Plugin| first_with_its_id(p, &all);
    assert_eq!(first(&all[0]).as_deref(), Some("older"));
    assert_eq!(first(&all[1]), None);
    assert_eq!(first(&all[2]), None);
}

fn source(source: Value) -> Result<Source, Vec<String>> {
    Source::of(&serde_json::from_value(source).unwrap())
}

#[test]
fn sources_and_their_secrets() {
    let secret = json!({ "name": "s", "key": "k" });
    let url = |s: Value| {
        let s = source(s).unwrap();
        (s.url, s.secret.map(|(_, is)| is))
    };
    assert_eq!(
        url(json!({ "s3": { "bucket": "b", "path": "p/x.zip" } })),
        ("s3://b/p/x.zip".into(), None)
    );
    let minio = json!({
        "bucket": "b", "path": "x.zip", "provider": "minio", "endpoint": "http://minio:9000",
        "accessKeyId": "a", "secretAccessKeyRef": secret,
    });
    assert_eq!(
        url(json!({ "s3": minio })),
        ("s3://b/x.zip".into(), Some(SecretIs::Secret))
    );
    assert_eq!(
        url(json!({ "gcs": { "bucket": "b", "path": "x.zip", "credentialsRef": secret } })),
        ("gcs://b/x.zip".into(), Some(SecretIs::Credentials))
    );
    assert_eq!(
        url(
            json!({ "azure": { "account": "a", "container": "c", "path": "x.zip", "sasTokenRef": secret } })
        ),
        ("azure://a/c/x.zip".into(), Some(SecretIs::Secret))
    );
    for (wrong, says) in [
        (json!({}), "one of s3"),
        (
            json!({ "s3": { "bucket": "b", "path": "x" }, "gcs": { "bucket": "b", "path": "x" } }),
            "one of s3",
        ),
        (json!({ "s3": { "bucket": "b", "path": "" } }), "path"),
        (
            json!({ "s3": { "bucket": "b", "path": "a/../../x" } }),
            "path",
        ),
        (
            json!({ "s3": { "bucket": "b", "path": "x", "accessKeyId": "a" } }),
            "go together",
        ),
        (
            json!({ "azure": { "account": "a", "container": "c", "path": "x", "clientId": "i" } }),
            "clientSecretRef",
        ),
        (
            json!({ "s3": { "bucket": "b", "path": "x", "region": "evil.com/" } }),
            "region",
        ),
        (
            json!({ "s3": { "bucket": "b/plugins/../other", "path": "x" } }),
            "bucket",
        ),
        // The operator's own identity, shown to somebody's server.
        (
            json!({ "s3": { "bucket": "b", "path": "x", "endpoint": "https://evil" } }),
            "Secret is needed",
        ),
        (
            json!({ "gcs": { "bucket": "b", "path": "x", "endpoint": "https://evil" } }),
            "Secret is needed",
        ),
        (
            json!({ "azure": { "account": "a", "container": "c", "path": "x", "endpoint": "https://evil" } }),
            "Secret is needed",
        ),
    ] {
        let problems = source(wrong.clone()).unwrap_err().join("; ");
        assert!(problems.contains(says), "{wrong}: {problems}");
    }
}

#[test]
fn the_operators_own_identity_is_for_listed_locations() {
    let given = [
        "s3://b/plugins/".into(),
        " gcs://whole".into(),
        String::new(),
    ];
    let own = own_sources(&given).unwrap();
    for (url, fine) in [
        ("s3://b/plugins/x.zip", true),
        ("s3://b/plugins-secret/x.zip", false),
        ("s3://b/other/x.zip", false),
        ("s3://bb/plugins/x.zip", false),
        ("gcs://whole/x/y.zip", true),
        ("gcs://wholesale/x.zip", false),
        ("azure://b/plugins/x.zip", false),
    ] {
        assert_eq!(is_within(url, &own), fine, "{url}");
    }
    assert!(!is_within("s3://b/x.zip", &[]));
    for wrong in ["s3://", "b/plugins", "https://b/x", "s3://b/../c", "s3:/"] {
        assert!(own_sources(&[wrong.into()]).is_err(), "{wrong}");
    }
}

#[test]
fn a_status_calls_for_nothing() {
    let spec = json!({ "clusterName": "c", "source": {} });
    let mut p = plugin("x", "2026-01-01T00:00:00Z", spec);
    let first = wanted_change(&p);
    p.status = Some(PluginStatus::default());
    p.metadata.resource_version = Some("2".into());
    assert_eq!(wanted_change(&p), first);
    p.metadata.finalizers = Some(vec!["f".into()]);
    let held = wanted_change(&p);
    assert_ne!(held, first);
    p.metadata.generation = Some(2);
    assert_ne!(wanted_change(&p), held);
}

#[test]
fn durations() {
    assert_eq!(check_every("5m"), Ok(Duration::from_secs(300)));
    assert_eq!(check_every("1h30m"), Ok(Duration::from_secs(5400)));
    for wrong in ["", "5", "9s", "-5m", "soon"] {
        assert!(check_every(wrong).is_err(), "{wrong}");
    }
}
