//! Cluster mode, end to end: several server processes on one backbone,
//! with short leases (3 s): membership, one assigner, an instance waiting
//! for an id another holds, the change feed (a scene made on one instance in
//! another's live list), failover after a kill, a graceful leave.
//!
//! The refusals and the single-server probes always run. The backbone tests
//! run when `FLWRS_TEST_POSTGRES`, `FLWRS_TEST_MYSQL` or `FLWRS_TEST_MARIADB`
//! names a server (as the other database tests; MySQL / MariaDB: a user that
//! may create databases), and leave `cl_…` schemas / databases behind.

mod common;

use common::{
    Server, base_config, call, free_port, run_to_exit, server_binary, spawn, start_server,
    unique_name, wait_for_port, wait_ready,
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
        backend = backbone.backend,
        url = backbone.url,
        tls = backbone.tls,
    )
}

/// `GET` on a server's API: the status and the answer.
async fn get(client: &reqwest::Client, server: &Server, path: &str) -> (u16, Value) {
    call(client, Method::GET, &format!("{}{path}", server.base), None).await
}

/// Polls `server`'s `/cluster/instances` until `check` holds; the answer.
async fn until_instances(
    client: &reqwest::Client,
    server: &Server,
    what: &str,
    check: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, body) = get(client, server, "/cluster/instances").await;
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
        issues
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

/// Where each of `scenes` runs: assigned and its lease held by the same
/// instance; `None` while any isn't.
fn placed(body: &Value, scenes: &[String]) -> Option<std::collections::BTreeMap<String, String>> {
    let leases = body["scene_leases"].as_array()?;
    let mut on = std::collections::BTreeMap::new();
    for scene in scenes {
        let row = body["assignments"]
            .as_array()?
            .iter()
            .find(|a| a["scene_id"] == json!(scene))?;
        let to = row["instance_id"].as_str()?;
        leases
            .iter()
            .find(|l| l["scene_id"] == json!(scene) && l["owner"] == json!(to))?;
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
    let elsewhere = scene_status(client, other, scene).await;
    assert_eq!(elsewhere["state"], "STOPPED", "{elsewhere:#}");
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
        let named = |list: &str| b[list].to_string().contains(&scenes[1]);
        b["scene_leases"].is_array() && !named("assignments") && !named("scene_leases")
    })
    .await;
    scenes.remove(1);
    scenes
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
