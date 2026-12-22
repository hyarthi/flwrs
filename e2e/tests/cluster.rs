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
/// cluster, queues, tunnel logs, the script transform's state) when dropped:
/// declared before the servers, so they're stopped first.
fn dropped_after(backbone: &Backbone, prefix: &str) -> flwrs_core::testing::Cleanup {
    let names = [
        "main",
        "cluster",
        "queues",
        "tunnels",
        "state_script-transform",
    ]
    .map(|n| format!("{prefix}_{n}"));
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
tunnel_schema = "{prefix}_tunnels"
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
    tunnels_cross_instances(client, &servers).await;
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

/// A scene pinned to `server` (by its `api` label; `required`, or only
/// preferred) with `nodes` (plugin id, launch args), saved in order; the
/// edges between them by index. Its id and its nodes' ids.
async fn pinned_scene(
    client: &reqwest::Client,
    entry: &Server,
    server: &Server,
    required: bool,
    nodes: &[(&str, Value)],
    edges: &[(usize, usize)],
) -> (String, Vec<String>) {
    let api = server
        .base
        .trim_end_matches("/api")
        .rsplit_once(':')
        .unwrap()
        .1
        .to_string();
    let (status, scene) = call(
        client,
        Method::POST,
        &format!("{}/scenes", entry.base),
        Some(json!({"name": unique_name("pinned")})),
    )
    .await;
    assert!(status < 300, "{status} {scene}");
    let id = scene["id"].as_str().unwrap().to_string();
    let base = format!("{}/scenes/by-id/{id}", entry.base);
    let groups = json!([{"id": "here", "family": "placement",
        "policy": {"strategy": "pack", "required": required, "labels": {"api": api}}}]);
    let (status, body) = call(
        client,
        Method::PUT,
        &base,
        Some(json!({"name": scene["name"], "groups": groups})),
    )
    .await;
    assert!(status < 300, "{status} {body}");
    let mut ids = vec![];
    for (plugin, args) in nodes {
        let (status, node) = call(
            client,
            Method::POST,
            &format!("{base}/nodes"),
            Some(json!({"plugin_id": plugin, "config": {"launch": "local", "launch_args": args}})),
        )
        .await;
        assert!(status < 300, "{status} {node}");
        ids.push(node["id"].as_str().unwrap().to_string());
    }
    for (from, to) in edges {
        let (status, edge) = call(
            client,
            Method::POST,
            &format!("{base}/edges"),
            Some(json!({"source_node_id": ids[*from], "target_node_id": ids[*to]})),
        )
        .await;
        assert!(status < 300, "{status} {edge}");
    }
    (id, ids)
}

/// A tunnel source's `emitted` counter in a scene's status.
fn emitted(status: &Value, node: &str) -> Option<u64> {
    status["nodes"]
        .as_array()?
        .iter()
        .find(|n| n["node_id"] == json!(node))?["counters"]["emitted"]
        .as_u64()
}

/// The text schema the tunnels here carry.
fn text_schema() -> Value {
    json!({"fields": [{"key": "text", "type": "STRING"}]})
}

/// A sending scene on `server`: a tunnel source events are injected into
/// (fed by a tunnel sink of its own, which gets nothing) and a tunnel sink
/// on `broadcast` with `transport`. Its id and the source's.
async fn sending_scene(
    client: &reqwest::Client,
    entry: &Server,
    server: &Server,
    broadcast: &str,
    transport: Value,
) -> (String, String) {
    let feed = unique_name("feed");
    let (id, nodes) = pinned_scene(
        client,
        entry,
        server,
        true,
        &[
            (
                "flwrs.tunnel-sink",
                json!({"broadcast_id": feed, "schema": text_schema()}),
            ),
            ("flwrs.tunnel-source", json!({"broadcast_id": feed})),
            (
                "flwrs.tunnel-sink",
                json!({"broadcast_id": broadcast, "schema": text_schema(), "transport": transport}),
            ),
        ],
        &[(1, 2)],
    )
    .await;
    (id, nodes[1].clone())
}

async fn set_enabled(client: &reqwest::Client, entry: &Server, scene: &str, on: bool) {
    let (status, body) = call(
        client,
        Method::POST,
        &format!(
            "{}/scenes/by-id/{scene}/{}",
            entry.base,
            if on { "enable" } else { "disable" }
        ),
        None,
    )
    .await;
    assert!(status < 300, "{status} {body}");
}

/// Injects `texts` into a running scene's node, through `entry`.
async fn inject_texts(
    client: &reqwest::Client,
    entry: &Server,
    scene: &str,
    node: &str,
    texts: impl IntoIterator<Item = String>,
) {
    for text in texts {
        let (status, report) = call(
            client,
            Method::POST,
            &format!(
                "{}/scenes/by-id/{scene}/nodes/by-id/{node}/inject",
                entry.base
            ),
            Some(json!({"payload": {"text": text}})),
        )
        .await;
        assert_eq!(status, 200, "{report}");
    }
}

/// A tunnel's ends on two instances: the sink's events reach the source
/// on the other one (the scenes pinned apart by required labels).
async fn tunnels_cross_instances(client: &reqwest::Client, servers: &[Server]) {
    let broadcast = unique_name("crossing");
    let (sending, feed) = sending_scene(
        client,
        &servers[0],
        &servers[0],
        &broadcast,
        json!({"type": "push"}),
    )
    .await;
    let (receiving, nodes) = pinned_scene(
        client,
        &servers[0],
        &servers[1],
        true,
        &[("flwrs.tunnel-source", json!({"broadcast_id": broadcast}))],
        &[],
    )
    .await;
    for scene in [&sending, &receiving] {
        set_enabled(client, &servers[0], scene, true).await;
        until_status(client, &servers[2], scene, "running", |b| {
            b["state"] == "RUNNING"
        })
        .await;
    }
    inject_texts(
        client,
        &servers[2],
        &sending,
        &feed,
        (0..3).map(|i| format!("x{i}")),
    )
    .await;
    let body = until_status(client, &servers[2], &receiving, "delivered", |b| {
        emitted(b, &nodes[0]) == Some(3)
    })
    .await;
    assert_eq!(body["answered_by"], json!("node-1"), "{body:#}");
    for scene in [&sending, &receiving] {
        set_enabled(client, &servers[0], scene, false).await;
    }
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
/// Three instances running one scene: a tunnel source (events injected
/// into it) feeding a remote debug sink that isn't connected yet, its
/// node's `runtime` as given.
struct SinkScene {
    work: tempfile::TempDir,
    _dirs: Vec<tempfile::TempDir>,
    _dropped: flwrs_core::testing::Cleanup,
    client: reqwest::Client,
    servers: std::collections::BTreeMap<String, Server>,
    scene: String,
    source: String,
    sink: String,
    remote_id: String,
    token: &'static str,
    /// The instance running it.
    owner: String,
}

impl SinkScene {
    async fn new(backbone: Backbone, runtime: Value, defaults: Value) -> Self {
        let binary = server_binary();
        let work = tempfile::tempdir().unwrap();
        let zip = tokio::task::spawn_blocking({
            let out = work.path().to_path_buf();
            move || package("debug_sink", &out)
        });
        let prefix = unique_name("cl");
        let dropped = dropped_after(&backbone, &prefix);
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
        let servers: std::collections::BTreeMap<String, Server> = servers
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
            Some(json!({"name": unique_name("sink-scene"), "defaults": defaults})),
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
        let broadcast = unique_name("sink-scene");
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
            "remote_id": remote_id, "token": token, "runtime": runtime}}),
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
        let this = Self {
            work,
            _dirs: dirs,
            _dropped: dropped,
            client,
            servers,
            scene,
            source,
            sink,
            remote_id,
            token,
            owner,
        };
        until_status(
            &this.client,
            &this.servers[&this.owner],
            &this.scene,
            "running",
            |b| b["state"] == "RUNNING" && b["placement"]["here"] == json!(true),
        )
        .await;
        this
    }

    /// The sink node's queue in a status: `durable`, and its length (in
    /// memory, or on disk for a durable one).
    fn queued(&self, body: &Value, durable: bool) -> Option<u64> {
        body["nodes"].as_array()?.iter().find_map(|n| {
            (n["node_id"] == json!(self.sink) && n["queue"]["durable"] == json!(durable))
                .then(|| n["queue"][if durable { "disk_len" } else { "len" }].as_u64())
                .flatten()
        })
    }

    /// `n` events (`e0`, `e1`, …) injected through an instance that doesn't
    /// run the scene: passed on to the owner.
    async fn inject(&self, n: usize) {
        let entry = self.servers.keys().find(|id| **id != self.owner).unwrap();
        let inject = format!(
            "{}/scenes/by-id/{}/nodes/by-id/{}/inject",
            self.servers[entry].base, self.scene, self.source
        );
        for i in 0..n {
            let (status, report) = call(
                &self.client,
                Method::POST,
                &inject,
                Some(json!({"payload": {"text": format!("e{i}")}})),
            )
            .await;
            assert_eq!(status, 200, "{report}");
        }
    }

    /// The hub address `instance` advertises.
    async fn hub_of(&self, instance: &str) -> (String, String) {
        let (_, body) = cluster_view(&self.client, self.servers.values().next().unwrap()).await;
        let hub = body["instances"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == json!(instance))
            .unwrap()["addresses"]["hub"]
            .as_str()
            .unwrap()
            .to_string();
        let (host, port) = hub.rsplit_once(':').unwrap();
        (host.to_string(), port.to_string())
    }

    /// The remote debug sink, started against `hubs` (`--host` / `--port`
    /// lists).
    fn start_sink(&self, hosts: &str, ports: &str) -> Killed {
        let program = target_dir("debug_sink")
            .join("debug")
            .join(format!("flwrs-debug-sink{}", std::env::consts::EXE_SUFFIX));
        Killed(
            std::process::Command::new(&program)
                .args([
                    "--id",
                    &self.remote_id,
                    "--host",
                    hosts,
                    "--port",
                    ports,
                    "--dir",
                ])
                .arg(self.work.path().join("events"))
                .env("FLWRS_TOKEN", self.token)
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap_or_else(|e| panic!("{}: {e}", program.display())),
        )
    }

    /// The texts the sink logged, sorted, read through `instance`.
    async fn logged(&self, instance: &str) -> (u16, Vec<String>, Value) {
        let (status, page) = get(
            &self.client,
            &self.servers[instance],
            &format!(
                "/scenes/by-id/{}/nodes/by-id/{}/events?limit=1000&order=oldest",
                self.scene, self.sink
            ),
        )
        .await;
        let mut texts: Vec<String> = page["entries"]
            .as_array()
            .map(|e| {
                e.iter()
                    .map(|e| e["payload"]["text"].as_str().unwrap_or("?").to_string())
                    .collect()
            })
            .unwrap_or_default();
        texts.sort();
        (status, texts, page)
    }
}

/// `e0` … `e<n-1>`, sorted as [`SinkScene::logged`] sorts them.
fn texts(n: usize) -> Vec<String> {
    let mut want: Vec<String> = (0..n).map(|i| format!("e{i}")).collect();
    want.sort();
    want
}

async fn durable_events_survive_a_move(backbone: Backbone) {
    const EVENTS: usize = 20;
    let mut s = SinkScene::new(backbone, json!({"queue": {"durable": true}}), json!({})).await;
    let one = [s.scene.clone()];
    let owner = s.owner.clone();
    s.inject(EVENTS).await;
    until_status(
        &s.client,
        &s.servers[&owner],
        &s.scene,
        "every event stored",
        |b| s.queued(b, true) == Some(EVENTS as u64),
    )
    .await;

    // The owner dies with them stored: the next owner adopts the queue.
    let mut dead = s.servers.remove(&owner).unwrap();
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    let watcher = s.servers.values().next().unwrap();
    let body = until_instances(&s.client, watcher, "moved", |b| {
        placed(b, &one).is_some_and(|on| on[&s.scene] != owner)
    })
    .await;
    let next = placed(&body, &one).unwrap()[&s.scene].clone();
    let adopted = |b: &Value| {
        b["state"] == "RUNNING"
            && b["placement"]["here"] == json!(true)
            && s.queued(b, true) == Some(EVENTS as u64)
    };
    until_status(
        &s.client,
        &s.servers[&next],
        &s.scene,
        "adopted with every event",
        adopted,
    )
    .await;

    // The sink comes: it gets each event once.
    let (host, port) = s.hub_of(&next).await;
    let _plugin = s.start_sink(&host, &port);
    until_status(&s.client, &s.servers[&next], &s.scene, "delivered", |b| {
        s.queued(b, true) == Some(0)
    })
    .await;
    let (status, logged, page) = s.logged(&next).await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(logged, texts(EVENTS), "each event once: {page:#}");
}

/// A drained instance's scene with events in a memory queue leaves by a
/// drain-move: its ingest stops, the move waits while the queue empties
/// (the scene's status says so), and nothing is lost; the moved scene runs
/// on its next owner.
async fn memory_queues_drain_before_a_move(backbone: Backbone) {
    const EVENTS: usize = 15;
    let s = SinkScene::new(backbone, json!({}), json!({"drain_timeout": "2m"})).await;
    let one = [s.scene.clone()];
    let owner = s.owner.clone();
    // The assigner measures the scene: its owner's load counts its nodes.
    let carries = |b: &Value, on: &str| {
        b["instances"].as_array().is_some_and(|all| {
            all.iter().any(|i| {
                i["id"] == json!(on)
                    && i["load"]["scenes"] == json!(1)
                    && i["load"]["total"]["nodes"] == json!(3.0)
            })
        })
    };
    until_instances(
        &s.client,
        &s.servers["node-0"],
        "the scene's load measured",
        |b| carries(b, &owner),
    )
    .await;
    s.inject(EVENTS).await;
    until_status(
        &s.client,
        &s.servers[&owner],
        &s.scene,
        "every event queued",
        |b| s.queued(b, false) == Some(EVENTS as u64),
    )
    .await;

    // The owner is drained: placed elsewhere, but it holds on while its
    // queue waits for the sink.
    let other = s.servers.keys().find(|id| **id != owner).unwrap();
    let path = format!(
        "{}/cluster/instances/by-id/{owner}/drain",
        s.servers[other].base
    );
    let (status, body) = call(&s.client, Method::POST, &path, None).await;
    assert_eq!(status, 200, "{body}");
    let draining = until_status(&s.client, &s.servers[other], &s.scene, "draining", |b| {
        b["drain"]["pending"] == json!(EVENTS) && b["answered_by"] == json!(owner)
    })
    .await;
    assert!(
        draining["drain"]["deadline_time"].as_i64() > draining["drain"]["start_time"].as_i64(),
        "{draining:#}"
    );
    let (status, report) = call(
        &s.client,
        Method::POST,
        &format!(
            "{}/scenes/by-id/{}/nodes/by-id/{}/inject",
            s.servers[other].base, s.scene, s.source
        ),
        Some(json!({"payload": {"text": "late"}})),
    )
    .await;
    assert_eq!(status, 409, "ingest stopped: {report}");

    // The sink comes, given every hub: the drain ends once it has taken
    // them all, and the scene moves.
    let mut hosts = vec![];
    let mut ports = vec![];
    for id in s.servers.keys() {
        let (host, port) = s.hub_of(id).await;
        hosts.push(host);
        ports.push(port);
    }
    let _plugin = s.start_sink(&hosts.join(","), &ports.join(","));
    let body = until_instances(&s.client, &s.servers[other], "moved", |b| {
        placed(b, &one).is_some_and(|on| on[&s.scene] != owner)
    })
    .await;
    let next = placed(&body, &one).unwrap()[&s.scene].clone();
    // Its load moved with it.
    until_instances(
        &s.client,
        &s.servers[&next],
        "the load on the next owner",
        |b| carries(b, &next),
    )
    .await;
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, logged, page) = s.logged(&next).await;
        if status == 200 && logged.len() >= EVENTS {
            assert_eq!(logged, texts(EVENTS), "each event once: {page:#}");
            break;
        }
        assert!(Instant::now() < deadline, "never logged: {status} {page:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_events_survive_a_move_on_postgres() {
    match postgres() {
        Some(backbone) => durable_events_survive_a_move(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_queues_drain_before_a_move_on_postgres() {
    match postgres() {
        Some(backbone) => memory_queues_drain_before_a_move(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// [`until_status`], taking failed answers as "not yet" (a status asked of
/// a stalled owner, or forwarded before an instance answers).
async fn until_status_answers(
    client: &reqwest::Client,
    server: &Server,
    scene: &str,
    what: &str,
    check: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, body) = get(client, server, &format!("/scenes/by-id/{scene}/status")).await;
        if status == 200 && check(&body) {
            return body;
        }
        assert!(Instant::now() < deadline, "{what}: {status} {body:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Tunnels whose source moves. Push: the source's instance stalls
/// (SIGSTOP); what the sink sends meanwhile is held for it and delivered
/// where it runs next. Log: the source's instance dies; the next owner
/// reads on from the place the dead one confirmed, nothing lost or read
/// twice.
#[cfg(unix)]
async fn tunnels_across_a_move(backbone: Backbone) {
    let binary = server_binary();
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
    let mut servers: Vec<Server> = servers.into_iter().map(|(_, s)| s).collect();

    // Push: the source prefers node-1.
    let broadcast = unique_name("held");
    let (sending, feed) = sending_scene(
        &client,
        &servers[0],
        &servers[0],
        &broadcast,
        json!({"type": "push"}),
    )
    .await;
    let (receiving, source) = pinned_scene(
        &client,
        &servers[0],
        &servers[1],
        false,
        &[("flwrs.tunnel-source", json!({"broadcast_id": broadcast}))],
        &[],
    )
    .await;
    for scene in [&sending, &receiving] {
        set_enabled(&client, &servers[0], scene, true).await;
    }
    until_status_answers(&client, &servers[0], &sending, "running", |b| {
        b["state"] == "RUNNING"
    })
    .await;
    until_status_answers(&client, &servers[2], &receiving, "running on node-1", |b| {
        b["state"] == "RUNNING" && b["answered_by"] == json!("node-1")
    })
    .await;
    let texts = |from: usize, n: usize| (from..from + n).map(|i| format!("p{i}"));
    inject_texts(&client, &servers[2], &sending, &feed, texts(0, 3)).await;
    until_status_answers(&client, &servers[2], &receiving, "delivered", |b| {
        emitted(b, &source[0]) == Some(3)
    })
    .await;
    common::pause(&servers[1], true);
    inject_texts(&client, &servers[2], &sending, &feed, texts(3, 4)).await;
    let body = until_status_answers(
        &client,
        &servers[2],
        &receiving,
        "held, then delivered",
        |b| {
            b["state"] == "RUNNING"
                && b["answered_by"] != json!("node-1")
                && emitted(b, &source[0]) == Some(4)
        },
    )
    .await;
    common::pause(&servers[1], false);
    // Delivered once there: nothing more comes.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let again = scene_status(&client, &servers[2], &receiving).await;
    assert_eq!(emitted(&again, &source[0]), Some(4), "{body:#}\n{again:#}");

    // Log: the source prefers node-2 and reads from the start.
    let broadcast = unique_name("logged");
    let (sending, feed) = sending_scene(
        &client,
        &servers[0],
        &servers[0],
        &broadcast,
        json!({"type": "log"}),
    )
    .await;
    let (receiving, source) = pinned_scene(
        &client,
        &servers[0],
        &servers[2],
        false,
        &[(
            "flwrs.tunnel-source",
            json!({"broadcast_id": broadcast, "start_from": "earliest"}),
        )],
        &[],
    )
    .await;
    for scene in [&sending, &receiving] {
        set_enabled(&client, &servers[0], scene, true).await;
    }
    until_status_answers(&client, &servers[0], &sending, "running", |b| {
        b["state"] == "RUNNING"
    })
    .await;
    let texts = |from: usize, n: usize| (from..from + n).map(|i| format!("l{i}"));
    inject_texts(&client, &servers[1], &sending, &feed, texts(0, 3)).await;
    // Read and confirmed on node-2.
    until_status_answers(&client, &servers[1], &receiving, "read on node-2", |b| {
        b["answered_by"] == json!("node-2")
            && emitted(b, &source[0]) == Some(3)
            && b["nodes"][0]["tunnel"]["position"] == json!(3)
    })
    .await;
    let mut dead = servers.remove(2);
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    inject_texts(&client, &servers[1], &sending, &feed, texts(3, 4)).await;
    let body = until_status_answers(&client, &servers[1], &receiving, "read on elsewhere", |b| {
        b["state"] == "RUNNING"
            && b["answered_by"] != json!("node-2")
            && b["nodes"][0]["tunnel"]["position"] == json!(7)
    })
    .await;
    assert_eq!(
        emitted(&body, &source[0]),
        Some(4),
        "the rest, once: {body:#}"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn tunnels_across_a_move_on_postgres() {
    match postgres() {
        Some(backbone) => tunnels_across_a_move(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// Rebalancing: two instances run six scenes, three each (a scene is a
/// tenth of an instance: `max_scenes = 10`); a third joins. In `auto`,
/// scenes move to it, one a round, until each runs two, and the moves are
/// listed as recent; in `suggest`, they're listed as planned and nothing
/// moves; in `off`, nothing is even planned.
async fn rebalancing_evens_out_a_new_instance(backbone: Backbone, mode: &str) {
    let binary = server_binary();
    let prefix = unique_name("cl");
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let start = |i: usize| {
        let port = free_port();
        let mut config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")));
        config.push_str(&format!(
            "\n[cluster.capacity]\nmax_scenes = 10\n\n[cluster.rebalance]\nmode = \"{mode}\"\nthreshold = 0.05\nsustain = \"1s\"\ncooldown = \"1s\"\n"
        ));
        let server = spawn(dirs[i].path(), &binary, &config, port, &[]);
        (port, server)
    };
    let mut servers = vec![];
    for i in 0..2 {
        let (port, server) = start(i);
        wait_for_port(port, "an instance");
        wait_ready(&client, &server).await;
        servers.push(server);
    }
    let mut scenes = vec![];
    for _ in 0..6 {
        let (status, scene) = call(
            &client,
            Method::POST,
            &format!("{}/scenes", servers[0].base),
            Some(json!({"name": unique_name("load")})),
        )
        .await;
        assert!(status < 300, "{status} {scene}");
        let id = scene["id"].as_str().unwrap().to_string();
        let (status, body) = call(
            &client,
            Method::POST,
            &format!("{}/scenes/by-id/{id}/enable", servers[0].base),
            None,
        )
        .await;
        assert!(status < 300, "{status} {body}");
        scenes.push(id);
    }
    let per = |body: &Value| -> Option<std::collections::BTreeMap<String, usize>> {
        let on = placed(body, &scenes)?;
        let mut per = std::collections::BTreeMap::new();
        for instance in on.values() {
            *per.entry(instance.clone()).or_default() += 1;
        }
        Some(per)
    };
    until_instances(&client, &servers[0], "three scenes each", |b| {
        per(b).is_some_and(|p| p.values().copied().collect::<Vec<_>>() == [3, 3])
    })
    .await;

    let (port, third) = start(2);
    wait_for_port(port, "the third instance");
    wait_ready(&client, &third).await;
    servers.push(third);
    if mode == "auto" {
        let body = until_instances(&client, &servers[0], "two scenes each", |b| {
            per(b).is_some_and(|p| p.values().copied().collect::<Vec<_>>() == [2, 2, 2])
        })
        .await;
        let shares: Vec<f64> = body["instances"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["load"]["dominant"].as_f64())
            .collect();
        assert_eq!(shares, [0.2, 0.2, 0.2], "{body:#}");
        let (status, rebalance) = get(&client, &servers[2], "/cluster/rebalance").await;
        assert_eq!(status, 200, "{rebalance}");
        let recent = rebalance["state"]["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 2, "{rebalance:#}");
        assert!(
            recent.iter().all(|m| m["to"] == json!("node-2")),
            "{rebalance:#}"
        );
        // Settled: nothing more moves.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (_, body) = cluster_view(&client, &servers[0]).await;
        assert_eq!(
            per(&body).unwrap().values().copied().collect::<Vec<_>>(),
            [2, 2, 2]
        );
    } else if mode == "off" {
        // Well past `sustain`, with the third one listed and idle.
        until_instances(&client, &servers[0], "the third is seen", |b| {
            live(b).0.len() == 3
        })
        .await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        let (status, rebalance) = get(&client, &servers[1], "/cluster/rebalance").await;
        assert_eq!(status, 200, "{rebalance}");
        let state = &rebalance["state"];
        assert_eq!(state["mode"], "off", "{rebalance:#}");
        assert_eq!(state["planned"], json!([]), "{rebalance:#}");
        assert_eq!(state["recent"], json!([]), "{rebalance:#}");
        let (_, body) = cluster_view(&client, &servers[0]).await;
        assert_eq!(
            per(&body).unwrap().values().copied().collect::<Vec<_>>(),
            [3, 3],
            "nothing moved: {body:#}"
        );
    } else {
        let deadline = Instant::now() + FAILOVER;
        let rebalance = loop {
            let (status, rebalance) = get(&client, &servers[1], "/cluster/rebalance").await;
            assert_eq!(status, 200, "{rebalance}");
            if rebalance["state"]["planned"]
                .as_array()
                .is_some_and(|p| !p.is_empty())
            {
                break rebalance;
            }
            assert!(Instant::now() < deadline, "never planned: {rebalance:#}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let state = &rebalance["state"];
        assert_eq!(state["mode"], "suggest", "{rebalance:#}");
        assert_eq!(state["planned"][0]["to"], "node-2", "{rebalance:#}");
        assert_eq!(state["imbalance"]["lowest"], "node-2", "{rebalance:#}");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (_, body) = cluster_view(&client, &servers[0]).await;
        assert_eq!(
            per(&body).unwrap().values().copied().collect::<Vec<_>>(),
            [3, 3],
            "nothing moved: {body:#}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rebalancing_moves_scenes_to_a_new_instance_on_postgres() {
    match postgres() {
        Some(backbone) => rebalancing_evens_out_a_new_instance(backbone, "auto").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// Operators' orders, given to any instance: a scene moved and pinned to an
/// instance fails over when it's drained and goes back once it's taken back;
/// a group takes it too; unpinned, it stays. And a rebalancing pass, with
/// rebalancing off.
async fn orders_are_carried_out(backbone: Backbone) {
    let binary = server_binary();
    let prefix = unique_name("cl");
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let mut servers = vec![];
    let mut ports = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let mut config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")));
        config.push_str(
            "\n[cluster.capacity]\nmax_scenes = 10\n\n[cluster.rebalance]\nmode = \"off\"\nthreshold = 0.05\nsustain = \"1s\"\n\n[[telemetry.file]]\nformat = \"influx\"\ndir = \"telemetry\"\ninterval_ms = 1000\nflush_interval_ms = 1000\n",
        );
        ports.push(port);
        servers.push(spawn(dir.path(), &binary, &config, port, &[]));
    }
    for (port, server) in ports.iter().zip(&servers) {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    let mut scenes = vec![];
    for _ in 0..6 {
        let (status, scene) = call(
            &client,
            Method::POST,
            &format!("{}/scenes", servers[0].base),
            Some(json!({"name": unique_name("order")})),
        )
        .await;
        assert!(status < 300, "{status} {scene}");
        scenes.push(scene["id"].as_str().unwrap().to_string());
    }
    for id in &scenes {
        set_enabled(&client, &servers[0], id, true).await;
    }
    until_instances(&client, &servers[0], "every scene runs", |b| {
        placed(b, &scenes).is_some()
    })
    .await;
    let order = |via: usize, scene: &str, body: Value| {
        let url = format!("{}/cluster/scenes/by-id/{scene}/move", servers[via].base);
        let client = client.clone();
        async move { call(&client, Method::POST, &url, Some(body)).await }
    };
    let on = |scene: &str, node: &str| {
        let (scene, node) = (vec![scene.to_string()], node.to_string());
        move |b: &Value| placed(b, &scene).is_some_and(|on| on[&scene[0]] == node)
    };
    // All of them to node-1, asked of each instance in turn; the first pinned.
    for (i, scene) in scenes.iter().enumerate() {
        let target = json!({"target": {"instance": "node-1"}, "pin": i == 0});
        let (status, body) = order(i % 3, scene, target).await;
        assert_eq!((status, &body["to"]), (200, &json!("node-1")), "{body}");
    }
    until_instances(&client, &servers[0], "all on node-1", |b| {
        placed(b, &scenes).is_some_and(|on| on.values().all(|n| n == "node-1"))
    })
    .await;
    let (status, body) = order(0, &scenes[0], json!({"target": {"instance": "node-9"}})).await;
    assert_eq!(status, 409, "{body}");

    // A pass evens them out, the mode notwithstanding; the pinned one stays.
    let pass = format!("{}/cluster/rebalance", servers[2].base);
    let (status, dry) = call(&client, Method::POST, &format!("{pass}?dry_run=true"), None).await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(dry["moves"].as_array().unwrap().len(), 4, "{dry:#}");
    let (status, body) = call(&client, Method::POST, &pass, None).await;
    assert_eq!(status, 200, "{body}");
    let body = until_instances(&client, &servers[0], "two scenes each", |b| {
        placed(b, &scenes).is_some_and(|on| {
            (0..3).all(|i| on.values().filter(|n| **n == format!("node-{i}")).count() == 2)
        })
    })
    .await;
    assert!(on(&scenes[0], "node-1")(&body), "pinned: {body:#}");

    // Failed over, and back.
    let drain = format!("{}/cluster/instances/by-id/node-1/drain", servers[0].base);
    call(&client, Method::POST, &drain, None).await;
    until_instances(&client, &servers[0], "the pinned scene elsewhere", |b| {
        placed(b, &scenes[..1]).is_some_and(|on| on[&scenes[0]] != "node-1")
    })
    .await;
    call(&client, Method::DELETE, &drain, None).await;
    until_instances(
        &client,
        &servers[0],
        "the pinned scene back",
        on(&scenes[0], "node-1"),
    )
    .await;

    // A group (node-2 by its label), which drops the pin; then nothing
    // pulls it back.
    let group = json!({"target": {"requires": {"labels": {"api": ports[2].to_string()}}}});
    let (status, body) = order(1, &scenes[0], group).await;
    assert_eq!((status, &body["to"]), (200, &json!("node-2")), "{body}");
    until_instances(
        &client,
        &servers[0],
        "the scene on node-2",
        on(&scenes[0], "node-2"),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (_, body) = cluster_view(&client, &servers[0]).await;
    assert!(on(&scenes[0], "node-2")(&body), "{body:#}");
    let (_, rebalance) = get(&client, &servers[1], "/cluster/rebalance").await;
    let causes: std::collections::BTreeSet<&str> = rebalance["state"]["recent"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["cause"].as_str())
        .collect();
    assert_eq!(
        causes,
        ["manual", "pin", "rebalance"].into(),
        "{rebalance:#}"
    );

    // One dies: its scenes fail over, and telemetry tells why each moved.
    drop(servers.pop());
    until_instances(&client, &servers[0], "node-2's scenes elsewhere", |b| {
        placed(b, &scenes).is_some_and(|on| on.values().all(|n| n != "node-2"))
    })
    .await;
    let metrics = [
        ("moves_manual", 5.0),
        ("moves_rebalance", 4.0),
        ("moves_pin", 1.0),
        ("moves_drain", 1.0),
        ("moves_failover", 1.0),
    ];
    let deadline = Instant::now() + FAILOVER;
    loop {
        let seen: Vec<Vec<f64>> = metrics
            .iter()
            .map(|(name, _)| latest_metric(&dirs, name))
            .collect();
        // Whichever instance was the assigner then counted them.
        let counted = metrics
            .iter()
            .zip(&seen)
            .all(|((_, least), each)| each.iter().sum::<f64>() >= *least);
        // Six scenes of ten each, over the two left; one tells the gap.
        let loads = latest_metric(&dirs[..2], "load_scenes");
        let gaps = latest_metric(&dirs[..2], "imbalance");
        if counted && (loads.iter().sum::<f64>() - 0.6).abs() < 1e-9 && !gaps.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "metrics: {metrics:?}: {seen:?}; loads {loads:?}, gaps {gaps:?}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The latest value of a cluster metric (its InfluxDB field, `moves_manual`)
/// in each instance's InfluxDB telemetry files, where it has one.
fn latest_metric(dirs: &[tempfile::TempDir], name: &str) -> Vec<f64> {
    dirs.iter()
        .filter_map(|dir| {
            let mut files: Vec<_> = std::fs::read_dir(dir.path().join("telemetry"))
                .ok()?
                .filter_map(|e| Some(e.ok()?.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "lp"))
                .collect();
            files.sort();
            let text = std::fs::read_to_string(files.last()?).ok()?;
            text.lines().rev().find_map(|line| {
                let (measurement, rest) = line.split_once(' ')?;
                if measurement != "flwrs_cluster" {
                    return None;
                }
                let fields = rest.split(' ').next()?;
                let value = fields
                    .split(',')
                    .find_map(|f| f.strip_prefix(name)?.strip_prefix('='))?;
                value.trim_end_matches('i').parse().ok()
            })
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn orders_are_carried_out_on_postgres() {
    match postgres() {
        Some(backbone) => orders_are_carried_out(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rebalancing_only_suggests_on_postgres() {
    match postgres() {
        Some(backbone) => rebalancing_evens_out_a_new_instance(backbone, "suggest").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rebalancing_does_nothing_when_off_on_postgres() {
    match postgres() {
        Some(backbone) => rebalancing_evens_out_a_new_instance(backbone, "off").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// Plugin processes to kill at the end: a server killed by a failing test
/// leaves its own behind (frozen ones too).
#[cfg(unix)]
#[derive(Default)]
struct Plugins(std::collections::BTreeSet<u64>);

#[cfg(unix)]
impl Plugins {
    /// Notes the processes of a scene's nodes.
    fn note(&mut self, status: &Value) {
        for node in status["nodes"].as_array().into_iter().flatten() {
            self.0.extend(node["status"]["pid"].as_u64());
        }
    }
}

#[cfg(unix)]
impl Drop for Plugins {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// A script transform counting its events, its state on the server
/// (`server`) or in a database of its own (`database`): the count goes on
/// where the scene runs next. The owner stalls with an event its plugin
/// hasn't handled yet; once the scene counts on elsewhere, that plugin goes
/// on and its commit must not go through: the next owner's state never shows
/// it.
#[cfg(unix)]
async fn counts_survive_a_move(backbone: Backbone, state: &str) {
    let binary = server_binary();
    let work = tempfile::tempdir().unwrap();
    let zips = tokio::task::spawn_blocking({
        let out = work.path().to_path_buf();
        move || ["debug_sink", "script_transform"].map(|p| package(p, &out))
    });
    let prefix = unique_name("cl");
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let mut plugins = Plugins::default();
    let mut servers = vec![];
    let mut ports = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}"))).replace(
            "[plugins]\n",
            &format!("[plugins]\nstate_schema_prefix = \"{prefix}_state\"\n"),
        );
        ports.push(port);
        servers.push(spawn(dir.path(), &binary, &config, port, &[]));
    }
    for (port, server) in ports.iter().zip(&servers) {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    for zip in zips.await.unwrap() {
        install(&client, &servers[0].base, &zip).await;
    }

    let mut script = json!({
        "schemas": {
            "in": text_schema(),
            "out": {"fields": [{"key": "text", "type": "STRING"},
                {"key": "n", "type": "I64"}, {"key": "before", "type": "STRING"}]},
        },
        "script": "local n = (load('n') or 0) + 1\nlocal before = load('last') or ''\nstore('n', n)\nstore('last', payload.text)\nreturn { text = payload.text, n = n, before = before }",
        "state": {"backend": state},
    });
    if state == "database" {
        // The password is a setting of its own, never part of the URL.
        let (scheme, rest) = backbone.url.split_once("://").unwrap();
        let (login, host) = rest.split_once('@').unwrap();
        let (user, password) = login.split_once(':').unwrap_or((login, ""));
        script["state"]["database"] = json!({
            "connection": {"type": backbone.backend, "url": format!("{scheme}://{user}@{host}"),
                "tls": backbone.tls},
            "schema": format!("{prefix}_state_script-transform"),
        });
        if !password.is_empty() {
            script["state_password"] = json!(password);
        }
    }
    let broadcast = unique_name("counts");
    let (scene, nodes) = pinned_scene(
        &client,
        &servers[0],
        &servers[0],
        false,
        &[
            (
                "flwrs.tunnel-sink",
                json!({"broadcast_id": broadcast, "schema": text_schema()}),
            ),
            ("flwrs.tunnel-source", json!({"broadcast_id": broadcast})),
            ("script-transform", script),
            ("debug-sink", json!({})),
        ],
        &[(1, 2), (2, 3)],
    )
    .await;
    let (source, counter, sink) = (&nodes[1], &nodes[2], &nodes[3]);
    let node = |b: &Value, id: &str| -> Value {
        b["nodes"]
            .as_array()
            .and_then(|n| n.iter().find(|n| n["node_id"] == json!(id)).cloned())
            .unwrap_or_default()
    };
    let runs_here = |b: &Value| {
        b["placement"]["here"] == json!(true)
            && [counter, sink]
                .iter()
                .all(|id| node(b, id)["status"]["state"] == "RUNNING")
    };
    // What the sink logged where the scene runs: (text, n, before).
    let counted = async |via: &Server, want: &[(&str, i64, &str)]| {
        let want: Vec<(String, i64, String)> = want
            .iter()
            .map(|(t, n, b)| (t.to_string(), *n, b.to_string()))
            .collect();
        let path =
            format!("/scenes/by-id/{scene}/nodes/by-id/{sink}/events?limit=100&order=oldest");
        let deadline = Instant::now() + FAILOVER;
        loop {
            let (_, page) = get(&client, via, &path).await;
            let got: Vec<(String, i64, String)> = page["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| {
                    let p = &e["payload"];
                    (
                        p["text"].as_str().unwrap_or("?").to_string(),
                        p["n"].as_i64().unwrap_or(-1),
                        p["before"].as_str().unwrap_or("?").to_string(),
                    )
                })
                .collect();
            if got == want {
                return;
            }
            assert!(Instant::now() < deadline, "want {want:?}: {page:#}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let send = |via: usize, text: &str| {
        let (client, server, text) = (&client, &servers[via], text.to_string());
        let scene = &scene;
        async move { inject_texts(client, server, scene, source, [text]).await }
    };

    set_enabled(&client, &servers[0], &scene, true).await;
    let first = until_status(&client, &servers[0], &scene, "running", runs_here).await;
    plugins.note(&first);
    for text in ["a", "b", "c"] {
        send(1, text).await;
    }
    counted(&servers[1], &[("a", 1, ""), ("b", 2, "a"), ("c", 3, "b")]).await;

    // Its plugin frozen, an event on its way to it, then the server too.
    let pid = node(&first, counter)["status"]["pid"].as_u64().unwrap() as u32;
    common::pause_process(pid, true);
    send(0, "stale").await;
    until_status(&client, &servers[0], &scene, "sent to the plugin", |b| {
        node(b, counter)["queue"]["in_flight"] == json!(1)
    })
    .await;
    common::pause(&servers[0], true);

    // Past the lease, another instance counts on from where it was.
    let one = [scene.clone()];
    let body = until_instances(&client, &servers[1], "moved", |b| {
        placed(b, &one).is_some_and(|on| on[&scene] != "node-0")
    })
    .await;
    let next: usize = placed(&body, &one).unwrap()[&scene]
        .strip_prefix("node-")
        .unwrap()
        .parse()
        .unwrap();
    let second = until_status(&client, &servers[next], &scene, "running again", runs_here).await;
    plugins.note(&second);
    send(next, "d").await;
    counted(&servers[next], &[("d", 4, "c")]).await;

    // The first owner's plugin goes on with its event. With a database of
    // its own it commits there by itself, its server still frozen; else
    // through its server, once that goes on.
    common::pause_process(pid, false);
    if state == "database" {
        tokio::time::sleep(Duration::from_secs(2)).await;
        send(next, "e").await;
        counted(&servers[next], &[("d", 4, "c"), ("e", 5, "d")]).await;
    }
    common::pause(&servers[0], false);
    let second = format!("node-{next}");
    until_status_answers(&client, &servers[0], &scene, "passed on", |b| {
        b["answered_by"] == json!(second)
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    send(0, "f").await;
    if state == "database" {
        counted(&servers[0], &[("d", 4, "c"), ("e", 5, "d"), ("f", 6, "e")]).await;
    } else {
        counted(&servers[0], &[("d", 4, "c"), ("f", 5, "d")]).await;
    }
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn counts_on_the_server_survive_a_move_on_postgres() {
    match postgres() {
        Some(backbone) => counts_survive_a_move(backbone, "server").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn counts_in_a_database_survive_a_move_on_postgres() {
    match postgres() {
        Some(backbone) => counts_survive_a_move(backbone, "database").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// The main database's write lock, held by the test: instances' writes queue
/// up behind it, inside their transactions.
#[cfg(unix)]
enum WriteLock {
    Postgres(Box<flwrs_core::postgres::deadpool_postgres::Object>),
    Mysql(flwrs_core::mysql::mysql_async::Conn),
}

#[cfg(unix)]
impl WriteLock {
    async fn take(backbone: &Backbone, prefix: &str) -> Self {
        let name = format!("{prefix}_main");
        let mut lock = match backbone.backend {
            "postgres" => {
                let mut store = flwrs_core::store::PostgresStore::at(&backbone.url);
                if backbone.tls == "disable" {
                    store.tls = flwrs_core::store::PostgresTls::Disable;
                }
                let pool = flwrs_core::postgres::open(&store, &name).await.unwrap();
                Self::Postgres(Box::new(pool.get().await.unwrap()))
            }
            _ => {
                let mut store = flwrs_core::store::MysqlStore::at(&backbone.url);
                store.tls = flwrs_core::store::PostgresTls::Disable;
                let pool = flwrs_core::mysql::open(&store, &name).await.unwrap();
                Self::Mysql(pool.get().await.unwrap())
            }
        };
        lock.run("START TRANSACTION").await;
        let sql = match lock {
            Self::Postgres(_) => flwrs_core::postgres::WRITE_LOCK,
            Self::Mysql(_) => flwrs_core::mysql::WRITE_LOCK,
        };
        lock.run(sql).await;
        lock
    }

    async fn run(&mut self, sql: &str) {
        use flwrs_core::mysql::mysql_async::prelude::Queryable;
        match self {
            Self::Postgres(c) => c.batch_execute(sql).await.unwrap(),
            Self::Mysql(c) => c.query_drop(sql).await.unwrap(),
        }
    }
}

/// An instance freezes in the middle of a transaction that holds the main
/// database's write lock: the database ends its session once a lease's time
/// has passed, so the other instance writes again and takes its scene over.
/// Let go, the frozen one finds its write refused, and joins again.
///
/// To freeze it just there: the test holds the lock, the instance's write
/// waits for it, the instance is frozen, the test lets go. The lock is then
/// the frozen instance's.
#[cfg(unix)]
async fn a_frozen_transaction_is_ended(backbone: Backbone) {
    let binary = server_binary();
    let prefix = unique_name("cl");
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")));
        let server = spawn(dir.path(), &binary, &config, port, &[]);
        wait_for_port(port, "an instance");
        wait_ready(&client, &server).await;
        servers.push(server);
    }
    let (status, scene) = call(
        &client,
        Method::POST,
        &format!("{}/scenes", servers[0].base),
        Some(json!({"name": unique_name("frozen")})),
    )
    .await;
    assert!(status < 300, "{status} {scene}");
    let scene = scene["id"].as_str().unwrap().to_string();
    set_enabled(&client, &servers[0], &scene, true).await;
    let one = [scene.clone()];
    let body = until_instances(&client, &servers[0], "the scene placed", |b| {
        placed(b, &one).is_some()
    })
    .await;
    let first = placed(&body, &one).unwrap()[&scene].clone();
    let (frozen, other) = match first.as_str() {
        "node-0" => (&servers[0], &servers[1]),
        _ => (&servers[1], &servers[0]),
    };

    let mut lock = WriteLock::take(&backbone, &prefix).await;
    let lost = unique_name("lost");
    let write = tokio::spawn({
        let (client, url) = (client.clone(), format!("{}/scenes", frozen.base));
        let body = json!({"name": lost});
        async move { call(&client, Method::POST, &url, Some(body)).await }
    });
    // Time for the write to reach the lock. (Had it not, it would succeed
    // once the instance goes on: checked below.)
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!write.is_finished(), "the write waits for the lock");
    common::pause(frozen, true);
    lock.run("COMMIT").await;

    let (status, body) = tokio::time::timeout(
        FAILOVER,
        call(
            &client,
            Method::POST,
            &format!("{}/scenes", other.base),
            Some(json!({"name": unique_name("goes-on")})),
        ),
    )
    .await
    .expect("the frozen instance's lock is given up");
    assert!(status < 300, "{status} {body}");
    until_instances(&client, other, "the scene taken over", |b| {
        placed(b, &one).is_some_and(|on| on[&scene] != first)
    })
    .await;

    common::pause(frozen, false);
    let (status, body) = tokio::time::timeout(FAILOVER, write)
        .await
        .expect("the frozen write ends")
        .unwrap();
    assert!(status >= 500, "its transaction was ended: {status} {body}");
    until_instances(&client, other, "both back", |b| live(b).0.len() == 2).await;
    let (status, body) = get(&client, frozen, &format!("/scenes?q={lost}")).await;
    assert_eq!((status, &body["total"]), (200, &json!(0)), "{body}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_transaction_is_ended_on_postgres() {
    match postgres() {
        Some(backbone) => a_frozen_transaction_is_ended(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_transaction_is_ended_on_mysql() {
    match mysql("FLWRS_TEST_MYSQL") {
        Some(backbone) => a_frozen_transaction_is_ended(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_MYSQL isn't set"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_transaction_is_ended_on_mariadb() {
    match mysql("FLWRS_TEST_MARIADB") {
        Some(backbone) => a_frozen_transaction_is_ended(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_MARIADB isn't set"),
    }
}
