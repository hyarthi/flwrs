//! Cluster mode, end to end: several server processes on one backbone,
//! with short leases (3 s): membership, one assigner, an instance waiting
//! for an id another holds, the change feed (a scene made on one instance in
//! another's live list), failover after a kill, a graceful leave; a remote
//! plugin given an instance that doesn't run its scene, redirected to the
//! one that does, and following the scene when its owner dies.
//!
//! The refusals and the single-server probes always run. The backbone tests
//! run when `FLWRS_TEST_POSTGRES`, `FLWRS_TEST_MYSQL` or `FLWRS_TEST_MARIADB`
//! names a server (as the other database tests; MySQL / MariaDB: a user that
//! may create databases); their `cl_…` schemas / databases are dropped when
//! each test ends (also when it fails).

mod common;

use common::{
    Server, base_config, call, free_port, install, package, run_to_exit, server_binary, spawn,
    start_server, target_dir, unique_name, wait_for_port, wait_ready,
};
use reqwest::Method;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// The cluster's secret in these tests.
const SECRET: &str = "e2e-cluster-secret-0123456789";
/// Longer than a lease and the checks after it, with room for a busy machine.
const FAILOVER: Duration = Duration::from_secs(30);

#[test]
fn cluster_mode_refuses_sqlite_and_needs_an_instance_id() {
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        "{}\n[db.main]\nfilename = \"main.db\"\n\n[cluster]\nenabled = true\n",
        base_config(free_port())
    );
    let (status, output) = run_to_exit(dir.path(), &server_binary(), &config);
    // `main` prints its error with `Debug`: quotes come escaped.
    let output = output.replace("\\\"", "\"");
    assert!(!status.success(), "{output}");
    for expected in [
        "no instance id: set [cluster] instance_id or FLWRS_INSTANCE_ID",
        "[db.main] store \"sqlite\" is a SQLite store",
        "[db.cluster] store \"sqlite\" is a SQLite store",
        "[director] queue_store \"sqlite\" is a SQLite store",
    ] {
        assert!(output.contains(expected), "{expected:?} in:\n{output}");
    }
    assert!(
        !dir.path().join("main.db").exists(),
        "nothing opened before the refusal"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_server_answers_its_probes() {
    let dir = tempfile::tempdir().unwrap();
    let server = start_server(dir.path(), &server_binary());
    let client = reqwest::Client::new();
    let (status, body) = call(
        &client,
        Method::GET,
        &format!("{}/health/live", server.base),
        None,
    )
    .await;
    assert_eq!((status, body), (200, json!({"status": "live"})));
    let ready = wait_ready(&client, &server).await;
    assert_eq!(
        ready,
        json!({"status": "ready", "checks": {"main_db": "ok", "director": "ok"}})
    );
    let (status, info) = call(
        &client,
        Method::GET,
        &format!("{}/server/info", server.base),
        None,
    )
    .await;
    assert_eq!(status, 200, "{info}");
    assert_eq!(info["instance_id"], Value::Null);
}

/// A shared store as `[stores.shared]` in a config.
struct Backbone {
    backend: &'static str,
    url: String,
    tls: &'static str,
}

/// Drops the schemas / databases the cluster made under `prefix` (main,
/// cluster, queues) when dropped: declared before the servers, so they're
/// stopped first.
fn dropped_after(backbone: &Backbone, prefix: &str) -> flwrs_core::testing::Cleanup {
    let names = ["main", "cluster", "queues"].map(|n| format!("{prefix}_{n}"));
    let mut all = flwrs_core::testing::Cleanup::none();
    for name in names {
        all = all.and(match backbone.backend {
            "postgres" => {
                let mut store = flwrs_core::store::PostgresStore::at(&backbone.url);
                if backbone.tls == "disable" {
                    store.tls = flwrs_core::store::PostgresTls::Disable;
                }
                flwrs_core::postgres::drop_schema_later(&store, &name)
            }
            _ => {
                let mut store = flwrs_core::store::MysqlStore::at(&backbone.url);
                store.tls = flwrs_core::store::PostgresTls::Disable;
                flwrs_core::mysql::drop_database_later(&store, &name)
            }
        });
    }
    all
}

fn postgres() -> Option<Backbone> {
    let url = std::env::var("FLWRS_TEST_POSTGRES").ok()?;
    let tls = if url.contains("sslmode=require") {
        "verify_full"
    } else {
        "disable"
    };
    Some(Backbone {
        backend: "postgres",
        url,
        tls,
    })
}

fn mysql(var: &str) -> Option<Backbone> {
    let url = std::env::var(var).ok()?;
    // The server works in databases of its own: the URL's isn't needed.
    let start = url.find("://").map_or(0, |i| i + 3);
    let url = match url[start..].find('/') {
        Some(i) => url[..start + i].to_string(),
        None => url,
    };
    Some(Backbone {
        backend: "mysql",
        url,
        tls: "disable",
    })
}

/// One instance's config: everything in `shared` (the main and cluster
/// databases and node queues, under names starting with `prefix`).
/// The folder every instance of a run keeps its shared files in.
fn shared_files(prefix: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("{prefix}_files"))
}

fn cluster_config(port: u16, backbone: &Backbone, prefix: &str, id: Option<&str>) -> String {
    let id = id.map_or(String::new(), |id| format!("instance_id = \"{id}\"\n"));
    // Asked for, and still off: cluster mode never edits the file.
    let base = base_config(port).replace("[http]\n", "[http]\nconfig_edit = true\n");
    format!(
        r#"{base}
[stores.shared]
backend = "{backend}"
url = "{url}"
tls = "{tls}"

[db.main]
store = "shared"
schema = "{prefix}_main"

[db.cluster]
schema = "{prefix}_cluster"

[director]
queue_store = "shared"
queue_schema = "{prefix}_queues"
plugin_threads = 1
nodes_dir = "nodes"
files_dir = "files"

[cluster]
enabled = true
{id}secret = "{secret}"
labels = {{ api = "{port}" }}
lease_ttl = "3s"
lease_renew_every = "1s"
check_every = "1s"

[cluster.internal]
host = "127.0.0.1"
port = 0

[cluster.files]
type = "local"
root = "{files}"
"#,
        files = shared_files(prefix)
            .display()
            .to_string()
            .replace('\\', "/"),
        secret = SECRET,
        base = base,
        port = port,
        backend = backbone.backend,
        url = backbone.url,
        tls = backbone.tls,
    )
}

/// `GET` on a server's API: the status and the answer.
async fn get(client: &reqwest::Client, server: &Server, path: &str) -> (u16, Value) {
    call(client, Method::GET, &format!("{}{path}", server.base), None).await
}

/// The cluster as `server` lists it: `/cluster/instances` with every
/// scene's placement under `placements` (`/cluster/placements`).
async fn cluster_view(client: &reqwest::Client, server: &Server) -> (u16, Value) {
    let (status, mut body) = get(client, server, "/cluster/instances?limit=200").await;
    if status != 200 {
        return (status, body);
    }
    let (status, placements) = get(client, server, "/cluster/placements?limit=200").await;
    if status != 200 {
        return (status, placements);
    }
    body["placements"] = placements["placements"].clone();
    (status, body)
}

/// Polls `server`'s cluster view ([`cluster_view`]) until `check` holds;
/// the answer.
async fn until_instances(
    client: &reqwest::Client,
    server: &Server,
    what: &str,
    check: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, body) = cluster_view(client, server).await;
        if status == 200 && check(&body) {
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "never {what}; last: {status} {body:#}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The ids of the live instances, and of the one holding the assigner lease.
fn live(body: &Value) -> (Vec<String>, Vec<String>) {
    let list = body["instances"].as_array().cloned().unwrap_or_default();
    let alive = list
        .iter()
        .filter(|i| i["alive"] == json!(true))
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    let assigners = list
        .iter()
        .filter(|i| i["assigner"] == json!(true))
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    (alive, assigners)
}

/// Three instances start at once on one backbone (so their migrations of
/// the main and cluster databases race), each becomes ready with the
/// cluster database checked, and each knows its own id: one from the
/// config, one from `FLWRS_INSTANCE_ID` overriding the config. Then the
/// cluster's own life: see [`cluster_life`].
async fn three_instances_share(backbone: Backbone) {
    let binary = server_binary();
    let prefix = unique_name("cl");
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let (config_id, env): (Option<String>, Vec<(&str, String)>) = match i {
            0 => (Some("node-0".into()), vec![]),
            1 => (
                Some("overridden".into()),
                vec![("FLWRS_INSTANCE_ID", "node-1".into())],
            ),
            _ => (None, vec![("FLWRS_INSTANCE_ID", format!("node-{i}"))]),
        };
        let config = cluster_config(port, &backbone, &prefix, config_id.as_deref());
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        servers.push((port, spawn(dir.path(), &binary, &config, port, &env)));
    }
    let client = reqwest::Client::new();
    for (i, (port, server)) in servers.iter().enumerate() {
        wait_for_port(*port, "an instance");
        let ready = wait_ready(&client, server).await;
        assert_eq!(
            ready,
            json!({"status": "ready", "checks": {"main_db": "ok", "director": "ok", "cluster_db": "ok", "cluster": "ok"}}),
            "instance {i}"
        );
        let (status, info) = call(
            &client,
            Method::GET,
            &format!("{}/server/info", server.base),
            None,
        )
        .await;
        assert_eq!(status, 200, "{info}");
        assert_eq!(info["instance_id"], json!(format!("node-{i}")));
        assert_eq!(info["config_edit"], json!(false), "{info}");
        let (status, config) = call(
            &client,
            Method::GET,
            &format!("{}/server/config", server.base),
            None,
        )
        .await;
        assert_eq!(status, 200, "{config}");
        assert_eq!(config["editable"], json!(false));
        assert!(
            config["read_only_reason"]
                .as_str()
                .is_some_and(|r| r.starts_with("cluster mode")),
            "{config}"
        );
        assert!(
            info["features"]
                .as_array()
                .unwrap()
                .contains(&json!("cluster")),
            "{info}"
        );
    }
    cluster_life(
        &client,
        &backbone,
        &prefix,
        servers.into_iter().map(|(_, s)| s).collect(),
    )
    .await;
}

/// The server page pinned to an instance (`X-Flwrs-Instance`): whichever
/// instance takes the call, the pinned one answers (and says so); an
/// instance that isn't live is a 404.
async fn pinned_server_page(client: &reqwest::Client, servers: &[Server]) {
    for (i, server) in servers.iter().enumerate() {
        for j in 0..servers.len() {
            let target = format!("node-{j}");
            for path in ["/server/info", "/server/capabilities"] {
                let response = client
                    .get(format!("{}{path}", server.base))
                    .header("x-flwrs-instance", &target)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200, "node-{i} asked for {target}{path}");
                assert_eq!(
                    response.headers()["x-flwrs-instance"],
                    target.as_str(),
                    "node-{i} asked for {target}{path}"
                );
                let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
                if path == "/server/info" {
                    assert_eq!(body["instance_id"], json!(target), "via node-{i}");
                }
            }
        }
        let response = client
            .get(format!("{}/server/info", server.base))
            .header("x-flwrs-instance", "nobody")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "node-{i}");
        // Only the server page is pinned: other calls are answered here.
        let response = client
            .get(format!("{}/scenes", server.base))
            .header("x-flwrs-instance", "nobody")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "node-{i}");
        assert_eq!(
            response.headers()["x-flwrs-instance"],
            format!("node-{i}").as_str()
        );
    }
}

/// With three instances running: all see each other and one assigner; a
/// fourth with a live instance's id waits (not ready, the issue listed);
/// the assigner killed, the others see it dead and another takes over; one
/// stopped gracefully is listed as left at once.
async fn cluster_life(
    client: &reqwest::Client,
    backbone: &Backbone,
    prefix: &str,
    mut servers: Vec<Server>,
) {
    let all = ["node-0", "node-1", "node-2"];
    let body = until_instances(client, &servers[0], "3 live, one assigner", |b| {
        let (alive, assigners) = live(b);
        alive == all && assigners.len() == 1
    })
    .await;
    let assigner = live(&body).1[0].clone();
    for server in &servers[1..] {
        until_instances(client, server, "the same view", |b| {
            live(b) == (all.map(String::from).to_vec(), vec![assigner.clone()])
        })
        .await;
    }
    pinned_server_page(client, &servers).await;
    // The change feed: a scene made on one instance shows up in another's
    // live list.
    let mut stream = client
        .get(format!("{}/scenes/stream", servers[2].base))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    let name = unique_name("feed");
    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut created = false;
    let mut scene_id = String::new();
    while !seen.contains(&name) {
        let left = deadline.saturating_duration_since(Instant::now());
        let chunk = tokio::time::timeout(left, stream.chunk())
            .await
            .unwrap_or_else(|_| panic!("node-2 never listed {name}: {seen}"))
            .unwrap()
            .expect("the stream goes on");
        seen.push_str(&String::from_utf8_lossy(&chunk));
        if !created && seen.contains("event: scenes") {
            let (status, scene) = call(
                client,
                Method::POST,
                &format!("{}/scenes", servers[0].base),
                Some(json!({"name": name})),
            )
            .await;
            assert!(status < 300, "{status} {scene}");
            created = true;
            scene_id = scene["id"].as_str().unwrap().to_string();
        }
    }
    drop(stream);

    // Shared files: a file uploaded to a node on one instance, read from
    // another (fetched from the shared folder into its own cache).
    let scene = format!("{}/scenes/by-id/{scene_id}", servers[0].base);
    let (status, node) = call(
        client,
        Method::POST,
        &format!("{scene}/nodes"),
        Some(
            json!({"plugin_id": "flwrs.tunnel-sink", "config": {"launch": "local",
            "launch_args": {"broadcast_id": unique_name("files"),
                "schema": {"fields": [{"key": "text", "type": "STRING"}]}}}}),
        ),
    )
    .await;
    assert!(status < 300, "{status} {node}");
    let node_id = node["id"].as_str().unwrap();
    let path = format!("scenes/by-id/{scene_id}/nodes/by-id/{node_id}/uploads/model.bin");
    let put = client
        .put(format!("{}/{path}", servers[0].base))
        .body("shared weights")
        .send()
        .await
        .unwrap();
    assert!(put.status().is_success(), "{}", put.text().await.unwrap());
    let got = client
        .get(format!("{}/{path}/content", servers[1].base))
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), 200);
    assert_eq!(got.text().await.unwrap(), "shared weights");

    // A plugin registered on one instance is in the shared store: another
    // fetches it to serve its files.
    let mut definition = serde_json::json!({
        "manifest": {"manifest_version": 2, "id": "far-sensor", "name": "Far sensor",
                     "version": "1.0.0", "type": "SOURCE", "launch": "remote",
                     "payload_schemas": {"out": "schema/out.json"},
                     "ui": {"docs": "README.md"}},
        "files": {
            "schema/out.json": {"json": {"fields": [{"key": "t", "type": "F64"}]}},
            "README.md": {"text": "# Far sensor"}
        }
    });
    let (status, plugin) = call(
        client,
        Method::POST,
        &format!("{}/plugins/remote", servers[0].base),
        Some(definition.clone()),
    )
    .await;
    assert!(status < 300, "{status} {plugin}");
    for server in &servers[1..] {
        let docs = client
            .get(format!("{}/plugins/by-id/far-sensor/ui/docs", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(docs.status(), 200);
        assert_eq!(docs.text().await.unwrap(), "# Far sensor");
        let (status, got) = get(client, server, "/plugins/by-id/far-sensor/definition").await;
        assert_eq!(status, 200, "{got}");
        assert_eq!(got["files"]["README.md"]["text"], "# Far sensor", "{got}");
    }
    // Upgraded on another instance: a new entry in the store.
    definition["manifest"]["version"] = json!("1.1.0");
    definition["files"]["README.md"]["text"] = json!("# Far sensor 1.1");
    let (status, plugin) = call(
        client,
        Method::PUT,
        &format!("{}/plugins/by-id/far-sensor/definition", servers[1].base),
        Some(definition),
    )
    .await;
    assert!(status < 300, "{status} {plugin}");
    for server in [&servers[0], &servers[2]] {
        let docs = client
            .get(format!("{}/plugins/by-id/far-sensor/ui/docs", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(docs.text().await.unwrap(), "# Far sensor 1.1");
    }
    let _ = std::fs::remove_dir_all(shared_files(prefix));

    assert_eq!(body["self"]["instance_id"], "node-0", "{body:#}");
    assert_eq!(body["self"]["state"], "active", "{body:#}");
    assert!(
        body["instances"][0]["addresses"]["internal"]
            .as_str()
            .is_some_and(|a| a.starts_with("127.0.0.1:")),
        "{body:#}"
    );

    let scenes = scenes_spread(client, &servers).await;
    tunnels_need_one_instance(client, &servers).await;
    #[cfg(unix)]
    let assigner = paused_owner(client, &servers).await;
    drained(client, &servers, &scenes).await;

    // A newcomer with node-1's id waits while node-1 lives.
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let config = cluster_config(port, backbone, prefix, Some("node-1"));
    let duplicate = spawn(dir.path(), &server_binary(), &config, port, &[]);
    wait_for_port(port, "the duplicate");
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, ready) = get(client, &duplicate, "/health/ready").await;
        if status == 503 && ready["checks"]["cluster"] == "failed" {
            assert_eq!(ready["checks"]["cluster_db"], "ok", "{ready}");
            break;
        }
        assert!(Instant::now() < deadline, "the duplicate: {status} {ready}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, issues) = get(client, &servers[0], "/cluster/issues").await;
    assert_eq!(status, 200, "{issues}");
    assert!(
        issues["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["instance_id"] == "node-1"
                && i["kind"] == "duplicate_id"
                && i["resolve_time"].is_null()),
        "{issues:#}"
    );
    let (_, own) = get(client, &duplicate, "/cluster/instances").await;
    assert_eq!(own["self"]["state"], "waiting", "{own:#}");
    drop(duplicate);

    // The assigner dies: the others see it dead, and one of them takes over.
    let index = all.iter().position(|id| *id == assigner).unwrap();
    let mut dead = servers.remove(index);
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    let rest: Vec<String> = all
        .iter()
        .filter(|id| **id != assigner)
        .map(|id| id.to_string())
        .collect();
    let body = until_instances(client, &servers[0], "a new assigner", |b| {
        let (alive, assigners) = live(b);
        alive == rest && assigners.len() == 1 && assigners[0] != assigner
    })
    .await;
    let killed = body["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(assigner))
        .unwrap();
    assert_eq!(killed["state"], "active", "dead, not left: {body:#}");
    // Its scenes move to the others once its leases run out.
    until_instances(client, &servers[0], "the dead one's scenes moved", |b| {
        placed(b, &scenes).is_some_and(|on| on.values().all(|i| rest.contains(i)))
    })
    .await;

    // One stops gracefully: it's listed as left at once.
    #[cfg(unix)]
    {
        let mut leaving = servers.pop().unwrap();
        let id = rest[1].clone();
        common::stop_gracefully(&mut leaving);
        let (status, body) = get(client, &servers[0], "/cluster/instances").await;
        assert_eq!(status, 200, "{body}");
        let row = body["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == json!(id))
            .unwrap()
            .clone();
        assert_eq!(
            (row["state"].clone(), row["alive"].clone()),
            (json!("left"), json!(false)),
            "{body:#}"
        );
        until_instances(client, &servers[0], "the survivor alone, assigner", |b| {
            live(b) == (vec![rest[0].clone()], vec![rest[0].clone()])
        })
        .await;
    }
}

/// An instance drained through another's API: its scenes move to the
/// others, it stays ready and says it's draining; undrained, it's active.
async fn drained(client: &reqwest::Client, servers: &[Server], scenes: &[String]) {
    let (_, body) = cluster_view(client, &servers[0]).await;
    let assigner = live(&body).1[0].clone();
    let on = placed(&body, scenes).expect("placed");
    // One running scenes, not the assigner.
    let target = on
        .values()
        .find(|i| **i != assigner)
        .expect("a scene off the assigner")
        .clone();
    let index: usize = target.strip_prefix("node-").unwrap().parse().unwrap();
    let other = servers
        .iter()
        .find(|s| s.base != servers[index].base)
        .unwrap();
    let path = format!("{}/cluster/instances/by-id/{target}/drain", other.base);
    let (status, body) = call(client, Method::POST, &path, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "draining", "{body}");
    until_instances(client, &servers[0], "the drained one's scenes moved", |b| {
        placed(b, scenes).is_some_and(|on| on.values().all(|i| *i != target))
    })
    .await;
    let (status, own) = get(client, &servers[index], "/cluster/instances").await;
    assert_eq!(status, 200, "{own}");
    assert_eq!(own["self"]["state"], "draining", "{own:#}");
    let row = own["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(target))
        .unwrap();
    assert_eq!(row["state"], "draining", "{own:#}");
    let (status, ready) = get(client, &servers[index], "/health/ready").await;
    assert_eq!(status, 200, "still ready while draining: {ready}");
    let (status, body) = call(client, Method::DELETE, &path, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "active", "{body}");
    until_instances(client, &servers[index], "active again", |b| {
        b["self"]["state"] == "active"
    })
    .await;
    let (status, body) = call(
        client,
        Method::POST,
        &format!("{}/cluster/instances/by-id/nobody/drain", other.base),
        None,
    )
    .await;
    assert_eq!(status, 404, "{body}");
}

/// Where each of `scenes` runs: assigned and its lease held by the same
/// instance; `None` while any isn't.
fn placed(body: &Value, scenes: &[String]) -> Option<std::collections::BTreeMap<String, String>> {
    let rows = body["placements"].as_array()?;
    let mut on = std::collections::BTreeMap::new();
    for scene in scenes {
        let row = rows.iter().find(|p| p["scene_id"] == json!(scene))?;
        let to = row["instance_id"].as_str()?;
        if row["running_on"] != json!(to) {
            return None;
        }
        on.insert(scene.clone(), to.to_string());
    }
    Some(on)
}

/// The scene's status as `server` reports it.
async fn scene_status(client: &reqwest::Client, server: &Server, scene: &str) -> Value {
    let (status, body) = get(client, server, &format!("/scenes/by-id/{scene}/status")).await;
    assert_eq!(status, 200, "{body}");
    body
}

/// Polls until `server`'s overview (the cluster's, merged from every
/// instance's reports) shows `scene` once, running on `owner`, and lists
/// every instance.
async fn overview_shows_on(client: &reqwest::Client, server: &Server, scene: &str, owner: &str) {
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, body) = get(client, server, "/status").await;
        assert_eq!(status, 200, "{body}");
        let rows: Vec<&Value> = body["scenes"]
            .as_array()
            .map(|scenes| {
                scenes
                    .iter()
                    .filter(|s| s["scene_id"] == json!(scene))
                    .collect()
            })
            .unwrap_or_default();
        let instances = body["instances"].as_array().map_or(0, Vec::len);
        if rows.len() == 1
            && rows[0]["state"] == "RUNNING"
            && rows[0]["instance_id"] == json!(owner)
            && instances == 3
        {
            return;
        }
        assert!(Instant::now() < deadline, "not shown on {owner}: {body:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Polls until `server` reports `scene`'s status as `check` wants it.
async fn until_status(
    client: &reqwest::Client,
    server: &Server,
    scene: &str,
    what: &str,
    check: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + FAILOVER;
    loop {
        let body = scene_status(client, server, scene).await;
        if check(&body) {
            return body;
        }
        assert!(Instant::now() < deadline, "never {what}: {body:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Six enabled scenes spread two per instance, each run by its owner only;
/// a change made on another instance reloads it on its owner; a scene
/// requiring a label nobody has runs nowhere, with the reason, until the
/// requirement goes. The scenes' ids.
async fn scenes_spread(client: &reqwest::Client, servers: &[Server]) -> Vec<String> {
    let mut scenes = vec![];
    for i in 0..6 {
        let server = &servers[i % servers.len()];
        let (status, scene) = call(
            client,
            Method::POST,
            &format!("{}/scenes", server.base),
            Some(json!({"name": unique_name("spread")})),
        )
        .await;
        assert!(status < 300, "{status} {scene}");
        let id = scene["id"].as_str().unwrap().to_string();
        let (status, body) = call(
            client,
            Method::POST,
            &format!("{}/scenes/by-id/{id}/enable", server.base),
            None,
        )
        .await;
        assert!(status < 300, "{status} {body}");
        scenes.push(id);
    }
    let body = until_instances(client, &servers[0], "six scenes placed", |b| {
        placed(b, &scenes).is_some()
    })
    .await;
    let on = placed(&body, &scenes).unwrap();
    let mut per: std::collections::BTreeMap<&str, usize> = Default::default();
    for instance in on.values() {
        *per.entry(instance).or_default() += 1;
    }
    assert_eq!(
        per.values().copied().collect::<Vec<_>>(),
        [2, 2, 2],
        "{on:?}"
    );
    let server_of = |instance: &str| {
        let i: usize = instance.strip_prefix("node-").unwrap().parse().unwrap();
        &servers[i]
    };
    // Run by its owner, stopped elsewhere.
    let scene = &scenes[0];
    let owner = server_of(&on[scene]);
    let other = servers.iter().find(|s| s.base != owner.base).unwrap();
    until_status(client, owner, scene, "running on its owner", |b| {
        b["state"] == "RUNNING" && b["placement"]["here"] == json!(true)
    })
    .await;
    // Asked of another instance, the owner answers (the request passed on).
    let elsewhere = scene_status(client, other, scene).await;
    assert_eq!(elsewhere["state"], "RUNNING", "{elsewhere:#}");
    assert_eq!(elsewhere["answered_by"], json!(on[scene]), "{elsewhere:#}");
    assert_eq!(
        elsewhere["placement"]["instance_id"],
        json!(on[scene]),
        "{elsewhere:#}"
    );
    // Changed on another instance: its owner reloads it.
    let update = |groups: Value| json!({"name": "moved about", "max_hops": 7, "groups": groups});
    let (status, body) = call(
        client,
        Method::PUT,
        &format!("{}/scenes/by-id/{scene}", other.base),
        Some(update(json!([]))),
    )
    .await;
    assert!(status < 300, "{status} {body}");
    until_status(client, owner, scene, "reloaded on its owner", |b| {
        b["state"] == "RUNNING" && b["max_hops"] == json!(7)
    })
    .await;
    // A label nobody has: it runs nowhere, and says why.
    let site = json!([{"id": "site", "family": "placement",
        "policy": {"strategy": "pack", "required": true, "labels": {"site": "plant-9"}}}]);
    let (status, body) = call(
        client,
        Method::PUT,
        &format!("{}/scenes/by-id/{scene}", other.base),
        Some(update(site)),
    )
    .await;
    assert!(status < 300, "{status} {body}");
    let stopped = until_status(client, owner, scene, "stopped: nowhere to run", |b| {
        b["state"] == "STOPPED" && b["placement"]["instance_id"].is_null()
    })
    .await;
    assert!(
        stopped["placement"]["problem"]
            .as_str()
            .is_some_and(|p| p.contains("site=plant-9")),
        "{stopped:#}"
    );
    let (status, check) = get(client, other, &format!("/scenes/by-id/{scene}/check")).await;
    assert_eq!(status, 200, "{check}");
    assert!(
        check["problems"]
            .to_string()
            .contains("no live instance of the cluster can run it"),
        "{check:#}"
    );
    let (status, body) = call(
        client,
        Method::PUT,
        &format!("{}/scenes/by-id/{scene}", other.base),
        Some(update(json!([]))),
    )
    .await;
    assert!(status < 300, "{status} {body}");
    until_instances(client, &servers[0], "placed again", |b| {
        placed(b, &scenes).is_some()
    })
    .await;
    // Disabled: no longer assigned, and its owner lets go of its lease.
    let (status, body) = call(
        client,
        Method::POST,
        &format!("{}/scenes/by-id/{}/disable", other.base, scenes[1]),
        None,
    )
    .await;
    assert!(status < 300, "{status} {body}");
    until_instances(client, &servers[0], "the disabled scene let go", |b| {
        b["placements"].is_array() && !b["placements"].to_string().contains(&scenes[1])
    })
    .await;
    scenes.remove(1);
    scenes
}

/// Two scenes joined by a tunnel, each requiring another instance (by its
/// `api` label): the first runs; the second, which could run alone, can't
/// run with it, so its check says so and enabling it is refused.
async fn tunnels_need_one_instance(client: &reqwest::Client, servers: &[Server]) {
    let api = |server: &Server| {
        server
            .base
            .trim_end_matches("/api")
            .rsplit_once(':')
            .unwrap()
            .1
            .to_string()
    };
    let broadcast = unique_name("joined");
    let mut ids = vec![];
    for (server, node) in [
        (
            &servers[0],
            json!({"plugin_id": "flwrs.tunnel-sink", "config": {"launch": "local",
            "launch_args": {"broadcast_id": broadcast,
                "schema": {"fields": [{"key": "text", "type": "STRING"}]}}}}),
        ),
        (
            &servers[1],
            json!({"plugin_id": "flwrs.tunnel-source", "config": {"launch": "local",
            "launch_args": {"broadcast_id": broadcast}}}),
        ),
    ] {
        let (status, scene) = call(
            client,
            Method::POST,
            &format!("{}/scenes", servers[0].base),
            Some(json!({"name": unique_name("joined")})),
        )
        .await;
        assert!(status < 300, "{status} {scene}");
        let id = scene["id"].as_str().unwrap().to_string();
        let base = format!("{}/scenes/by-id/{id}", servers[0].base);
        let groups = json!([{"id": "here", "family": "placement",
            "policy": {"strategy": "pack", "required": true, "labels": {"api": api(server)}}}]);
        let (status, body) = call(
            client,
            Method::PUT,
            &base,
            Some(json!({"name": scene["name"], "groups": groups})),
        )
        .await;
        assert!(status < 300, "{status} {body}");
        let (status, body) = call(client, Method::POST, &format!("{base}/nodes"), Some(node)).await;
        assert!(status < 300, "{status} {body}");
        ids.push(id);
    }
    let (status, body) = call(
        client,
        Method::POST,
        &format!("{}/scenes/by-id/{}/enable", servers[0].base, ids[0]),
        None,
    )
    .await;
    assert!(status < 300, "{status} {body}");
    let (status, check) = get(
        client,
        &servers[2],
        &format!("/scenes/by-id/{}/check", ids[1]),
    )
    .await;
    assert_eq!(status, 200, "{check}");
    let problems = check["problems"].to_string();
    assert!(
        problems.contains(&format!("shares tunnels with scene(s) {}", ids[0]))
            && problems.contains("can run them all"),
        "{check:#}"
    );
    let (status, body) = call(
        client,
        Method::POST,
        &format!("{}/scenes/by-id/{}/enable", servers[0].base, ids[1]),
        None,
    )
    .await;
    assert_eq!(status, 409, "{body}");
    // Apart again: nothing to say.
    let (status, body) = call(
        client,
        Method::POST,
        &format!("{}/scenes/by-id/{}/disable", servers[0].base, ids[0]),
        None,
    )
    .await;
    assert!(status < 300, "{status} {body}");
    let (_, check) = get(
        client,
        &servers[2],
        &format!("/scenes/by-id/{}/check", ids[1]),
    )
    .await;
    assert!(
        !check["problems"].to_string().contains("shares tunnels"),
        "{check:#}"
    );
}

/// A scene with a durable queue whose owner stalls (SIGSTOP) past its
/// lease: it moves, its new owner adopts the queue (raising the queue
/// store's fence), and the old one, going on, stops it rather than run it
/// too. The assigner afterwards.
#[cfg(unix)]
async fn paused_owner(client: &reqwest::Client, servers: &[Server]) -> String {
    let (status, scene) = call(
        client,
        Method::POST,
        &format!("{}/scenes", servers[0].base),
        Some(json!({"name": unique_name("paused")})),
    )
    .await;
    assert!(status < 300, "{status} {scene}");
    let scene = scene["id"].as_str().unwrap().to_string();
    let base = format!("{}/scenes/by-id/{scene}", servers[0].base);
    let broadcast = unique_name("paused");
    let (status, sink) = call(
        client,
        Method::POST,
        &format!("{base}/nodes"),
        Some(
            json!({"plugin_id": "flwrs.tunnel-sink", "config": {"launch": "local",
            "launch_args": {"broadcast_id": broadcast,
                "schema": {"fields": [{"key": "text", "type": "STRING"}]}}}}),
        ),
    )
    .await;
    assert!(status < 300, "{status} {sink}");
    let (status, source) = call(
        client,
        Method::POST,
        &format!("{base}/nodes"),
        Some(
            json!({"plugin_id": "flwrs.tunnel-source", "config": {"launch": "local",
            "launch_args": {"broadcast_id": broadcast},
            "runtime": {"queue": {"durable": true}}}}),
        ),
    )
    .await;
    assert!(status < 300, "{status} {source}");
    let source = source["id"].as_str().unwrap().to_string();
    let (status, body) = call(client, Method::POST, &format!("{base}/enable"), None).await;
    assert!(status < 300, "{status} {body}");
    let one = [scene.clone()];
    let body = until_instances(client, &servers[0], "the paused scene placed", |b| {
        placed(b, &one).is_some()
    })
    .await;
    let first = placed(&body, &one).unwrap()[&scene].clone();
    let server_of = |instance: &str| {
        let i: usize = instance.strip_prefix("node-").unwrap().parse().unwrap();
        &servers[i]
    };
    let durable_here = |b: &Value| {
        b["state"] == "RUNNING"
            && b["placement"]["here"] == json!(true)
            && b["nodes"].as_array().is_some_and(|nodes| {
                nodes
                    .iter()
                    .any(|n| n["node_id"] == json!(source) && n["queue"]["durable"] == json!(true))
            })
    };
    until_status(
        client,
        server_of(&first),
        &scene,
        "running with a durable queue",
        durable_here,
    )
    .await;

    // The owner stalls: past its lease, the scene goes to another.
    let stalled = server_of(&first);
    common::pause(stalled, true);
    let watcher = servers.iter().find(|s| s.base != stalled.base).unwrap();
    let body = until_instances(client, watcher, "the paused scene moved", |b| {
        placed(b, &one).is_some_and(|on| on[&scene] != first)
    })
    .await;
    let second = placed(&body, &one).unwrap()[&scene].clone();
    until_status(
        client,
        server_of(&second),
        &scene,
        "adopted by its new owner",
        durable_here,
    )
    .await;

    // Going on, the stalled one finds its lease gone and stops the scene:
    // asked about it, it passes the request on to the new owner.
    common::pause(stalled, false);
    until_status(
        client,
        stalled,
        &scene,
        "passed on by where it stalled",
        |b| b["answered_by"] == json!(second) && durable_here(b),
    )
    .await;
    overview_shows_on(client, stalled, &scene, &second).await;

    // A purge sent to an instance that doesn't run the scene goes to the
    // owner, which starts its queues over.
    let other = servers
        .iter()
        .find(|s| s.base != server_of(&second).base)
        .unwrap();
    let spool = format!("{}/scenes/by-id/{scene}/spool", other.base);
    let (status, body) = call(client, Method::DELETE, &spool, None).await;
    assert_eq!(status, 200, "{body}");

    let (status, body) = call(client, Method::POST, &format!("{base}/disable"), None).await;
    assert!(status < 300, "{status} {body}");
    // Once nobody runs it, any instance may.
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, body) = call(client, Method::DELETE, &spool, None).await;
        if status == 200 {
            break;
        }
        assert!(
            status == 409 && Instant::now() < deadline,
            "{status} {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let all: Vec<String> = (0..servers.len()).map(|i| format!("node-{i}")).collect();
    let body = until_instances(client, &servers[0], "all back, one assigner", |b| {
        let (alive, assigners) = live(b);
        alive == all && assigners.len() == 1
    })
    .await;
    live(&body).1[0].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn three_instances_share_a_postgres_backbone() {
    match postgres() {
        Some(backbone) => three_instances_share(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_instances_share_a_mysql_backbone() {
    match mysql("FLWRS_TEST_MYSQL") {
        Some(backbone) => three_instances_share(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_MYSQL isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_instances_share_a_mariadb_backbone() {
    match mysql("FLWRS_TEST_MARIADB") {
        Some(backbone) => three_instances_share(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_MARIADB isn't set"),
    }
}

/// A process killed when dropped (the remote plugin).
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A remote ticker node: its plugin is given two instances that don't run
/// the scene, reaches the one that does (redirected, or with `redirect`
/// off on every instance, passed through), and when that one dies, ends up
/// on the scene's new owner.
async fn remote_plugins_follow_their_scene(backbone: Backbone, redirect: bool) {
    let binary = server_binary();
    let work = tempfile::tempdir().unwrap();
    let zip = tokio::task::spawn_blocking({
        let out = work.path().to_path_buf();
        move || package("ticker", &out)
    });
    let prefix = unique_name("cl");
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let mut config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")));
        if !redirect {
            config.push_str("\n[cluster.remote_plugins]\nredirect = false\n");
        }
        servers.push((port, spawn(dir.path(), &binary, &config, port, &[])));
    }
    let client = reqwest::Client::new();
    for (port, server) in &servers {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    // By instance id.
    let mut servers: std::collections::BTreeMap<String, Server> = servers
        .into_iter()
        .enumerate()
        .map(|(i, (_, s))| (format!("node-{i}"), s))
        .collect();
    let zip = zip.await.unwrap();
    install(&client, &servers["node-0"].base, &zip).await;

    let (status, scene) = call(
        &client,
        Method::POST,
        &format!("{}/scenes", servers["node-1"].base),
        Some(json!({"name": unique_name("remote")})),
    )
    .await;
    assert!(status < 300, "{status} {scene}");
    let scene = scene["id"].as_str().unwrap().to_string();
    let base = format!("{}/scenes/by-id/{scene}", servers["node-1"].base);
    let remote_id = unique_name("ticker");
    let token = "e2e-remote-token-0123456789abcdef";
    let (status, node) = call(
        &client,
        Method::POST,
        &format!("{base}/nodes"),
        Some(json!({"plugin_id": "ticker", "config": {"launch": "remote",
            "remote_id": remote_id, "token": token}})),
    )
    .await;
    assert!(status < 300, "{status} {node}");
    let node = node["id"].as_str().unwrap().to_string();
    let (status, body) = call(&client, Method::POST, &format!("{base}/enable"), None).await;
    assert!(status < 300, "{status} {body}");

    let one = [scene.clone()];
    let body = until_instances(
        &client,
        &servers["node-0"],
        "the remote scene placed",
        |b| placed(b, &one).is_some(),
    )
    .await;
    let owner = placed(&body, &one).unwrap()[&scene].clone();
    let addresses = |id: &str| {
        body["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == json!(id))
            .unwrap()["addresses"]
            .clone()
    };
    assert_eq!(
        addresses(&owner)["redirect"].is_string(),
        redirect,
        "redirects taken unless turned off: {body:#}"
    );
    // The plugin is given the other instances' hubs.
    let ports: Vec<String> = servers
        .keys()
        .filter(|id| **id != owner)
        .map(|id| {
            let hub = addresses(id)["hub"].as_str().unwrap().to_string();
            hub.rsplit_once(':').unwrap().1.to_string()
        })
        .collect();
    let hosts = vec!["127.0.0.1"; ports.len()].join(",");
    let hub_port = ports.join(",");
    let ticker = target_dir("ticker")
        .join("debug")
        .join(format!("flwrs-ticker{}", std::env::consts::EXE_SUFFIX));
    let _plugin = Killed(
        std::process::Command::new(&ticker)
            .args([
                "--id",
                &remote_id,
                "--host",
                &hosts,
                "--port",
                &hub_port,
                "--interval",
                "200ms",
            ])
            .env("FLWRS_TOKEN", token)
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("{}: {e}", ticker.display())),
    );
    let ticking = |b: &Value| {
        b["state"] == "RUNNING"
            && b["nodes"].as_array().is_some_and(|nodes| {
                nodes.iter().any(|n| {
                    n["node_id"] == json!(node)
                        && n["status"]["state"] == "RUNNING"
                        && n["counters"]["emitted"].as_u64().is_some_and(|e| e > 0)
                })
            })
    };
    until_status(
        &client,
        &servers[&owner],
        &scene,
        "the redirected plugin running on the owner",
        ticking,
    )
    .await;
    forwarded_alongside(&client, &servers, &owner, &scene, &node).await;

    // The owner dies: the scene moves, and the plugin finds it there (its
    // connection lost, the redirect's hub gone: back to the hub it was given,
    // which runs it now or sends it on).
    let mut dead = servers.remove(&owner).unwrap();
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    let watcher = servers.values().next().unwrap();
    let body = until_instances(&client, watcher, "the remote scene moved", |b| {
        placed(b, &one).is_some_and(|on| on[&scene] != owner)
    })
    .await;
    let next = placed(&body, &one).unwrap()[&scene].clone();
    until_status(
        &client,
        &servers[&next],
        &scene,
        "the plugin running on the new owner",
        ticking,
    )
    .await;
}

/// Requests about the scene sent to the instances that don't run it, many
/// at once and a node's log stream among them, are answered by its owner,
/// while the plugin keeps going (with redirects off, its own connection is
/// passed through one of those instances to the owner beside them).
async fn forwarded_alongside(
    client: &reqwest::Client,
    servers: &std::collections::BTreeMap<String, Server>,
    owner: &str,
    scene: &str,
    node: &str,
) {
    let emitted = |b: &Value| {
        b["nodes"]
            .as_array()
            .and_then(|nodes| nodes.iter().find(|n| n["node_id"] == json!(node)))
            .and_then(|n| n["counters"]["emitted"].as_u64())
            .unwrap_or(0)
    };
    let before = emitted(&scene_status(client, &servers[owner], scene).await);
    let others: Vec<&Server> = servers
        .iter()
        .filter(|(id, _)| id.as_str() != owner)
        .map(|(_, s)| s)
        .collect();
    let stream = async {
        let url = format!(
            "{}/scenes/by-id/{scene}/nodes/by-id/{node}/logs/stream",
            others[0].base
        );
        let mut response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), 200, "{url}");
        let mut seen = String::new();
        while !seen.contains("event: logs") {
            let chunk = tokio::time::timeout(FAILOVER, response.chunk())
                .await
                .expect("the log stream said nothing")
                .unwrap()
                .expect("the log stream ended");
            seen.push_str(&String::from_utf8_lossy(&chunk));
        }
    };
    let calls = others.iter().flat_map(|server| {
        (0..10).map(move |_| async move {
            let body = scene_status(client, server, scene).await;
            assert_eq!(body["answered_by"], json!(owner), "{body:#}");
            assert_eq!(body["state"], "RUNNING", "{body:#}");
        })
    });
    tokio::join!(stream, futures_util::future::join_all(calls));
    until_status(
        client,
        &servers[owner],
        scene,
        "the plugin still going",
        |b| emitted(b) > before + 2,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_plugins_follow_their_scene_on_postgres() {
    match postgres() {
        Some(backbone) => remote_plugins_follow_their_scene(backbone, true).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_plugins_are_passed_through_on_postgres() {
    match postgres() {
        Some(backbone) => remote_plugins_follow_their_scene(backbone, false).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// Events waiting in a durable queue when their scene's owner dies are
/// delivered by its next owner: each of them, once. The queue belongs to a
/// remote debug sink that isn't running yet, so they wait there; the
/// events come from inject (into a tunnel source).
async fn durable_events_survive_a_move(backbone: Backbone) {
    const EVENTS: usize = 20;
    let binary = server_binary();
    let work = tempfile::tempdir().unwrap();
    let zip = tokio::task::spawn_blocking({
        let out = work.path().to_path_buf();
        move || package("debug_sink", &out)
    });
    let prefix = unique_name("cl");
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")));
        servers.push((port, spawn(dir.path(), &binary, &config, port, &[])));
    }
    let client = reqwest::Client::new();
    for (port, server) in &servers {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    let mut servers: std::collections::BTreeMap<String, Server> = servers
        .into_iter()
        .enumerate()
        .map(|(i, (_, s))| (format!("node-{i}"), s))
        .collect();
    let zip = zip.await.unwrap();
    install(&client, &servers["node-0"].base, &zip).await;

    let (status, scene) = call(
        &client,
        Method::POST,
        &format!("{}/scenes", servers["node-0"].base),
        Some(json!({"name": unique_name("durable")})),
    )
    .await;
    assert!(status < 300, "{status} {scene}");
    let scene = scene["id"].as_str().unwrap().to_string();
    let base = format!("{}/scenes/by-id/{scene}", servers["node-0"].base);
    let node = |body: Value| {
        let client = client.clone();
        let url = format!("{base}/nodes");
        async move {
            let (status, node) = call(&client, Method::POST, &url, Some(body)).await;
            assert!(status < 300, "{status} {node}");
            node["id"].as_str().unwrap().to_string()
        }
    };
    let broadcast = unique_name("durable");
    node(
        json!({"plugin_id": "flwrs.tunnel-sink", "config": {"launch": "local",
        "launch_args": {"broadcast_id": broadcast,
            "schema": {"fields": [{"key": "text", "type": "STRING"}]}}}}),
    )
    .await;
    let source = node(
        json!({"plugin_id": "flwrs.tunnel-source", "config": {"launch": "local",
        "launch_args": {"broadcast_id": broadcast}}}),
    )
    .await;
    let remote_id = unique_name("debug");
    let token = "e2e-durable-token-0123456789abcdef";
    let sink = node(
        json!({"plugin_id": "debug-sink", "config": {"launch": "remote",
        "remote_id": remote_id, "token": token,
        "runtime": {"queue": {"durable": true}}}}),
    )
    .await;
    let (status, edge) = call(
        &client,
        Method::POST,
        &format!("{base}/edges"),
        Some(json!({"source_node_id": source, "target_node_id": sink})),
    )
    .await;
    assert!(status < 300, "{status} {edge}");
    let (status, body) = call(&client, Method::POST, &format!("{base}/enable"), None).await;
    assert!(status < 300, "{status} {body}");

    let one = [scene.clone()];
    let body = until_instances(&client, &servers["node-0"], "placed", |b| {
        placed(b, &one).is_some()
    })
    .await;
    let owner = placed(&body, &one).unwrap()[&scene].clone();
    let waiting = |count: usize| {
        let sink = sink.clone();
        move |b: &Value| {
            b["state"] == "RUNNING"
                && b["placement"]["here"] == json!(true)
                && b["nodes"].as_array().is_some_and(|nodes| {
                    nodes.iter().any(|n| {
                        n["node_id"] == json!(sink)
                            && n["queue"]["durable"] == json!(true)
                            && n["queue"]["disk_len"] == json!(count)
                    })
                })
        }
    };
    until_status(&client, &servers[&owner], &scene, "running", waiting(0)).await;
    // Injected through another instance: passed on to the owner.
    let entry = servers.keys().find(|id| **id != owner).unwrap().clone();
    let inject = format!(
        "{}/scenes/by-id/{scene}/nodes/by-id/{source}/inject",
        servers[&entry].base
    );
    for i in 0..EVENTS {
        let (status, report) = call(
            &client,
            Method::POST,
            &inject,
            Some(json!({"payload": {"text": format!("e{i}")}})),
        )
        .await;
        assert_eq!(status, 200, "{report}");
    }
    until_status(
        &client,
        &servers[&owner],
        &scene,
        "every event stored",
        waiting(EVENTS),
    )
    .await;

    // The owner dies with them stored: the next owner adopts the queue.
    let mut dead = servers.remove(&owner).unwrap();
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    let watcher = servers.values().next().unwrap();
    let body = until_instances(&client, watcher, "moved", |b| {
        placed(b, &one).is_some_and(|on| on[&scene] != owner)
    })
    .await;
    let next = placed(&body, &one).unwrap()[&scene].clone();
    until_status(
        &client,
        &servers[&next],
        &scene,
        "adopted with every event",
        waiting(EVENTS),
    )
    .await;

    // The sink comes: it gets each event once.
    let hub = body["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(next))
        .unwrap()["addresses"]["hub"]
        .as_str()
        .unwrap()
        .to_string();
    let (host, port) = hub.rsplit_once(':').unwrap();
    let program = target_dir("debug_sink")
        .join("debug")
        .join(format!("flwrs-debug-sink{}", std::env::consts::EXE_SUFFIX));
    let events_dir = work.path().join("events");
    let _plugin = Killed(
        std::process::Command::new(&program)
            .args(["--id", &remote_id, "--host", host, "--port", port, "--dir"])
            .arg(&events_dir)
            .env("FLWRS_TOKEN", token)
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("{}: {e}", program.display())),
    );
    until_status(&client, &servers[&next], &scene, "delivered", waiting(0)).await;
    let (status, page) = get(
        &client,
        &servers[&next],
        &format!("/scenes/by-id/{scene}/nodes/by-id/{sink}/events?limit=1000&order=oldest"),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    let mut texts: Vec<String> = page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["payload"]["text"].as_str().unwrap_or("?").to_string())
        .collect();
    texts.sort();
    let mut want: Vec<String> = (0..EVENTS).map(|i| format!("e{i}")).collect();
    want.sort();
    assert_eq!(texts, want, "each event once: {page:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_events_survive_a_move_on_postgres() {
    match postgres() {
        Some(backbone) => durable_events_survive_a_move(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}
