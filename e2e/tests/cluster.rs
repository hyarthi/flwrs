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
//! may create databases); their `test_<ulid>` schemas / databases are dropped when
//! each test ends (also when it fails).

mod common;

use common::cluster::{Backbone, cluster_config, dropped_after, mysql, postgres, shared_files};
use common::{
    Server, base_config, call, free_port, install, package, plugin_program, run_to_exit,
    server_binary, spawn, start_server, unique_name, wait_for_port, wait_ready,
};
use reqwest::Method;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Longer than a lease and the checks after it, with room for a busy machine.
const FAILOVER: Duration = Duration::from_secs(30);

#[test]
fn cluster_mode_refuses_sqlite_and_needs_an_instance_id() {
    let _turn = common::turn_blocking();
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
    let _turn = common::turn().await;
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
    let prefix = flwrs_core::testing::test_name();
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
    // Reported right after it's found out.
    loop {
        let (status, issues) = get(client, &servers[0], "/cluster/issues").await;
        assert_eq!(status, 200, "{issues}");
        if issues["issues"].as_array().unwrap().iter().any(|i| {
            i["instance_id"] == "node-1"
                && i["kind"] == "duplicate_id"
                && i["resolve_time"].is_null()
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "{issues:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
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

/// Waits until a push tunnel sink of `sending` holds `receiving`'s source
/// as a subscriber: it drops what it publishes while it knows none, and
/// learns of those elsewhere every 2 s. (`sending` has another sink, whose
/// subscriber is its own scene's source: that one doesn't count.)
async fn until_subscribed(
    client: &reqwest::Client,
    server: &Server,
    sending: &str,
    receiving: &str,
) {
    until_status_answers(client, server, sending, "subscribed", |b| {
        b["nodes"].as_array().into_iter().flatten().any(|n| {
            n["plugin_id"] == "flwrs.tunnel-sink"
                && n["tunnel"]["held"]
                    .as_array()
                    .is_some_and(|h| h.iter().any(|s| s["scene_id"] == json!(receiving)))
        })
    })
    .await;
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
    until_subscribed(client, &servers[2], &sending, &receiving).await;
    inject_texts(
        client,
        &servers[2],
        &sending,
        &feed,
        (0..3).map(|i| format!("x{i}")),
    )
    .await;
    // Delivered; if not, what the sending side holds says why.
    let deadline = Instant::now() + FAILOVER;
    let body = loop {
        let body = scene_status(client, &servers[2], &receiving).await;
        if emitted(&body, &nodes[0]) == Some(3) {
            break body;
        }
        if Instant::now() >= deadline {
            let sender = scene_status(client, &servers[2], &sending).await;
            panic!("never delivered: {body:#}\nthe sending scene: {sender:#}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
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

    // Refreshing the scene's status through it asks its owner to write its
    // report now (status comes from the cluster database, every 10 s).
    let (status, body) = call(
        client,
        Method::POST,
        &format!("{}/cluster/scenes/by-id/{scene}/refresh", stalled.base),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["asked"].as_array().unwrap().contains(&json!(second)),
        "{body}"
    );
    assert_eq!(body["failed"], json!({}), "{body}");
    let (status, body) = call(
        client,
        Method::POST,
        &format!("{}/cluster/instances/by-id/{second}/refresh", stalled.base),
        None,
    )
    .await;
    assert_eq!((status, &body["failed"]), (200, &json!({})), "{body}");
    let (status, _) = call(
        client,
        Method::POST,
        &format!("{}/cluster/instances/by-id/nobody/refresh", stalled.base),
        None,
    )
    .await;
    assert_eq!(status, 404);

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
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => three_instances_share(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_instances_share_a_mysql_backbone() {
    let _turn = common::turn().await;
    match mysql("FLWRS_TEST_MYSQL") {
        Some(backbone) => three_instances_share(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_MYSQL isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_instances_share_a_mariadb_backbone() {
    let _turn = common::turn().await;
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
    let prefix = flwrs_core::testing::test_name();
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
    let ticker = plugin_program("ticker");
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
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => remote_plugins_follow_their_scene(backbone, true).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_plugins_are_passed_through_on_postgres() {
    let _turn = common::turn().await;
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
        let prefix = flwrs_core::testing::test_name();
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
        let program = plugin_program("debug_sink");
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
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => durable_events_survive_a_move(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_queues_drain_before_a_move_on_postgres() {
    let _turn = common::turn().await;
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
    let prefix = flwrs_core::testing::test_name();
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
    until_subscribed(&client, &servers[2], &sending, &receiving).await;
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
    let _turn = common::turn().await;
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
    let prefix = flwrs_core::testing::test_name();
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
    let _turn = common::turn().await;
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
    let prefix = flwrs_core::testing::test_name();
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
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => orders_are_carried_out(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// Placement rules on three instances: node-2 tainted in its config takes
/// only the scene tolerating it; scenes kept apart go to different
/// instances, and one with nowhere left waits, saying why; a `no_execute`
/// taint set at run time moves scenes off, and clearing it brings them back;
/// requests fill an instance's cores.
async fn placement_rules(backbone: Backbone) {
    let binary = server_binary();
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let mut servers = vec![];
    let mut ports = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let mut config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")));
        if i == 2 {
            config = config.replace(
                "check_every = \"1s\"\n",
                "check_every = \"1s\"\ntaints = [{ key = \"gpu\", effect = \"no_schedule\" }]\n",
            );
        }
        config.push_str("\n[cluster.capacity]\ncores = 2\n\n[cluster.rebalance]\nmode = \"off\"\n");
        ports.push(port);
        servers.push(spawn(dir.path(), &binary, &config, port, &[]));
    }
    for (port, server) in ports.iter().zip(&servers) {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    let scene = |defaults: Value, groups: Value, cpu: Option<f64>| {
        let client = client.clone();
        let base = servers[0].base.clone();
        async move {
            let (status, scene) = call(
                &client,
                Method::POST,
                &format!("{base}/scenes"),
                Some(json!({"name": unique_name("rules"), "defaults": defaults, "groups": groups})),
            )
            .await;
            assert!(status < 300, "{status} {scene}");
            let id = scene["id"].as_str().unwrap().to_string();
            if let Some(cpu) = cpu {
                let (status, node) = call(
                    &client,
                    Method::POST,
                    &format!("{base}/scenes/by-id/{id}/nodes"),
                    Some(
                        json!({"plugin_id": "flwrs.error-catch", "config": {"launch": "local",
                        "launch_args": {}, "runtime": {"requests": {"cpu": cpu}}}}),
                    ),
                )
                .await;
                assert!(status < 300, "{status} {node}");
            }
            id
        }
    };
    let placement =
        |policy: Value| json!([{"id": "where", "family": "placement", "policy": policy}]);
    let ha = || {
        scene(
            json!({"tags": ["ha"]}),
            placement(json!({"strategy": "pack", "required": true, "apart_from": ["ha"]})),
            None,
        )
    };
    // The tolerating one prefers node-2; the others can't go there.
    let gpu = scene(
        json!({}),
        placement(
            json!({"strategy": "pack", "labels": {"api": ports[2].to_string()},
            "tolerations": [{"key": "gpu"}]}),
        ),
        None,
    )
    .await;
    let ha1 = ha().await;
    let ha2 = ha().await;
    let all = [gpu.clone(), ha1.clone(), ha2.clone()];
    for id in &all {
        set_enabled(&client, &servers[0], id, true).await;
    }
    let body = until_instances(&client, &servers[0], "the scenes placed", |b| {
        placed(b, &all).is_some()
    })
    .await;
    let on = placed(&body, &all).unwrap();
    assert_eq!(on[&gpu], "node-2", "{on:?}");
    let mut apart = [on[&ha1].clone(), on[&ha2].clone()];
    apart.sort();
    assert_eq!(
        apart,
        ["node-0", "node-1"],
        "kept apart, off the taint: {on:?}"
    );

    // A third has nowhere to go.
    let ha3 = ha().await;
    set_enabled(&client, &servers[0], &ha3, true).await;
    let problem_of = |b: &Value, id: &str| {
        b["placements"]
            .as_array()
            .and_then(|rows| rows.iter().find(|p| p["scene_id"] == json!(id)))
            .and_then(|p| p["problem"].as_str())
            .map(str::to_string)
    };
    let body = until_instances(&client, &servers[0], "the third waiting", |b| {
        problem_of(b, &ha3).is_some()
    })
    .await;
    let problem = problem_of(&body, &ha3).unwrap();
    assert!(
        problem.contains("node-2: taint gpu:no_schedule not tolerated")
            && problem.contains("tagged ha runs there"),
        "{problem}"
    );

    // no_execute on node-0, set through node-1: its scene leaves (and, kept
    // apart, can't go anywhere either); cleared, it comes back.
    let taints = format!("{}/cluster/instances/by-id/node-0/taints", servers[1].base);
    let (status, body) = call(
        &client,
        Method::PUT,
        &taints,
        Some(json!({"taints": [{"key": "maintenance", "effect": "no_execute"}]})),
    )
    .await;
    assert_eq!(
        (status, &body["taints_from"]),
        (200, &json!("set")),
        "{body}"
    );
    let first_on_0 = if on[&ha1] == "node-0" { &ha1 } else { &ha2 };
    let body = until_instances(&client, &servers[0], "node-0's scene off it", |b| {
        problem_of(b, first_on_0).is_some()
    })
    .await;
    assert!(
        problem_of(&body, first_on_0)
            .unwrap()
            .contains("node-0: taint maintenance:no_execute not tolerated"),
        "{body:#}"
    );
    let (_, list) = get(&client, &servers[2], "/cluster/instances?q=node-0").await;
    assert_eq!(
        list["instances"][0]["taints"][0]["key"], "maintenance",
        "{list:#}"
    );
    let (status, body) = call(&client, Method::DELETE, &taints, None).await;
    assert_eq!(
        (status, &body["taints_from"]),
        (200, &json!("config")),
        "{body}"
    );
    until_instances(&client, &servers[0], "a ha scene back on node-0", |b| {
        let rows = b["placements"].as_array().cloned().unwrap_or_default();
        rows.iter().any(|p| {
            p["running_on"] == "node-0"
                && [&ha1, &ha2, &ha3]
                    .iter()
                    .any(|id| p["scene_id"] == json!(id))
        })
    })
    .await;
    for id in [&gpu, &ha1, &ha2, &ha3] {
        set_enabled(&client, &servers[0], id, false).await;
    }

    // Requests: 1.5 cores of 2 each; node-2 tolerated. Three fit, the fourth
    // waits.
    let tolerant = placement(json!({"strategy": "pack", "tolerations": [{"key": "gpu"}]}));
    let mut heavy = vec![];
    for _ in 0..4 {
        heavy.push(scene(json!({}), tolerant.clone(), Some(1.5)).await);
    }
    for id in &heavy {
        set_enabled(&client, &servers[0], id, true).await;
    }
    let body = until_instances(&client, &servers[0], "three heavy scenes placed", |b| {
        placed(b, &heavy[..3]).is_some() && problem_of(b, &heavy[3]).is_some()
    })
    .await;
    let on: std::collections::BTreeSet<String> =
        placed(&body, &heavy[..3]).unwrap().into_values().collect();
    assert_eq!(on.len(), 3, "one each: {body:#}");
    assert!(
        problem_of(&body, &heavy[3])
            .unwrap()
            .contains("it requests 1.5 cores, 0.5 left"),
        "{body:#}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn placement_rules_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => placement_rules(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rebalancing_only_suggests_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => rebalancing_evens_out_a_new_instance(backbone, "suggest").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rebalancing_does_nothing_when_off_on_postgres() {
    let _turn = common::turn().await;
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
    let prefix = flwrs_core::testing::test_name();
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
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => counts_survive_a_move(backbone, "server").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn counts_in_a_database_survive_a_move_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => counts_survive_a_move(backbone, "database").await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// The main database's write lock, held by the test: instances' writes queue
/// up behind it, inside their transactions.
#[cfg(unix)]
enum WriteLock {
    Postgres(Box<flwrs_core::postgres::Client>),
    Mysql(flwrs_core::mysql::Conn),
}

#[cfg(unix)]
impl WriteLock {
    async fn take(backbone: &Backbone, prefix: &str) -> Self {
        let name = format!("{prefix}_main");
        let mut lock = match backbone.backend {
            "postgres" => {
                let store = backbone.postgres_store();
                let pool = flwrs_core::postgres::open(&store, &name).await.unwrap();
                Self::Postgres(Box::new(pool.get().await.unwrap()))
            }
            _ => {
                let store = backbone.mysql_store();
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
        use flwrs_core::mysql::Queryable as _;
        use flwrs_core::postgres::GenericClient as _;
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
    let prefix = flwrs_core::testing::test_name();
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
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => a_frozen_transaction_is_ended(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_transaction_is_ended_on_mysql() {
    let _turn = common::turn().await;
    match mysql("FLWRS_TEST_MYSQL") {
        Some(backbone) => a_frozen_transaction_is_ended(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_MYSQL isn't set"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_transaction_is_ended_on_mariadb() {
    let _turn = common::turn().await;
    match mysql("FLWRS_TEST_MARIADB") {
        Some(backbone) => a_frozen_transaction_is_ended(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_MARIADB isn't set"),
    }
}

/// Each live instance's scene `scene` as its instance page shows it (the
/// instance's own figures): its row there, by instance, while it runs.
async fn scene_by_instance(
    client: &reqwest::Client,
    entry: &Server,
    scene: &str,
) -> std::collections::BTreeMap<String, Value> {
    let (_, instances) = get(client, entry, "/cluster/instances?alive=true&limit=200").await;
    let ids: Vec<String> = instances["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["id"].as_str().map(String::from))
        .collect();
    let mut out = std::collections::BTreeMap::new();
    for id in ids {
        let (status, page) = get(
            client,
            entry,
            &format!("/cluster/instances/by-id/{id}?limit=200"),
        )
        .await;
        if status != 200 {
            continue;
        }
        let row = page["scenes"]["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["scene_id"] == json!(scene) && s["state"] == json!("RUNNING"))
            .cloned();
        if let Some(row) = row {
            out.insert(id, row);
        }
    }
    out
}

/// Events each live instance's nodes of `scene` received, as it reports.
async fn received_by_instance(
    client: &reqwest::Client,
    entry: &Server,
    scene: &str,
) -> std::collections::BTreeMap<String, u64> {
    scene_by_instance(client, entry, scene)
        .await
        .into_iter()
        .filter_map(|(id, row)| Some((id, row["received"].as_u64()?)))
        .collect()
}

/// A partitioned scene on three instances at once: its slots spread over
/// them; a source on one of them (a tunnel source runs on the host of slot
/// 0) keys each event, and the event is handed to the instance running its
/// slot, whose sink receives it: every event once, each on its slot's host.
async fn slots_are_spread_over_hosts(backbone: Backbone) {
    let binary = server_binary();
    let work = tempfile::tempdir().unwrap();
    let zip = tokio::task::spawn_blocking({
        let out = work.path().to_path_buf();
        move || package("debug_sink", &out)
    });
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")));
        servers.push((port, spawn(dir.path(), &binary, &config, port, &[])));
    }
    for (port, server) in &servers {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    let entry = &servers[0].1;
    install(&client, &entry.base, &zip.await.unwrap()).await;

    // The feed: a tunnel sink in a scene of its own.
    let feed = unique_name("feed");
    let schema = json!({"fields": [{"key": "n", "type": "U64"}]});
    let make = |name: &str, defaults: Value| {
        let (client, base, name) = (client.clone(), entry.base.clone(), unique_name(name));
        async move {
            let (status, scene) = call(
                &client,
                Method::POST,
                &format!("{base}/scenes"),
                Some(json!({"name": name, "defaults": defaults})),
            )
            .await;
            assert!(status < 300, "{status} {scene}");
            scene["id"].as_str().unwrap().to_string()
        }
    };
    let node = |scene: &str, body: Value| {
        let (client, url) = (
            client.clone(),
            format!("{}/scenes/by-id/{scene}/nodes", entry.base),
        );
        async move {
            let (status, node) = call(&client, Method::POST, &url, Some(body)).await;
            assert!(status < 300, "{status} {node}");
            node["id"].as_str().unwrap().to_string()
        }
    };
    let feeding = make("feeding", json!({})).await;
    node(
        &feeding,
        json!({"plugin_id": "flwrs.tunnel-sink", "config": {"launch": "local",
            "launch_args": {"broadcast_id": feed, "schema": schema}}}),
    )
    .await;
    set_enabled(&client, entry, &feeding, true).await;

    const SLOTS: u64 = 6;
    let scene = make(
        "spread",
        json!({"partitioning": {"slots": SLOTS, "hosts": {"min": 3, "max": 3}}}),
    )
    .await;
    let source = node(
        &scene,
        json!({"plugin_id": "flwrs.tunnel-source", "config": {"launch": "local",
            "launch_args": {"broadcast_id": feed}, "partition": {"key": ["n"]}}}),
    )
    .await;
    let sink = node(
        &scene,
        json!({"plugin_id": "debug-sink", "config": {"launch": "local"}}),
    )
    .await;
    let (status, edge) = call(
        &client,
        Method::POST,
        &format!("{}/scenes/by-id/{scene}/edges", entry.base),
        Some(json!({"source_node_id": source, "target_node_id": sink})),
    )
    .await;
    assert!(status < 300, "{status} {edge}");
    set_enabled(&client, entry, &scene, true).await;

    // Its slot map: three hosts, two slots each.
    let deadline = Instant::now() + FAILOVER;
    let hosts: Vec<(String, Vec<(u64, u64)>)> = loop {
        let (_, placements) = get(&client, entry, "/cluster/placements?limit=200").await;
        let hosts = placements["placements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["scene_id"] == json!(scene))
            .and_then(|p| p["hosts"].as_array().cloned())
            .unwrap_or_default();
        if hosts.len() == 3 {
            break hosts
                .iter()
                .map(|h| {
                    let ranges = h["slots"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|r| (r[0].as_u64().unwrap(), r[1].as_u64().unwrap()))
                        .collect();
                    (h["instance_id"].as_str().unwrap().to_string(), ranges)
                })
                .collect();
        }
        assert!(Instant::now() < deadline, "never on 3 hosts: {placements}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    for (_, ranges) in &hosts {
        let count: u64 = ranges.iter().map(|(a, b)| b - a).sum();
        assert_eq!(count, SLOTS / 3, "{hosts:?}");
    }
    let host_of = |n: u64| {
        let slot = n % SLOTS;
        hosts
            .iter()
            .find(|(_, r)| r.iter().any(|(a, b)| (*a..*b).contains(&slot)))
            .unwrap()
            .0
            .clone()
    };
    // Running on every host (each reports it).
    let deadline = Instant::now() + FAILOVER;
    while received_by_instance(&client, entry, &scene).await.len() < 3 {
        assert!(Instant::now() < deadline, "not running on every host");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // An integer key is its own hash: event n belongs to slot n mod 6.
    const EVENTS: u64 = 60;
    for n in 0..EVENTS {
        let (status, report) = call(
            &client,
            Method::POST,
            &format!(
                "{}/scenes/by-id/{scene}/nodes/by-id/{source}/inject",
                entry.base
            ),
            Some(json!({"payload": {"n": n}})),
        )
        .await;
        assert_eq!(status, 200, "{report}");
    }
    let mut expected = std::collections::BTreeMap::new();
    for n in 0..EVENTS {
        *expected.entry(host_of(n)).or_insert(0u64) += 1;
    }
    let deadline = Instant::now() + FAILOVER;
    loop {
        let got = received_by_instance(&client, entry, &scene).await;
        if got == expected {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "received by instance {got:?}, expected {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // The slot-0 host's status counts what it forwarded.
    let status = scene_status(&client, entry, &scene).await;
    let forwarded = status["partition"]["forwarded"].as_u64().unwrap_or(0);
    assert_eq!(
        forwarded,
        EVENTS - expected[&host_of(0)],
        "the source's host forwarded the rest: {status}"
    );
    drop(servers);
}

#[tokio::test]
async fn slots_are_spread_over_hosts_on_postgres() {
    let _turn = common::turn().await;
    let Some(backbone) = postgres() else {
        return;
    };
    slots_are_spread_over_hosts(backbone).await;
}

/// Where `scene`'s slots run now: each host with its ranges, as the
/// Cluster page's placements list them.
/// An instance and the slot ranges it holds.
type SlotHosts = (String, Vec<(u64, u64)>);

async fn slot_hosts(client: &reqwest::Client, entry: &Server, scene: &str) -> Vec<SlotHosts> {
    let (_, placements) = get(client, entry, "/cluster/placements?limit=200").await;
    placements["placements"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["scene_id"] == json!(scene))
        .and_then(|p| p["hosts"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|h| {
            let ranges = h["slots"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| (r[0].as_u64().unwrap(), r[1].as_u64().unwrap()))
                .collect();
            (h["instance_id"].as_str().unwrap_or("?").to_string(), ranges)
        })
        .collect()
}

/// How many events the server's state store has outbox records of in
/// `schema` (one per event a stateful node handled, wherever it ran).
async fn handled(backbone: &Backbone, schema: &str) -> i64 {
    use flwrs_core::postgres::tokio_postgres;
    let (client, connection) = tokio_postgres::connect(&backbone.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let tables = client
        .query(
            "SELECT table_name::text FROM information_schema.tables \
             WHERE table_schema = $1 AND table_name LIKE '%\\_outbox'",
            &[&schema],
        )
        .await
        .unwrap_or_default();
    let mut n = 0;
    for row in tables {
        let table: String = row.get(0);
        n += client
            .query_one(
                &format!("SELECT count(*) FROM \"{schema}\".\"{table}\""),
                &[],
            )
            .await
            .map(|r| r.get::<_, i64>(0))
            .unwrap_or(0);
    }
    n
}

/// A partitioned scene on three instances, a script transform counting
/// per device with its state on the server: one host stops (its slots
/// handed over), then another stalls past its leases (its slots taken over);
/// each device's count goes on where its slot runs next, in order, every
/// event counted once.
#[cfg(unix)]
async fn counts_follow_their_slots(backbone: Backbone) {
    let binary = server_binary();
    let work = tempfile::tempdir().unwrap();
    let zips = tokio::task::spawn_blocking({
        let out = work.path().to_path_buf();
        move || ["debug_sink", "script_transform"].map(|p| package(p, &out))
    });
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}"))).replace(
            "[plugins]\n",
            &format!("[plugins]\nstate_schema_prefix = \"{prefix}_state\"\n"),
        );
        servers.push((port, spawn(dir.path(), &binary, &config, port, &[])));
    }
    for (port, server) in &servers {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    let mut servers: Vec<Server> = servers.into_iter().map(|(_, s)| s).collect();
    for zip in zips.await.unwrap() {
        install(&client, &servers[0].base, &zip).await;
    }
    let state_schema = format!("{prefix}_state_script-transform");

    let device = json!({"fields": [{"key": "device", "type": "STRING"}]});
    let make = |name: &str, defaults: Value| {
        let (client, base, name) = (client.clone(), servers[0].base.clone(), unique_name(name));
        async move {
            let (status, scene) = call(
                &client,
                Method::POST,
                &format!("{base}/scenes"),
                Some(json!({"name": name, "defaults": defaults})),
            )
            .await;
            assert!(status < 300, "{status} {scene}");
            scene["id"].as_str().unwrap().to_string()
        }
    };
    let node = |scene: &str, body: Value| {
        let (client, url) = (
            client.clone(),
            format!("{}/scenes/by-id/{scene}/nodes", servers[0].base),
        );
        async move {
            let (status, node) = call(&client, Method::POST, &url, Some(body)).await;
            assert!(status < 300, "{status} {node}");
            node["id"].as_str().unwrap().to_string()
        }
    };
    let edge = |scene: &str, from: &str, to: &str| {
        let (client, url, body) = (
            client.clone(),
            format!("{}/scenes/by-id/{scene}/edges", servers[0].base),
            json!({"source_node_id": from, "target_node_id": to}),
        );
        async move {
            let (status, edge) = call(&client, Method::POST, &url, Some(body)).await;
            assert!(status < 300, "{status} {edge}");
        }
    };
    // The feed: a tunnel sink in a scene of its own.
    let feed = unique_name("feed");
    let feeding = make("feeding", json!({})).await;
    node(
        &feeding,
        json!({"plugin_id": "flwrs.tunnel-sink", "config": {"launch": "local",
            "launch_args": {"broadcast_id": feed, "schema": device}}}),
    )
    .await;
    set_enabled(&client, &servers[0], &feeding, true).await;

    const SLOTS: u64 = 8;
    let scene = make(
        "counting",
        json!({"partitioning": {"slots": SLOTS, "hosts": {"min": 1, "max": 3}}}),
    )
    .await;
    let source = node(
        &scene,
        json!({"plugin_id": "flwrs.tunnel-source", "config": {"launch": "local",
            "launch_args": {"broadcast_id": feed}, "partition": {"key": ["device"]}}}),
    )
    .await;
    let counter = node(
        &scene,
        json!({"plugin_id": "script-transform", "config": {"launch": "local", "launch_args": {
            "schemas": {"in": device, "out": {"fields": [{"key": "device", "type": "STRING"},
                {"key": "n", "type": "U64"}]}},
            "script": "local n = (load(payload.device) or 0) + 1\nstore(payload.device, n)\nreturn { device = payload.device, n = n }",
            "state": {"backend": "server"}}}}),
    )
    .await;
    let sink = node(
        &scene,
        json!({"plugin_id": "debug-sink", "config": {"launch": "local"}}),
    )
    .await;
    edge(&scene, &source, &counter).await;
    edge(&scene, &counter, &sink).await;
    set_enabled(&client, &servers[0], &scene, true).await;

    const DEVICES: usize = 8;
    let devices: Vec<String> = (0..DEVICES).map(|d| format!("d{d}")).collect();
    // Sent through `via`; while the source's instance is starting the
    // scene (or the source moves) the inject waits for it.
    let send_round = async |via: &Server, phase: &str| {
        for d in &devices {
            let deadline = Instant::now() + FAILOVER;
            let mut waited = 0;
            loop {
                let (status, report) = call(
                    &client,
                    Method::POST,
                    &format!(
                        "{}/scenes/by-id/{scene}/nodes/by-id/{source}/inject",
                        via.base
                    ),
                    Some(json!({"payload": {"device": d}})),
                )
                .await;
                if status == 200 {
                    break;
                }
                assert!(
                    status == 409 && Instant::now() < deadline,
                    "{phase}: {status} {report}"
                );
                waited += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if waited > 0 {
                eprintln!("{phase}: {d} waited {waited} times");
            }
        }
    };
    let until_hosts = async |via: &Server, what: &str, ok: &dyn Fn(&[SlotHosts]) -> bool| {
        let deadline = Instant::now() + FAILOVER;
        loop {
            let hosts = slot_hosts(&client, via, &scene).await;
            if ok(&hosts) {
                return hosts;
            }
            assert!(Instant::now() < deadline, "{what}: {hosts:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let until_handled = async |n: i64| {
        let deadline = Instant::now() + FAILOVER;
        loop {
            let got = handled(&backbone, &state_schema).await;
            if got == n {
                return;
            }
            assert!(got < n, "{got} events counted, {n} sent: some twice");
            assert!(Instant::now() < deadline, "{got} of {n} events counted");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };

    // Three hosts; three rounds, one through each: the source runs on slot
    // 0's alone, and the others pass it on.
    until_hosts(&servers[0], "never on 3 hosts", &|h| h.len() == 3).await;
    for (round, via) in servers.iter().enumerate() {
        send_round(via, &format!("round {round}")).await;
    }
    until_handled(3 * DEVICES as i64).await;

    // One host stops: its slots are handed over, and the counts go on.
    common::stop_gracefully(&mut servers[2]);
    until_hosts(&servers[0], "still on node-2", &|h| {
        h.len() == 2 && h.iter().all(|(id, _)| id != "node-2")
    })
    .await;
    send_round(&servers[0], "after the stop").await;
    until_handled(4 * DEVICES as i64).await;

    // Another stalls past its leases: the last one takes its slots over.
    common::pause(&servers[1], true);
    until_hosts(&servers[0], "never all on node-0", &|h| {
        h.len() == 1 && h[0].0 == "node-0" && h[0].1 == [(0, SLOTS)]
    })
    .await;
    send_round(&servers[0], "after the stall").await;
    until_handled(5 * DEVICES as i64).await;

    // What node-0's sink logged: per device, counts rising, the last 5.
    let path = format!("/scenes/by-id/{scene}/nodes/by-id/{sink}/events?limit=1000&order=oldest");
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (_, page) = get(&client, &servers[0], &path).await;
        let mut seen: std::collections::BTreeMap<String, Vec<u64>> = Default::default();
        for e in page["entries"].as_array().into_iter().flatten() {
            let p = &e["payload"];
            if let (Some(d), Some(n)) = (p["device"].as_str(), p["n"].as_u64()) {
                seen.entry(d.to_string()).or_default().push(n);
            }
        }
        for counts in seen.values() {
            assert!(
                counts.windows(2).all(|w| w[0] < w[1]),
                "a device's counts out of order: {seen:?}"
            );
        }
        if devices
            .iter()
            .all(|d| seen.get(d).and_then(|c| c.last()) == Some(&5))
        {
            break;
        }
        assert!(Instant::now() < deadline, "last counts not 5: {seen:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    common::pause(&servers[1], false);
    for server in servers.iter_mut().take(2) {
        common::stop_gracefully(server);
    }
}

/// A SQL source on three hosts reading one table: each emits the rows of
/// its slots (the key `id`; one integer: slot `id % 8`), so each row is
/// written once by the SQL sink; after a host stops, its slots' cursors
/// (kept on the server per slot) go on where it left off.
async fn rows_are_split_over_hosts(backbone: Backbone) {
    use flwrs_core::postgres::tokio_postgres;
    let binary = server_binary();
    let work = tempfile::tempdir().unwrap();
    let zips = tokio::task::spawn_blocking({
        let out = work.path().to_path_buf();
        move || ["sql_source", "sql_sink"].map(|p| package(p, &out))
    });
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let rows = format!("{prefix}_rows");
    let (db, connection) = tokio_postgres::connect(&backbone.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    db.batch_execute(&format!(
        "CREATE SCHEMA {rows}; CREATE TABLE {rows}.t (id int8 PRIMARY KEY); \
         CREATE TABLE {rows}.t_out (id int8 NOT NULL)"
    ))
    .await
    .unwrap();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let mut servers = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}"))).replace(
            "[plugins]\n",
            &format!("[plugins]\nstate_schema_prefix = \"{prefix}_state\"\n"),
        );
        servers.push((port, spawn(dir.path(), &binary, &config, port, &[])));
    }
    for (port, server) in &servers {
        wait_for_port(*port, "an instance");
        wait_ready(&client, server).await;
    }
    let mut servers: Vec<Server> = servers.into_iter().map(|(_, s)| s).collect();
    for zip in zips.await.unwrap() {
        install(&client, &servers[0].base, &zip).await;
    }
    let base = servers[0].base.clone();
    let post = async |path: String, body: Value| {
        let (status, answer) =
            call(&client, Method::POST, &format!("{base}{path}"), Some(body)).await;
        assert!(status < 300, "{path}: {status} {answer}");
        answer["id"].as_str().unwrap_or_default().to_string()
    };
    const SLOTS: u64 = 8;
    let scene = post(
        "/scenes".into(),
        json!({"name": unique_name("rows"),
            "defaults": {"partitioning": {"slots": SLOTS, "hosts": {"min": 1, "max": 3}}}}),
    )
    .await;
    let pg = json!({"type": "postgres", "url": backbone.url, "tls": "disable"});
    let source = post(
        format!("/scenes/by-id/{scene}/nodes"),
        json!({"plugin_id": "sql-source", "config": {"launch": "local",
            "partition": {"key": ["id"]},
            "launch_args": {"connection": pg,
                "query": format!("SELECT id FROM {rows}.t WHERE id > :@cursor ORDER BY id LIMIT 7"),
                "trigger": "interval", "interval": "300ms",
                "emit": "new", "cursor": "id", "cursor_start": 0,
                "state": {"backend": "server"}}}}),
    )
    .await;
    let sink = post(
        format!("/scenes/by-id/{scene}/nodes"),
        json!({"plugin_id": "sql-sink", "config": {"launch": "local", "launch_args": {
            "connection": pg, "table": format!("{rows}.t_out"), "op": "insert",
            "in_schema": {"fields": [{"key": "id", "type": "I64"}]}}}}),
    )
    .await;
    post(
        format!("/scenes/by-id/{scene}/edges"),
        json!({"source_node_id": source, "target_node_id": sink}),
    )
    .await;
    set_enabled(&client, &servers[0], &scene, true).await;
    let deadline = Instant::now() + FAILOVER;
    while slot_hosts(&client, &servers[0], &scene).await.len() < 3 {
        assert!(Instant::now() < deadline, "never on 3 hosts");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let insert = async |from: i64, to: i64| {
        db.execute(
            &format!("INSERT INTO {rows}.t SELECT generate_series($1::int8, $2::int8)"),
            &[&from, &to],
        )
        .await
        .unwrap();
    };
    // (rows written, distinct ids written)
    let written = async || {
        let row = db
            .query_one(
                &format!("SELECT count(*), count(DISTINCT id) FROM {rows}.t_out"),
                &[],
            )
            .await
            .unwrap();
        (row.get::<_, i64>(0), row.get::<_, i64>(1))
    };
    let until_written = async |n: i64, what: &str| {
        let deadline = Instant::now() + FAILOVER * 2;
        loop {
            let (all, distinct) = written().await;
            if distinct == n {
                return all;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: {distinct} of {n} rows written"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };

    insert(1, 40).await;
    let all = until_written(40, "three hosts").await;
    // Give a host reading everything time to show up.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        written().await,
        (40, 40),
        "a row written twice ({all} at first)"
    );

    // A host stops: the others take its slots and their cursors over.
    common::stop_gracefully(&mut servers[2]);
    let deadline = Instant::now() + FAILOVER;
    loop {
        let hosts = slot_hosts(&client, &servers[0], &scene).await;
        if hosts.len() == 2 && hosts.iter().all(|(id, _)| id != "node-2") {
            break;
        }
        assert!(Instant::now() < deadline, "still on node-2: {hosts:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    insert(41, 60).await;
    until_written(60, "after the stop").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (all, distinct) = written().await;
    assert_eq!(distinct, 60);
    // At least once: a row its stopped host sent but hadn't noted yet may
    // come again.
    eprintln!("after the stop: {} rows written again", all - distinct);
    assert!(all - distinct <= 7, "{all} rows written for {distinct}");

    for server in servers.iter_mut().take(2) {
        common::stop_gracefully(server);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn rows_are_split_over_hosts_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => rows_are_split_over_hosts(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn counts_follow_their_slots_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => counts_follow_their_slots(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// A few instances on one backbone, with the API calls the spread-scene
/// tests make.
struct Spread {
    /// What the run's schemas (databases) start with.
    prefix: String,
    client: reqwest::Client,
    servers: Vec<Server>,
    _dirs: Vec<tempfile::TempDir>,
    _dropped: flwrs_core::testing::Cleanup,
}

impl Spread {
    /// `n` instances (`node-0` …), `extra` appended to each config, with
    /// `plugins` (folders under `plugins/`) installed.
    async fn start(backbone: Backbone, n: usize, extra: &str, plugins: &[&'static str]) -> Self {
        let binary = server_binary();
        let work = tempfile::tempdir().unwrap();
        let zips = tokio::task::spawn_blocking({
            let out = work.path().to_path_buf();
            let plugins = plugins.to_vec();
            move || {
                plugins
                    .into_iter()
                    .map(|p| package(p, &out))
                    .collect::<Vec<_>>()
            }
        });
        let prefix = flwrs_core::testing::test_name();
        let dropped = dropped_after(&backbone, &prefix);
        let dirs: Vec<_> = (0..n).map(|_| tempfile::tempdir().unwrap()).collect();
        let client = reqwest::Client::new();
        let mut started = vec![];
        for (i, dir) in dirs.iter().enumerate() {
            let port = free_port();
            let mut config = cluster_config(port, &backbone, &prefix, Some(&format!("node-{i}")))
                .replace(
                    "[plugins]\n",
                    &format!("[plugins]\nstate_schema_prefix = \"{prefix}_state\"\n"),
                );
            config.push_str(extra);
            started.push((port, spawn(dir.path(), &binary, &config, port, &[])));
        }
        for (port, server) in &started {
            wait_for_port(*port, "an instance");
            wait_ready(&client, server).await;
        }
        let servers: Vec<Server> = started.into_iter().map(|(_, s)| s).collect();
        for zip in zips.await.unwrap() {
            install(&client, &servers[0].base, &zip).await;
        }
        drop(work);
        Self {
            prefix,
            client,
            servers,
            _dirs: dirs,
            _dropped: dropped,
        }
    }

    fn entry(&self) -> &Server {
        &self.servers[0]
    }

    async fn scene(&self, name: &str, defaults: Value) -> String {
        let (status, scene) = call(
            &self.client,
            Method::POST,
            &format!("{}/scenes", self.entry().base),
            Some(json!({"name": unique_name(name), "defaults": defaults})),
        )
        .await;
        assert!(status < 300, "{status} {scene}");
        scene["id"].as_str().unwrap().to_string()
    }

    async fn node(&self, scene: &str, body: Value) -> String {
        let url = format!("{}/scenes/by-id/{scene}/nodes", self.entry().base);
        let (status, node) = call(&self.client, Method::POST, &url, Some(body)).await;
        assert!(status < 300, "{status} {node}");
        node["id"].as_str().unwrap().to_string()
    }

    async fn edge(&self, scene: &str, from: &str, to: &str) {
        let url = format!("{}/scenes/by-id/{scene}/edges", self.entry().base);
        let body = json!({"source_node_id": from, "target_node_id": to});
        let (status, edge) = call(&self.client, Method::POST, &url, Some(body)).await;
        assert!(status < 300, "{status} {edge}");
    }

    async fn enable(&self, scene: &str) {
        set_enabled(&self.client, self.entry(), scene, true).await;
    }

    /// Waits until `scene`'s slot map satisfies `ok`; the map.
    async fn until_hosts(
        &self,
        scene: &str,
        what: &str,
        ok: impl Fn(&[SlotHosts]) -> bool,
    ) -> Vec<SlotHosts> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let hosts = slot_hosts(&self.client, self.entry(), scene).await;
            if ok(&hosts) {
                return hosts;
            }
            assert!(Instant::now() < deadline, "{what}: {hosts:?}");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// Events each live instance's nodes of `scene` received, as reported.
    async fn received(&self, scene: &str) -> std::collections::BTreeMap<String, u64> {
        received_by_instance(&self.client, self.entry(), scene).await
    }
}

/// The instance holding `slot` in a slot map.
fn host_of_slot(hosts: &[SlotHosts], slot: u64) -> Option<String> {
    hosts
        .iter()
        .find(|(_, r)| r.iter().any(|(a, b)| (*a..*b).contains(&slot)))
        .map(|(id, _)| id.clone())
}

/// Rebalancing a spread scene moves slots, not the scene: a ticker keyed
/// by a Lua script (`seq % 2`: slots 0 and 1, both on the first host's
/// range) loads one host; rebalancing moves one of the two to the other
/// host (an end of the busy host's range), and events reach both.
async fn slots_move_by_load(backbone: Backbone) {
    let spread = Spread::start(
        backbone,
        2,
        "\n[cluster.capacity]\nevents_per_second = 50\n\n[cluster.rebalance]\nmode = \"auto\"\nthreshold = 0.05\nsustain = \"1s\"\ncooldown = \"1s\"\n",
        &["ticker", "debug_sink"],
    )
    .await;
    let scene = spread
        .scene(
            "busy",
            json!({"partitioning": {"slots": 4, "hosts": {"min": 2, "max": 2}}}),
        )
        .await;
    let ticker = spread
        .node(
            &scene,
            json!({"plugin_id": "ticker", "config": {"launch": "local",
                "launch_args": {"interval": "50ms"},
                "partition": {"lua": "return payload.seq % 2"}}}),
        )
        .await;
    let sink = spread
        .node(
            &scene,
            json!({"plugin_id": "debug-sink", "config": {"launch": "local"}}),
        )
        .await;
    spread.edge(&scene, &ticker, &sink).await;
    spread.enable(&scene).await;

    let first = spread
        .until_hosts(&scene, "never on two hosts", |h| h.len() == 2)
        .await;
    let busy = host_of_slot(&first, 0).unwrap();
    assert_eq!(
        host_of_slot(&first, 1).as_deref(),
        Some(busy.as_str()),
        "{first:?}"
    );
    // Slot 1 moves away from the busy host; slot 0 (and the ticker) stay.
    let deadline = Instant::now() + Duration::from_secs(90);
    let moved = loop {
        let hosts = slot_hosts(&spread.client, spread.entry(), &scene).await;
        if host_of_slot(&hosts, 0) != host_of_slot(&hosts, 1) && hosts.len() == 2 {
            break hosts;
        }
        if Instant::now() > deadline {
            let (_, rebalance) = get(&spread.client, spread.entry(), "/cluster/rebalance").await;
            let (_, instances) = get(&spread.client, spread.entry(), "/cluster/instances").await;
            panic!("slots 0 and 1 never split: {hosts:?}\n{rebalance:#}\n{instances:#}");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let ids: Vec<String> = moved.iter().map(|(id, _)| id.clone()).collect();
    let (status, rebalance) = get(&spread.client, spread.entry(), "/cluster/rebalance").await;
    assert_eq!(status, 200, "{rebalance}");
    assert!(
        rebalance["state"]["recent"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| m["scenes"] == json!([scene])
                && m["slots"].as_array().is_some_and(|s| !s.is_empty())),
        "a slot move: {rebalance:#}"
    );
    // Both hosts' sinks get their slot's events from then on, and neither
    // started over (a host keeping part of its slots runs on: its counters
    // never go down).
    let before = spread.received(&scene).await;
    let mut last = before.clone();
    let deadline = Instant::now() + FAILOVER;
    loop {
        let got = spread.received(&scene).await;
        for (id, n) in &got {
            let seen = last.entry(id.clone()).or_insert(*n);
            assert!(*n >= *seen, "{id} started over: {last:?} → {got:?}");
            *seen = *n;
        }
        let grew = |id: &String| {
            got.get(id).copied().unwrap_or(0) > before.get(id).copied().unwrap_or(0) + 10
        };
        if ids.iter().all(grew) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "not both receiving: {before:?} → {got:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn slots_move_by_load_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => slots_move_by_load(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// A host of a spread scene killed outright: once its leases run out, its
/// slots go to the others, and the events keyed to them reach their new
/// hosts.
#[cfg(unix)]
async fn a_killed_hosts_slots_go_on(backbone: Backbone) {
    let mut spread = Spread::start(backbone, 3, "", &["debug_sink"]).await;
    let schema = json!({"fields": [{"key": "n", "type": "U64"}]});
    let feed = unique_name("feed");
    let feeding = spread.scene("feeding", json!({})).await;
    spread
        .node(
            &feeding,
            json!({"plugin_id": "flwrs.tunnel-sink", "config": {"launch": "local",
                "launch_args": {"broadcast_id": feed, "schema": schema}}}),
        )
        .await;
    spread.enable(&feeding).await;
    const SLOTS: u64 = 6;
    let scene = spread
        .scene(
            "spread",
            json!({"partitioning": {"slots": SLOTS, "hosts": {"min": 1, "max": 3}}}),
        )
        .await;
    let source = spread
        .node(
            &scene,
            json!({"plugin_id": "flwrs.tunnel-source", "config": {"launch": "local",
                "launch_args": {"broadcast_id": feed}, "partition": {"key": ["n"]}}}),
        )
        .await;
    let sink = spread
        .node(
            &scene,
            json!({"plugin_id": "debug-sink", "config": {"launch": "local"}}),
        )
        .await;
    spread.edge(&scene, &source, &sink).await;
    spread.enable(&scene).await;
    let hosts = spread
        .until_hosts(&scene, "never on three hosts", |h| h.len() == 3)
        .await;

    // Kill a host that isn't slot 0's (the source's).
    let first = host_of_slot(&hosts, 0).unwrap();
    let victim = hosts
        .iter()
        .map(|(id, _)| id.clone())
        .find(|id| *id != first)
        .unwrap();
    let index: usize = victim.trim_start_matches("node-").parse().unwrap();
    spread.servers[index].child.kill().unwrap();
    let _ = spread.servers[index].child.wait();
    let hosts = spread
        .until_hosts(&scene, "its slots never moved on", |h| {
            h.len() == 2
                && h.iter().all(|(id, _)| *id != victim)
                && h.iter()
                    .map(|(_, r)| r.iter().map(|(a, b)| b - a).sum::<u64>())
                    .sum::<u64>()
                    == SLOTS
        })
        .await;
    // Running on both again.
    let live: Vec<String> = hosts.iter().map(|(id, _)| id.clone()).collect();
    let deadline = Instant::now() + FAILOVER;
    let before = loop {
        let got = spread.received(&scene).await;
        if live.iter().all(|id| got.contains_key(id)) {
            break got;
        }
        assert!(
            Instant::now() < deadline,
            "not running on {live:?}: {got:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let entry = spread
        .servers
        .iter()
        .find(|s| s.base != spread.servers[index].base)
        .unwrap();
    const EVENTS: u64 = 30;
    for n in 0..EVENTS {
        // Until the scene answers again (its slots taken over).
        let deadline = Instant::now() + FAILOVER;
        loop {
            let (status, report) = call(
                &spread.client,
                Method::POST,
                &format!(
                    "{}/scenes/by-id/{scene}/nodes/by-id/{source}/inject",
                    entry.base
                ),
                Some(json!({"payload": {"n": n}})),
            )
            .await;
            if status == 200 {
                break;
            }
            assert!(
                status == 409 && Instant::now() < deadline,
                "{status} {report}"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    let mut expected = std::collections::BTreeMap::new();
    for n in 0..EVENTS {
        *expected
            .entry(host_of_slot(&hosts, n % SLOTS).unwrap())
            .or_insert(0u64) += 1;
    }
    let deadline = Instant::now() + FAILOVER;
    loop {
        let got = spread.received(&scene).await;
        let delta: std::collections::BTreeMap<String, u64> = live
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    got.get(id).copied().unwrap_or(0) - before.get(id).copied().unwrap_or(0),
                )
            })
            .filter(|(_, n)| *n > 0)
            .collect();
        if delta == expected {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "received since the kill {delta:?}, expected {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_hosts_slots_go_on_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => a_killed_hosts_slots_go_on(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// An embedded MQTT broker; its port and a link to publish through.
fn broker_with_link() -> (u16, rumqttd::local::LinkTx) {
    let port = free_port();
    let config: rumqttd::Config = serde_json::from_value(json!({
        "id": 0,
        "router": { "max_connections": 100, "max_outgoing_packet_count": 200,
                    "max_segment_size": 1048576, "max_segment_count": 10 },
        "v5": { "1": { "name": "v5", "listen": format!("127.0.0.1:{port}"), "next_connection_delay_ms": 1,
                       "connections": { "connection_timeout_ms": 60000, "max_payload_size": 1048576,
                                        "max_inflight_count": 100, "dynamic_filters": true } } },
    }))
    .unwrap();
    let mut broker = rumqttd::Broker::new(config);
    let (link, _rx) = broker.link("e2e-publisher").unwrap();
    std::thread::spawn(move || broker.start().unwrap());
    wait_for_port(port, "the broker");
    (port, link)
}

/// An MQTT source on several instances (every host of a partitioned scene,
/// or a cool scene's replicas) subscribes with a shared subscription: the
/// broker hands each message to one of them.
async fn mqtt_messages_are_shared_between_instances(backbone: Backbone, defaults: Value) {
    let (broker, mut link) = broker_with_link();
    let spread = Spread::start(backbone, 2, "", &["mqtt_source", "debug_sink"]).await;
    let scene = spread.scene("shared", defaults).await;
    let source = spread
        .node(
            &scene,
            json!({"plugin_id": "mqtt-source", "config": {"launch": "local", "launch_args": {
                "broker_url": format!("mqtt://127.0.0.1:{broker}"),
                "subscriptions": [{"filter": "e2e/shared/#", "qos": 1}]}}}),
        )
        .await;
    let sink = spread
        .node(
            &scene,
            json!({"plugin_id": "debug-sink", "config": {"launch": "local"}}),
        )
        .await;
    spread.edge(&scene, &source, &sink).await;
    spread.enable(&scene).await;
    let ids = ["node-0".to_string(), "node-1".to_string()];
    // Both sources connected: each instance reports its nodes running.
    let deadline = Instant::now() + FAILOVER;
    while running_everywhere(&spread, &scene, &ids, 2).await.is_none() {
        assert!(Instant::now() < deadline, "not running everywhere");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    const MESSAGES: u64 = 40;
    for n in 0..MESSAGES {
        link.publish(format!("e2e/shared/{n}"), format!("{n}"))
            .unwrap();
    }
    let deadline = Instant::now() + FAILOVER;
    loop {
        let got = spread.received(&scene).await;
        let total: u64 = ids.iter().map(|id| got.get(id).copied().unwrap_or(0)).sum();
        // The sinks received them, each message once.
        if total == MESSAGES {
            break;
        }
        assert!(Instant::now() < deadline, "received {got:?} of {MESSAGES}");
        assert!(total <= MESSAGES, "a message twice: {got:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // No repeat comes later, and each source took a part of them.
    tokio::time::sleep(Duration::from_secs(2)).await;
    // (Their figures come with the instances' next reports.)
    let deadline = Instant::now() + FAILOVER;
    let emitted = loop {
        let rows = scene_by_instance(&spread.client, spread.entry(), &scene).await;
        let emitted = ids
            .each_ref()
            .map(|id| rows[id]["emitted"].as_u64().unwrap_or(0));
        if emitted.iter().sum::<u64>() >= MESSAGES || Instant::now() >= deadline {
            break emitted;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    assert_eq!(emitted.iter().sum::<u64>(), MESSAGES, "{emitted:?}");
    assert!(emitted.iter().all(|n| *n > 0), "{emitted:?}");
}

/// Remote plugins of a partitioned scene: a ticker on the host of slot 0
/// and a sink on every host, so two plugins with one id. Each finds an
/// instance that needs it, whichever it asks; both sinks get their slots'
/// events. When the ticker's host dies, everything goes on on the other.
#[cfg(unix)]
async fn remote_plugins_of_a_partitioned_scene(backbone: Backbone) {
    let mut spread = Spread::start(backbone, 2, "", &["ticker", "debug_sink"]).await;
    let scene = spread
        .scene(
            "remote",
            json!({"partitioning": {"slots": 2, "hosts": {"min": 1, "max": 2}}}),
        )
        .await;
    let token = "e2e-remote-token-0123456789abcdef";
    let (ticker_id, sink_id) = (unique_name("ticker"), unique_name("sink"));
    let ticker = spread
        .node(
            &scene,
            json!({"plugin_id": "ticker", "config": {"launch": "remote",
                "remote_id": ticker_id, "token": token,
                "partition": {"lua": "return payload.seq % 2"}}}),
        )
        .await;
    let sink = spread
        .node(
            &scene,
            json!({"plugin_id": "debug-sink", "config": {"launch": "remote",
                "remote_id": sink_id, "token": token}}),
        )
        .await;
    spread.edge(&scene, &ticker, &sink).await;
    spread.enable(&scene).await;
    let hosts = spread
        .until_hosts(&scene, "never on two hosts", |h| h.len() == 2)
        .await;
    let (first, other) = (
        host_of_slot(&hosts, 0).unwrap(),
        host_of_slot(&hosts, 1).unwrap(),
    );
    assert_ne!(first, other);

    // All ask the host of slot 1 first.
    let (_, body) = cluster_view(&spread.client, spread.entry()).await;
    let port_of = |id: &str| {
        let instances = body["instances"].as_array().unwrap();
        let row = instances.iter().find(|i| i["id"] == json!(id)).unwrap();
        let hub = row["addresses"]["hub"].as_str().unwrap();
        hub.rsplit_once(':').unwrap().1.to_string()
    };
    let ports = format!("{},{}", port_of(&other), port_of(&first));
    let work = tempfile::tempdir().unwrap();
    let start = |plugin: &str, id: &str, rest: &[&str]| {
        let program = plugin_program(plugin);
        Killed(
            std::process::Command::new(&program)
                .args([
                    "--id",
                    id,
                    "--host",
                    "127.0.0.1,127.0.0.1",
                    "--port",
                    &ports,
                ])
                .args(rest)
                .env("FLWRS_TOKEN", token)
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap_or_else(|e| panic!("{}: {e}", program.display())),
        )
    };
    let dir = |n: &str| work.path().join(n).display().to_string();
    let _sinks = [
        start("debug_sink", &sink_id, &["--dir", &dir("a")]),
        start("debug_sink", &sink_id, &["--dir", &dir("b")]),
    ];
    let _ticker = start("ticker", &ticker_id, &["--interval", "100ms"]);

    let grows = async |spread: &Spread, ids: &[&String]| {
        let before = spread.received(&scene).await;
        let deadline = Instant::now() + 2 * FAILOVER;
        loop {
            let got = spread.received(&scene).await;
            let of = |m: &std::collections::BTreeMap<String, u64>, id: &String| {
                m.get(id).copied().unwrap_or(0)
            };
            if ids.iter().all(|id| of(&got, id) > of(&before, id) + 5) {
                break;
            }
            assert!(Instant::now() < deadline, "{ids:?}: {before:?} → {got:?}");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    grows(&spread, &[&first, &other]).await;

    // The host of slot 0 dies: the ticker follows it to the other one.
    let index: usize = first.strip_prefix("node-").unwrap().parse().unwrap();
    let mut dead = spread.servers.remove(index);
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    spread
        .until_hosts(&scene, "both slots on the host left", |h| {
            host_of_slot(h, 0).as_ref() == Some(&other)
                && host_of_slot(h, 1).as_ref() == Some(&other)
        })
        .await;
    grows(&spread, &[&other]).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn remote_plugins_of_a_partitioned_scene_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => remote_plugins_of_a_partitioned_scene(backbone).await,
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// `Some` when each of `ids` reports `scene` running with `nodes` nodes up.
async fn running_everywhere(
    spread: &Spread,
    scene: &str,
    ids: &[String],
    nodes: u64,
) -> Option<()> {
    let rows = scene_by_instance(&spread.client, spread.entry(), scene).await;
    let up = ids
        .iter()
        .filter(|id| {
            rows.get(*id)
                .is_some_and(|r| r["running_nodes"].as_u64() == Some(nodes))
        })
        .count();
    (up == ids.len()).then_some(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mqtt_messages_are_shared_between_hosts_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => {
            let defaults = json!({"partitioning": {"slots": 2, "hosts": {"min": 2, "max": 2}}});
            mqtt_messages_are_shared_between_instances(backbone, defaults).await
        }
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mqtt_messages_are_shared_between_replicas_on_postgres() {
    let _turn = common::turn().await;
    match postgres() {
        Some(backbone) => {
            let defaults = json!({"mode": "cool", "replicas": {"min": 2}});
            mqtt_messages_are_shared_between_instances(backbone, defaults).await
        }
        None => eprintln!("skipped: FLWRS_TEST_POSTGRES isn't set"),
    }
}

/// Three instances on `backbone` with `packages` installed, and a cool
/// scene of a ticker (injected into) followed by `chain` (plugin and
/// config, each fed by the one before), running; every instance runs a
/// replica of the node at `everywhere` (an index into `chain`; none: every
/// node runs somewhere). `broker`: where the shared queues go (else the
/// backbone). `extra`: more of each instance's config, `hub`: lines of its
/// `[hub]` section. The servers, the
/// scene's id, the ticker's and the chain's node ids.
#[cfg(unix)]
#[allow(clippy::too_many_arguments, reason = "a test helper's knobs")]
async fn cool_chain(
    backbone: &Backbone,
    broker: Option<&Broker>,
    prefix: &str,
    dirs: &[tempfile::TempDir],
    client: &reqwest::Client,
    packages: &'static [&'static str],
    chain: Vec<(&str, Value)>,
    everywhere: Option<usize>,
    extra: &str,
    hub: &str,
) -> (Vec<Server>, String, String, Vec<String>) {
    let binary = server_binary();
    let work = tempfile::tempdir().unwrap();
    let zips = tokio::task::spawn_blocking({
        let out = work.path().to_path_buf();
        move || {
            packages
                .iter()
                .map(|p| package(p, &out))
                .collect::<Vec<_>>()
        }
    });
    let mut servers = vec![];
    let mut ports = vec![];
    for (i, dir) in dirs.iter().enumerate() {
        let port = free_port();
        let mut config = cluster_config(port, backbone, prefix, Some(&format!("node-{i}")))
            .replace(
                "[plugins]\n",
                &format!("[plugins]\nstate_schema_prefix = \"{prefix}_state\"\n"),
            )
            .replace("[hub]\n", &format!("[hub]\n{hub}"))
            + extra;
        if let Some(broker) = broker {
            config = config.replace(
                "[director]\n",
                "[director]\ncool_queue_store = \"broker\"\n",
            ) + &broker.section;
        }
        ports.push(port);
        servers.push(spawn(dir.path(), &binary, &config, port, &[]));
    }
    for (port, server) in ports.iter().zip(&servers) {
        wait_for_port(*port, "an instance");
        wait_ready(client, server).await;
    }
    for zip in zips.await.unwrap() {
        install(client, &servers[0].base, &zip).await;
    }

    let (status, scene) = call(
        client,
        Method::POST,
        &format!("{}/scenes", servers[0].base),
        Some(json!({"name": unique_name("cool")})),
    )
    .await;
    assert!(status < 300, "{status} {scene}");
    let scene_id = scene["id"].as_str().unwrap().to_string();
    let base = format!("{}/scenes/by-id/{scene_id}", servers[0].base);
    let (status, body) = call(
        client,
        Method::PUT,
        &base,
        Some(json!({"name": scene["name"], "defaults": {"mode": "cool"}})),
    )
    .await;
    assert!(status < 300, "{status} {body}");
    let node = async |plugin: &str, config: Value| {
        let (status, node) = call(
            client,
            Method::POST,
            &format!("{base}/nodes"),
            Some(json!({"plugin_id": plugin, "config": config})),
        )
        .await;
        assert!(status < 300, "{status} {node}");
        node["id"].as_str().unwrap().to_string()
    };
    let ticker = node(
        "ticker",
        json!({"launch": "local", "launch_args": {"interval": "1h"}}),
    )
    .await;
    let mut ids = vec![];
    let mut from = ticker.clone();
    for (plugin, config) in chain {
        let id = node(plugin, config).await;
        let (status, edge) = call(
            client,
            Method::POST,
            &format!("{base}/edges"),
            Some(json!({"source_node_id": from, "target_node_id": id})),
        )
        .await;
        assert!(status < 300, "{status} {edge}");
        from = id.clone();
        ids.push(id);
    }
    set_enabled(client, &servers[0], &scene_id, true).await;

    let Some(everywhere) = everywhere else {
        let all = ids.clone();
        until_status(client, &servers[0], &scene_id, "every node running", |b| {
            all.iter()
                .all(|id| node_report(b, id)["status"]["state"] == "RUNNING")
        })
        .await;
        return (servers, scene_id, ticker, ids);
    };
    // Each instance runs a replica of that node: its status there says so.
    let wanted = ids[everywhere].clone();
    let runs = |b: &Value| {
        b["nodes"].as_array().is_some_and(|nodes| {
            nodes
                .iter()
                .any(|n| n["node_id"] == json!(wanted) && n["status"]["state"] == "RUNNING")
        })
    };
    for server in &servers {
        until_status(client, server, &scene_id, "a replica running", runs).await;
    }
    (servers, scene_id, ticker, ids)
}

/// [`cool_chain`] with a debug sink configured by `sink` (three replicas).
#[cfg(unix)]
async fn cool_sink_scene(
    backbone: &Backbone,
    broker: Option<&Broker>,
    prefix: &str,
    dirs: &[tempfile::TempDir],
    client: &reqwest::Client,
    sink: Value,
    hub: &str,
) -> (Vec<Server>, String, String, String) {
    let (servers, scene, ticker, ids) = cool_chain(
        backbone,
        broker,
        prefix,
        dirs,
        client,
        &["ticker", "debug_sink"],
        vec![("debug-sink", sink)],
        Some(0),
        "",
        hub,
    )
    .await;
    (servers, scene, ticker, ids[0].clone())
}

/// Injects `payloads` as the ticker's, through `server`.
#[cfg(unix)]
async fn inject_ticks(
    client: &reqwest::Client,
    server: &Server,
    scene: &str,
    ticker: &str,
    payloads: impl IntoIterator<Item = Value>,
) {
    for payload in payloads {
        let (status, report) = call(
            client,
            Method::POST,
            &format!(
                "{}/scenes/by-id/{scene}/nodes/by-id/{ticker}/inject",
                server.base
            ),
            Some(json!({"payload": payload})),
        )
        .await;
        assert_eq!(status, 200, "{report}");
    }
}

/// The labels each instance's sink replica logged, oldest first.
#[cfg(unix)]
async fn logged_labels(
    client: &reqwest::Client,
    servers: &[Server],
    scene: &str,
    sink: &str,
) -> Vec<Vec<String>> {
    let path = format!("/scenes/by-id/{scene}/nodes/by-id/{sink}/events?limit=1000&order=oldest");
    let mut out = vec![];
    for server in servers {
        let (_, page) = get(client, server, &path).await;
        out.push(
            page["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["payload"]["label"].as_str().map(str::to_string))
                .collect(),
        );
    }
    out
}

/// Waits until `done` holds for the labels the replicas logged.
#[cfg(unix)]
async fn until_logged(
    client: &reqwest::Client,
    servers: &[Server],
    scene: &str,
    sink: &str,
    what: &str,
    done: impl Fn(&[Vec<String>]) -> bool,
) -> Vec<Vec<String>> {
    // Long enough for leased events to come back (the shared queue's
    // visibility timeout, 30 s).
    let deadline = Instant::now() + 2 * FAILOVER;
    loop {
        let logged = logged_labels(client, servers, scene, sink).await;
        if done(&logged) {
            return logged;
        }
        assert!(Instant::now() < deadline, "never {what}: {logged:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A cool scene: a ticker (injected into) and a debug sink with three
/// replicas, one on each instance, sharing the sink's queue. Every event is
/// logged once, by whichever replica took it; each instance answers about
/// its own replica.
#[cfg(unix)]
async fn cool_nodes_run_as_replicas(backbone: Backbone, broker: Option<Broker>) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let (mut servers, scene_id, ticker, sink) = cool_sink_scene(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        json!({"launch": "local", "replicas": {"min": 3}}),
        "",
    )
    .await;
    inject_ticks(
        &client,
        &servers[1],
        &scene_id,
        &ticker,
        [json!({"label": "probe"})],
    )
    .await;
    let labels: Vec<String> = (0..40).map(|i| format!("e{i}")).collect();
    inject_ticks(
        &client,
        &servers[2],
        &scene_id,
        &ticker,
        labels.iter().map(|l| json!({"label": l})),
    )
    .await;
    // Every event logged once, over the three replicas' logs.
    let logged = until_logged(&client, &servers, &scene_id, &sink, "all logged", |l| {
        l.iter().map(Vec::len).sum::<usize>() > labels.len()
    })
    .await;
    let mut all: Vec<&String> = logged.iter().flatten().collect();
    all.sort();
    let n = all.len();
    all.dedup();
    assert_eq!(all.len(), n, "an event logged twice: {logged:?}");
    assert_eq!(n, labels.len() + 1, "{logged:?}");
    // Any instance's status covers every replica: one report for the sink,
    // its counters theirs added up.
    let merged = until_status(
        &client,
        &servers[0],
        &scene_id,
        "every replica counted",
        |b| {
            let report = node_report(b, &sink);
            report["replicas"].as_array().is_some_and(|r| r.len() == 3)
                && report["counters"]["received"].as_u64() == Some((labels.len() + 1) as u64)
        },
    )
    .await;
    assert_eq!(
        merged["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["node_id"] == json!(sink))
            .count(),
        1,
        "{merged}"
    );
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

/// A keyed sink (`seq` its key, 8 partitions over three replicas): each
/// key's events are logged by one replica, in the order they were sent;
/// every event once.
#[cfg(unix)]
async fn keyed_nodes_split_by_key(backbone: Backbone, broker: Option<Broker>) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let (mut servers, scene_id, ticker, sink) = cool_sink_scene(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        json!({"launch": "local", "replicas": {"min": 3},
            "delivery": {"type": "keyed", "partitions": 8, "key": ["seq"]}}),
        "",
    )
    .await;
    // Six keys, five events each, sent key after key in rounds.
    let sent: Vec<(u64, String)> = (0..5)
        .flat_map(|round| (0..6u64).map(move |key| (key, format!("k{key}-{round}"))))
        .collect();
    inject_ticks(
        &client,
        &servers[0],
        &scene_id,
        &ticker,
        sent.iter()
            .map(|(key, label)| json!({"seq": key, "label": label})),
    )
    .await;
    let logged = until_logged(&client, &servers, &scene_id, &sink, "all logged", |l| {
        l.iter().map(Vec::len).sum::<usize>() >= sent.len()
    })
    .await;
    assert_eq!(
        logged.iter().map(Vec::len).sum::<usize>(),
        sent.len(),
        "{logged:?}"
    );
    for key in 0..6u64 {
        let prefix = format!("k{key}-");
        let holders: Vec<&Vec<String>> = logged
            .iter()
            .filter(|l| l.iter().any(|x| x.starts_with(&prefix)))
            .collect();
        assert_eq!(holders.len(), 1, "key {key} on one replica: {logged:?}");
        let order: Vec<&String> = holders[0]
            .iter()
            .filter(|x| x.starts_with(&prefix))
            .collect();
        let expected: Vec<String> = (0..5).map(|round| format!("{prefix}{round}")).collect();
        assert_eq!(
            order,
            expected.iter().collect::<Vec<_>>(),
            "key {key} in order"
        );
    }
    // Spread: more than one replica got keys.
    assert!(
        logged.iter().filter(|l| !l.is_empty()).count() > 1,
        "{logged:?}"
    );
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

/// A keyed transform keeping state on the server (three replicas, `seq`
/// its key): each key's count goes 1, 2, … in order, whichever replica
/// holds its partition, because the state is kept per partition and fenced
/// by the partition's lease.
#[cfg(unix)]
async fn keyed_state_is_kept_per_partition(backbone: Backbone, broker: Option<Broker>) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let counter = json!({"launch": "local", "replicas": {"min": 3},
    "delivery": {"type": "keyed", "partitions": 8, "key": ["seq"]},
    "launch_args": {
        "schemas": {
            "in": {"fields": [{"key": "seq", "type": "U64"}, {"key": "label", "type": "STRING"}]},
            "out": {"fields": [{"key": "label", "type": "STRING"}, {"key": "n", "type": "U64"}]},
        },
        "script": "local k = tostring(payload.seq)\nlocal n = (load(k) or 0) + 1\nstore(k, n)\nreturn { label = payload.label .. '#' .. n }",
        "state": {"backend": "server"},
    }});
    let (mut servers, scene_id, ticker, ids) = cool_chain(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        &["ticker", "script_transform", "debug_sink"],
        vec![
            ("script-transform", counter),
            ("debug-sink", json!({"launch": "local"})),
        ],
        Some(0),
        "",
        "",
    )
    .await;
    let sent: Vec<(u64, String)> = (0..5)
        .flat_map(|round| (0..6u64).map(move |key| (key, format!("k{key}-{round}"))))
        .collect();
    inject_ticks(
        &client,
        &servers[1],
        &scene_id,
        &ticker,
        sent.iter()
            .map(|(key, label)| json!({"seq": key, "label": label})),
    )
    .await;
    // The sink runs once: any instance answers with its log.
    let logged = until_logged(
        &client,
        &servers[..1],
        &scene_id,
        &ids[1],
        "all logged",
        |l| l.iter().map(Vec::len).sum::<usize>() >= sent.len(),
    )
    .await;
    let mut all: Vec<&String> = logged.iter().flatten().collect();
    all.sort();
    let expected: Vec<String> = {
        let mut e: Vec<String> = sent
            .iter()
            .map(|(_, label)| {
                let round: u64 = label.rsplit('-').next().unwrap().parse().unwrap();
                format!("{label}#{}", round + 1)
            })
            .collect();
        e.sort();
        e
    };
    assert_eq!(all, expected.iter().collect::<Vec<_>>(), "{logged:?}");
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

/// `node_id`'s report in a scene status.
#[cfg(unix)]
fn node_report<'a>(status: &'a Value, node_id: &str) -> &'a Value {
    status["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|n| n["node_id"] == json!(node_id)))
        .unwrap_or(&Value::Null)
}

/// A sink that scales (replicas 1 to 3, 5 events waiting per replica):
/// its one replica's plugin frozen while 30 events go in, it grows to three
/// at once; once everything is through it shrinks back, one at a time.
#[cfg(unix)]
async fn replicas_follow_the_backlog(backbone: Backbone, broker: Option<Broker>) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let (mut servers, scene_id, ticker, ids) = cool_chain(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        &["ticker", "debug_sink"],
        vec![(
            "debug-sink",
            json!({"launch": "local", "replicas": {"min": 1, "max": 3, "target_backlog": 5}}),
        )],
        None,
        "\n[cluster.autoscale]\nscale_down_after = \"2s\"\n",
        "",
    )
    .await;
    let sink = ids[0].clone();
    let status_path = format!("/scenes/by-id/{scene_id}/status");
    let (_, status) = get(&client, &servers[0], &status_path).await;
    let report = node_report(&status, &sink);
    assert_eq!(report["replicas_wanted"], 1, "{status}");
    let pid = report["replicas"][0]["status"]["pid"]
        .as_u64()
        .or_else(|| report["status"]["pid"].as_u64())
        .unwrap() as u32;
    common::pause_process(pid, true);
    let labels: Vec<String> = (0..30).map(|i| format!("a{i}")).collect();
    inject_ticks(
        &client,
        &servers[1],
        &scene_id,
        &ticker,
        labels.iter().map(|l| json!({"label": l})),
    )
    .await;
    let replicas = |b: &Value, wanted: u64| {
        let r = node_report(b, &sink);
        r["replicas_wanted"] == json!(wanted)
            && r["replicas"].as_array().is_some_and(|r| {
                r.iter()
                    .filter(|x| x["status"]["state"] == "RUNNING")
                    .count() as u64
                    == wanted
            })
    };
    until_status(&client, &servers[0], &scene_id, "three replicas", |b| {
        replicas(b, 3)
    })
    .await;
    common::pause_process(pid, false);
    until_logged(
        &client,
        &servers,
        &scene_id,
        &sink,
        "all logged",
        |logged| {
            labels
                .iter()
                .all(|x| logged.iter().flatten().any(|y| y == x))
        },
    )
    .await;
    // Down one at a time: two, then one.
    until_status(&client, &servers[0], &scene_id, "two replicas", |b| {
        replicas(b, 2)
    })
    .await;
    until_status(&client, &servers[0], &scene_id, "one replica", |b| {
        replicas(b, 1)
    })
    .await;
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

/// A replica's instance stops answering while it holds events it leased:
/// once their leases run out (the queue's visibility timeout), the other
/// replicas take them, so every event is logged at least once.
#[cfg(unix)]
async fn leased_events_of_a_stalled_replica_go_to_others(
    backbone: Backbone,
    broker: Option<Broker>,
) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let (mut servers, scene_id, ticker, sink) = cool_sink_scene(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        json!({"launch": "local", "replicas": {"min": 3}}),
        "",
    )
    .await;
    // Every replica's plugin frozen while the events go in, so each
    // instance leases some and keeps them.
    // Each instance's own replica (`here`: a cool scene's status merges the
    // replicas, a node's report standing for the first running one).
    let mut pids = vec![];
    for server in &servers {
        let (_, status) = get(
            &client,
            server,
            &format!("/scenes/by-id/{scene_id}/status?here=true"),
        )
        .await;
        pids.push(
            node_report(&status, &sink)["status"]["pid"]
                .as_u64()
                .unwrap() as u32,
        );
    }
    for pid in &pids {
        common::pause_process(*pid, true);
    }
    let labels: Vec<String> = (0..30).map(|i| format!("s{i}")).collect();
    inject_ticks(
        &client,
        &servers[0],
        &scene_id,
        &ticker,
        labels.iter().map(|l| json!({"label": l})),
    )
    .await;
    // An instance holding leased events (each takes up to a batch at
    // once, so possibly all of them): it stops answering, so nobody
    // extends their leases.
    let deadline = Instant::now() + FAILOVER;
    let stalled = loop {
        let mut found = None;
        for (i, server) in servers.iter().enumerate() {
            let (_, status) = get(
                &client,
                server,
                &format!("/scenes/by-id/{scene_id}/status?here=true"),
            )
            .await;
            let queue = &node_report(&status, &sink)["queue"];
            if queue["in_flight"].as_u64().is_some_and(|n| n > 0) {
                found = Some(i);
                break;
            }
        }
        if let Some(i) = found {
            break i;
        }
        assert!(Instant::now() < deadline, "no replica leased anything");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    common::pause(&servers[stalled], true);
    let others: Vec<usize> = (0..3).filter(|i| *i != stalled).collect();
    for i in &others {
        common::pause_process(pids[*i], false);
    }
    let mut logged: Vec<Vec<String>> = vec![];
    let deadline = Instant::now() + 2 * FAILOVER;
    while !labels
        .iter()
        .all(|x| logged.iter().flatten().any(|y| y == x))
    {
        assert!(Instant::now() < deadline, "never all logged: {logged:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        logged = vec![];
        for i in &others {
            logged.extend(
                logged_labels(
                    &client,
                    std::slice::from_ref(&servers[*i]),
                    &scene_id,
                    &sink,
                )
                .await,
            );
        }
    }
    assert!(
        logged.iter().flatten().all(|y| labels.contains(y)),
        "{logged:?}"
    );
    common::pause(&servers[stalled], false);
    common::pause_process(pids[stalled], false);
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

/// A broadcast sink: every replica logs every event, once.
#[cfg(unix)]
async fn broadcast_nodes_get_everything(backbone: Backbone, broker: Option<Broker>) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let (mut servers, scene_id, ticker, sink) = cool_sink_scene(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        json!({"launch": "local", "replicas": {"min": 3}, "delivery": {"type": "broadcast"}}),
        "",
    )
    .await;
    // Each replica reads from its place on: once all three have one (a
    // probe each has logged), what's sent next reaches all of them.
    let deadline = Instant::now() + FAILOVER;
    loop {
        inject_ticks(
            &client,
            &servers[0],
            &scene_id,
            &ticker,
            [json!({"label": "probe"})],
        )
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let logged = logged_labels(&client, &servers, &scene_id, &sink).await;
        if logged.iter().all(|x| !x.is_empty()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never a probe everywhere: {logged:?}"
        );
    }
    let labels: Vec<String> = (0..20).map(|i| format!("b{i}")).collect();
    inject_ticks(
        &client,
        &servers[1],
        &scene_id,
        &ticker,
        labels.iter().map(|l| json!({"label": l})),
    )
    .await;
    let logged = until_logged(
        &client,
        &servers,
        &scene_id,
        &sink,
        "all logged everywhere",
        |l| {
            l.iter()
                .all(|x| x.iter().filter(|y| y.starts_with('b')).count() >= labels.len())
        },
    )
    .await;
    for replica in &logged {
        let got: Vec<&String> = replica.iter().filter(|y| y.starts_with('b')).collect();
        assert_eq!(got, labels.iter().collect::<Vec<_>>(), "{logged:?}");
    }
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

/// A cool pipeline: a ticker, a transform (hashing each label) and a sink,
/// the transform and the sink with three replicas each, one on every
/// instance, each sharing its own queue. Every event goes through both,
/// once.
#[cfg(unix)]
async fn cool_pipelines_run_on_every_instance(backbone: Backbone, broker: Option<Broker>) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let hash = json!({"launch": "local", "replicas": {"min": 3}, "launch_args": {
        "in_schema": {"fields": [{"key": "label", "type": "STRING"}]},
        "steps": [{"op": "hash", "input": "label", "output": "digest", "encoding": "hex"}],
    }});
    let (mut servers, scene_id, ticker, ids) = cool_chain(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        &["ticker", "crypto", "debug_sink"],
        vec![
            ("crypto", hash),
            (
                "debug-sink",
                json!({"launch": "local", "replicas": {"min": 3}}),
            ),
        ],
        Some(1),
        "",
        "",
    )
    .await;
    let (transform, sink) = (&ids[0], &ids[1]);
    // The transform runs everywhere too.
    for server in &servers {
        until_status(&client, server, &scene_id, "a transform replica", |b| {
            node_report(b, transform)["status"]["state"] == "RUNNING"
        })
        .await;
    }
    let labels: Vec<String> = (0..40).map(|i| format!("p{i}")).collect();
    let sent = Instant::now();
    for (i, chunk) in labels.chunks(10).enumerate() {
        inject_ticks(
            &client,
            &servers[i % servers.len()],
            &scene_id,
            &ticker,
            chunk.iter().map(|l| json!({"label": l})),
        )
        .await;
    }
    let logged = until_logged(&client, &servers, &scene_id, sink, "all logged", |l| {
        // Every label, not a count: a redelivery under load mustn't stand
        // in for one still on its way.
        labels
            .iter()
            .all(|label| l.iter().flatten().any(|x| x == label))
    })
    .await;
    eprintln!(
        "all {} logged {:?} after the first was sent",
        labels.len(),
        sent.elapsed()
    );
    let mut all: Vec<&String> = logged.iter().flatten().collect();
    all.sort();
    let mut expected: Vec<&String> = labels.iter().collect();
    expected.sort();
    assert_eq!(all, expected, "every event once: {logged:?}");
    // Hashed on the way: every logged event carries its label's digest.
    let path = format!("/scenes/by-id/{scene_id}/nodes/by-id/{sink}/events?limit=1000");
    for server in &servers {
        let (_, page) = get(&client, server, &path).await;
        for entry in page["entries"].as_array().into_iter().flatten() {
            let digest = entry["payload"]["digest"].as_str().unwrap_or_default();
            assert_eq!(digest.len(), 64, "a SHA-256 in hex: {entry}");
        }
    }
    // Both shared nodes' replicas counted: every event received once.
    until_status(
        &client,
        &servers[0],
        &scene_id,
        "every replica counted",
        |b| {
            [transform, sink].iter().all(|id| {
                let report = node_report(b, id);
                report["replicas"].as_array().is_some_and(|r| r.len() == 3)
                    && report["counters"]["received"].as_u64() == Some(labels.len() as u64)
            })
        },
    )
    .await;
    for server in &mut servers {
        common::stop_gracefully(server);
    }
}

/// A replica's instance is killed while it holds events it leased: once
/// their leases run out (the queue's visibility timeout), the replicas left
/// take them, so every event is logged; the sink's replicas are placed
/// again on the instances still alive.
#[cfg(unix)]
async fn leased_events_of_a_killed_replica_go_to_others(
    backbone: Backbone,
    broker: Option<Broker>,
) {
    let prefix = flwrs_core::testing::test_name();
    let _dropped = dropped_after(&backbone, &prefix);
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let client = reqwest::Client::new();
    let (mut servers, scene_id, ticker, sink) = cool_sink_scene(
        &backbone,
        broker.as_ref(),
        &prefix,
        &dirs,
        &client,
        json!({"launch": "local", "replicas": {"min": 3}}),
        // The sinks are frozen until an instance is killed: a hub drops a
        // plugin silent for three heartbeats (relaunching it, its events
        // requeued), which a slow run could reach with the default 10 s.
        "heartbeat_interval_ms = 60000\n",
    )
    .await;
    // Each instance's own replica (`here`: a cool scene's status merges the
    // replicas, a node's report standing for the first running one).
    let mut pids = vec![];
    for server in &servers {
        let (_, status) = get(
            &client,
            server,
            &format!("/scenes/by-id/{scene_id}/status?here=true"),
        )
        .await;
        pids.push(
            node_report(&status, &sink)["status"]["pid"]
                .as_u64()
                .unwrap() as u32,
        );
    }
    for pid in &pids {
        common::pause_process(*pid, true);
    }
    let labels: Vec<String> = (0..30).map(|i| format!("x{i}")).collect();
    inject_ticks(
        &client,
        &servers[0],
        &scene_id,
        &ticker,
        labels.iter().map(|l| json!({"label": l})),
    )
    .await;
    // An instance holding leased events, but not the assigner's (the
    // replicas are placed again sooner when the assigner lives on).
    let deadline = Instant::now() + FAILOVER;
    let killed = loop {
        let mut found = None;
        for (i, server) in servers.iter().enumerate() {
            let (_, status) = get(
                &client,
                server,
                &format!("/scenes/by-id/{scene_id}/status?here=true"),
            )
            .await;
            let queue = &node_report(&status, &sink)["queue"];
            if queue["in_flight"].as_u64().is_some_and(|n| n > 0) {
                found = Some(i);
                break;
            }
        }
        if let Some(i) = found {
            break i;
        }
        assert!(Instant::now() < deadline, "no replica leased anything");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    servers[killed].child.kill().unwrap();
    let _ = servers[killed].child.wait();
    // Its plugin goes too, if it outlived the server (a killed server can't
    // stop it); SIGKILL takes a stopped process as well.
    let _ = std::process::Command::new("kill")
        .args(["-9", &pids[killed].to_string()])
        .status();
    let others: Vec<usize> = (0..3).filter(|i| *i != killed).collect();
    for i in &others {
        common::pause_process(pids[*i], false);
    }
    let alive: Vec<&Server> = others.iter().map(|i| &servers[*i]).collect();
    let mut logged: Vec<Vec<String>> = vec![];
    // Kafka takes far longest to hand on what a dead member held (over a
    // minute for the whole test on a fast machine, 40 s on the others).
    let deadline = Instant::now() + 4 * FAILOVER;
    while !labels
        .iter()
        .all(|x| logged.iter().flatten().any(|y| y == x))
    {
        assert!(Instant::now() < deadline, "never all logged: {logged:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        logged = vec![];
        for server in &alive {
            logged.extend(
                logged_labels(&client, std::slice::from_ref(*server), &scene_id, &sink).await,
            );
        }
    }
    assert!(
        logged.iter().flatten().all(|y| labels.contains(y)),
        "{logged:?}"
    );
    // Placed again: the two instances left run a replica each, and nothing
    // runs on the dead one.
    until_status(&client, alive[0], &scene_id, "two replicas", |b| {
        node_report(b, &sink)["replicas"]
            .as_array()
            .is_some_and(|r| r.len() == 2 && r.iter().all(|x| x["status"]["state"] == "RUNNING"))
    })
    .await;
    for i in others {
        common::stop_gracefully(&mut servers[i]);
    }
}

/// A message broker for cool scenes' shared queues (`[director]
/// cool_queue_store`): its store's section, and the clean-up of the streams
/// or topics the test made there (dropped after the servers).
struct Broker {
    section: String,
    _dropped: flwrs_core::testing::Cleanup,
}

/// NATS JetStream at `FLWRS_TEST_NATS`, if set.
fn nats() -> Option<Broker> {
    let store = flwrs_core::nats::test_store()?;
    let prefix = flwrs_core::testing::test_name();
    Some(Broker {
        section: format!(
            "\n[stores.broker]\nbackend = \"nats\"\nurl = \"{}\"\ntls = \"disable\"\nstream_prefix = \"{prefix}\"\n",
            store.url
        ),
        _dropped: flwrs_core::nats::drop_streams_later(&store, &prefix),
    })
}

/// Kafka at `FLWRS_TEST_KAFKA`, if set.
fn kafka() -> Option<Broker> {
    let store = flwrs_core::kafka::test_store()?;
    let prefix = flwrs_core::testing::test_name();
    Some(Broker {
        section: format!(
            "\n[stores.broker]\nbackend = \"kafka\"\nbootstrap = [\"{}\"]\ntls = \"disable\"\ntopic_prefix = \"{prefix}\"\nreplication_factor = 1\n",
            store.bootstrap.join("\", \"")
        ),
        _dropped: flwrs_core::kafka::drop_topics_later(&store, &prefix),
    })
}

/// Runs a cool scene's test on `backbone` (main and cluster databases, and
/// the shared queues unless a broker is named), skipped, saying so, when a
/// test variable isn't set: `broker` is `None` for none, `Some(None)` for
/// one whose variable isn't set.
#[cfg(unix)]
async fn cool_on<F, Fut>(
    backbone: Option<Backbone>,
    var: &str,
    broker: Option<Option<Broker>>,
    test: F,
) where
    F: FnOnce(Backbone, Option<Broker>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(backbone) = backbone else {
        eprintln!("skipped: {var} isn't set");
        return;
    };
    let broker = match broker {
        None => None,
        Some(Some(broker)) => Some(broker),
        Some(None) => {
            eprintln!(
                "skipped: the broker's test variable (FLWRS_TEST_NATS / FLWRS_TEST_KAFKA) isn't set"
            );
            return;
        }
    };
    test(backbone, broker).await;
}

/// A tunnel between two scenes: events injected into `feed` cross it from
/// `sending` to `receiving`, and end in a remote debug sink's log, which
/// stays where it is whichever instance the sink is connected to.
#[cfg(unix)]
struct TunnelPair {
    sending: String,
    feed: String,
    receiving: String,
    source: String,
    log: String,
    _sink: Killed,
}

#[cfg(unix)]
impl TunnelPair {
    /// With `transport`; the scenes' defaults, and the feed's `partition`.
    async fn start(
        spread: &Spread,
        transport: &str,
        [sending, receiving]: [Value; 2],
        partition: Value,
        logs: &std::path::Path,
    ) -> Self {
        let (_, body) = cluster_view(&spread.client, spread.entry()).await;
        let ports: Vec<String> = body["instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                let hub = i["addresses"]["hub"].as_str().unwrap();
                hub.rsplit_once(':').unwrap().1.to_string()
            })
            .collect();
        let token = "e2e-tunnel-pair-0123456789abcdef";
        let (broadcast, feed_id) = (unique_name("pair"), unique_name("feed"));
        let tunnel = |plugin: &str, args: Value| json!({"plugin_id": plugin, "config": {"launch": "local", "launch_args": args}});
        // The feed's schema: a tunnel sink of its own, which gets nothing.
        let typing = spread.scene("typing", json!({})).await;
        let args = json!({"broadcast_id": feed_id, "schema": text_schema()});
        spread
            .node(&typing, tunnel("flwrs.tunnel-sink", args))
            .await;
        let sending = spread.scene("sending", sending).await;
        let mut feed = tunnel("flwrs.tunnel-source", json!({"broadcast_id": feed_id}));
        if !partition.is_null() {
            feed["config"]["partition"] = partition;
        }
        let feed = spread.node(&sending, feed).await;
        let args = json!({"broadcast_id": broadcast, "schema": text_schema(),
            "transport": {"type": transport}});
        let out = spread
            .node(&sending, tunnel("flwrs.tunnel-sink", args))
            .await;
        spread.edge(&sending, &feed, &out).await;
        let receiving = spread.scene("receiving", receiving).await;
        let args = json!({"broadcast_id": broadcast});
        let source = spread
            .node(&receiving, tunnel("flwrs.tunnel-source", args))
            .await;
        let remote_id = unique_name("log");
        let log = spread
            .node(
                &receiving,
                json!({"plugin_id": "debug-sink", "config": {"launch": "remote",
                    "remote_id": remote_id, "token": token}}),
            )
            .await;
        spread.edge(&receiving, &source, &log).await;
        // The receiving end first: what's published before it runs anywhere
        // is nobody's.
        for scene in [&typing, &receiving] {
            spread.enable(scene).await;
        }
        until_status_answers(
            &spread.client,
            spread.entry(),
            &receiving,
            "receiving",
            |b| b["state"] == "RUNNING",
        )
        .await;
        // Only now: a hub refuses a plugin no enabled scene has, for good.
        let program = plugin_program("debug_sink");
        let sink = Killed(
            std::process::Command::new(&program)
                .args(["--id", &remote_id])
                .args(["--host", &vec!["127.0.0.1"; ports.len()].join(",")])
                .args(["--port", &ports.join(",")])
                .arg("--dir")
                .arg(logs.join(transport))
                .env("FLWRS_TOKEN", token)
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap_or_else(|e| panic!("{}: {e}", program.display())),
        );
        spread.enable(&sending).await;
        Self {
            sending,
            feed,
            receiving,
            source,
            log,
            _sink: sink,
        }
    }

    /// Through an instance that lives, tried again while the feed is on its
    /// way to its next instance.
    async fn inject(&self, spread: &Spread, text: &str) {
        let url = format!(
            "{}/scenes/by-id/{}/nodes/by-id/{}/inject",
            spread.entry().base,
            self.sending,
            self.feed
        );
        let deadline = Instant::now() + 2 * FAILOVER;
        loop {
            let body = json!({"payload": {"text": text}});
            let (status, report) = call(&spread.client, Method::POST, &url, Some(body)).await;
            if status == 200 && report["queued"] == json!(1) && report["stored"] == json!(true) {
                break;
            }
            assert!(Instant::now() < deadline, "{text}: {status} {report}");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// Waits until the log has every one of `want`; all it has, in order.
    async fn logged(&self, spread: &Spread, want: &[String]) -> Vec<String> {
        let path = format!(
            "/scenes/by-id/{}/nodes/by-id/{}/events?limit=1000&order=oldest",
            self.receiving, self.log
        );
        let deadline = Instant::now() + 3 * FAILOVER;
        loop {
            let (status, page) = get(&spread.client, spread.entry(), &path).await;
            let texts: Vec<String> = page["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| Some(e["payload"]["text"].as_str()?.to_string()))
                .collect();
            if want.iter().all(|t| texts.contains(t)) {
                return texts;
            }
            if Instant::now() >= deadline {
                let there = scene_status(&spread.client, spread.entry(), &self.receiving).await;
                let here = scene_status(&spread.client, spread.entry(), &self.sending).await;
                panic!("{status}: {texts:?} of {want:?}\n{there:#}\n{here:#}");
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

/// Tunnels between cool scenes: each end runs on one instance at a time,
/// under a lease of its own. Events cross with both transports, while the
/// instance running a receiving end dies (its next holder takes over what
/// was held for it, or reads on from its place in the log), and when the
/// scenes turn hot and cool again (the ends' epochs go on rising, so nobody
/// is fenced out).
#[cfg(unix)]
async fn tunnels_join_cool_scenes(backbone: Backbone, _: Option<Broker>) {
    let mut spread = Spread::start(backbone, 3, "", &["debug_sink"]).await;
    let work = tempfile::tempdir().unwrap();
    let cool = json!({"mode": "cool"});
    let mut pairs = vec![];
    for transport in ["push", "log"] {
        let modes = [cool.clone(), cool.clone()];
        pairs.push(TunnelPair::start(&spread, transport, modes, Value::Null, work.path()).await);
    }
    let push = (pairs[0].sending.clone(), pairs[0].receiving.clone());
    // What a push sink publishes before it knows its sources is nobody's.
    until_subscribed(&spread.client, spread.entry(), &push.0, &push.1).await;

    let mut sent: Vec<String> = vec![];
    let send = async |spread: &Spread, sent: &mut Vec<String>, letter: &str| {
        for i in 0..3 {
            sent.push(format!("{letter}{i}"));
            for pair in &pairs {
                pair.inject(spread, &format!("{letter}{i}")).await;
            }
        }
        for pair in &pairs {
            pair.logged(spread, sent).await;
        }
    };
    send(&spread, &mut sent, "a").await;

    // The instance running the push pair's receiving end dies.
    let (_, page) = get(
        &spread.client,
        spread.entry(),
        "/cluster/placements?limit=200",
    )
    .await;
    let rows = page["placements"].as_array().unwrap();
    let row = rows.iter().find(|p| p["scene_id"] == json!(push.1));
    let row = row.unwrap_or_else(|| panic!("{page:#}"));
    let end = row["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["node_id"] == json!(pairs[0].source))
        .unwrap_or_else(|| panic!("{row:#}"));
    assert_eq!(end["instances"].as_array().unwrap().len(), 1, "{row:#}");
    let index: usize = end["instances"][0]
        .as_str()
        .and_then(|i| i.strip_prefix("node-"))
        .unwrap()
        .parse()
        .unwrap();
    let mut dead = spread.servers.remove(index);
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    send(&spread, &mut sent, "b").await;

    // Hot, then cool again.
    for (mode, letter) in [("hot", "c"), ("cool", "d")] {
        for scene in pairs.iter().flat_map(|p| [&p.receiving, &p.sending]) {
            let url = format!("{}/scenes/by-id/{scene}", spread.entry().base);
            let body = json!({"name": unique_name(mode), "defaults": {"mode": mode}});
            let (status, body) = call(&spread.client, Method::PUT, &url, Some(body)).await;
            assert!(status < 300, "{status} {body}");
        }
        // Placed as the mode has it, and running.
        for scene in pairs.iter().flat_map(|p| [&p.receiving, &p.sending]) {
            until_status_answers(&spread.client, spread.entry(), scene, mode, |b| {
                let mut nodes = b["nodes"].as_array().into_iter().flatten();
                let cool = nodes.any(|n| n["replicas"].as_array().is_some_and(|r| !r.is_empty()));
                b["state"] == "RUNNING" && cool == (mode == "cool")
            })
            .await;
        }
        until_subscribed(&spread.client, spread.entry(), &push.0, &push.1).await;
        send(&spread, &mut sent, letter).await;
    }
}

/// A partitioned scene's tunnel sink runs on every host, each publishing
/// its slots' events, with both transports: everything arrives, each key's
/// events in order, and once a host has died its slots' events go on from
/// the other one (the scenes' queues are durable).
#[cfg(unix)]
async fn partitioned_tunnel_sinks(backbone: Backbone, _: Option<Broker>) {
    let mut spread = Spread::start(backbone, 3, "", &["debug_sink"]).await;
    let work = tempfile::tempdir().unwrap();
    let hosts = json!({"slots": 8, "hosts": {"min": 1, "max": 2}});
    let mut pairs = vec![];
    for transport in ["push", "log"] {
        let modes = [
            json!({"durable": true, "partitioning": hosts}),
            json!({"durable": true}),
        ];
        let key = json!({"template": "{{ text[:2] }}"});
        pairs.push(TunnelPair::start(&spread, transport, modes, key, work.path()).await);
    }
    for pair in &pairs {
        spread
            .until_hosts(&pair.sending, "never on two hosts", |h| h.len() == 2)
            .await;
    }
    // Eight keys, spread over both hosts' slots.
    let send = async |spread: &Spread, sent: &mut Vec<String>, rounds: std::ops::Range<usize>| {
        for i in rounds {
            for key in 0..8 {
                sent.push(format!("k{key}-{i}"));
                for pair in &pairs {
                    pair.inject(spread, &format!("k{key}-{i}")).await;
                }
            }
        }
    };
    let mut sent: Vec<String> = vec![];
    send(&spread, &mut sent, 0..4).await;
    for pair in &pairs {
        let logged = pair.logged(&spread, &sent).await;
        assert_eq!(logged.len(), sent.len(), "once each: {logged:?}");
        for key in 0..8 {
            let prefix = format!("k{key}-");
            let of: Vec<&String> = logged.iter().filter(|t| t.starts_with(&prefix)).collect();
            assert!(of.is_sorted(), "a key's events in order: {of:?}");
        }
        // Both hosts had a part in it (as they report it).
        let deadline = Instant::now() + FAILOVER;
        loop {
            let got = spread.received(&pair.sending).await;
            if got.values().filter(|n| **n > 0).count() == 2 {
                break;
            }
            assert!(Instant::now() < deadline, "{got:?}");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    // A host of the push pair's sending scene dies.
    let on = spread.until_hosts(&pairs[0].sending, "", |_| true).await;
    let index: usize = on[1].0.strip_prefix("node-").unwrap().parse().unwrap();
    let mut dead = spread.servers.remove(index);
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    send(&spread, &mut sent, 4..6).await;
    for pair in &pairs {
        pair.logged(&spread, &sent).await;
    }
}

/// The tables of [`a_sources_place_goes_with_it`]: SQL on the backbone's
/// server, in the run's own schema (database).
#[cfg(unix)]
struct Rows {
    url: String,
    postgres: bool,
    /// The schema (database).
    name: String,
}

#[cfg(unix)]
impl Rows {
    async fn run(&self, sql: &str) {
        if self.postgres {
            self.postgres().await.batch_execute(sql).await.unwrap();
        } else {
            use flwrs_core::mysql::mysql_async::prelude::Queryable;
            for statement in sql.split(';').filter(|s| !s.trim().is_empty()) {
                self.mysql().await.query_drop(statement).await.unwrap();
            }
        }
    }

    /// The two integers of each row.
    async fn pairs(&self, sql: &str) -> Vec<(i64, i64)> {
        if self.postgres {
            let rows = self.postgres().await.query(sql, &[]).await.unwrap();
            rows.iter().map(|r| (r.get(0), r.get(1))).collect()
        } else {
            use flwrs_core::mysql::mysql_async::prelude::Queryable;
            self.mysql().await.query(sql).await.unwrap()
        }
    }

    async fn postgres(&self) -> flwrs_core::postgres::tokio_postgres::Client {
        use flwrs_core::postgres::tokio_postgres;
        let (client, connection) = tokio_postgres::connect(&self.url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        client
    }

    async fn mysql(&self) -> flwrs_core::mysql::mysql_async::Conn {
        let opts = flwrs_core::mysql::mysql_async::Opts::from_url(&self.url).unwrap();
        flwrs_core::mysql::mysql_async::Conn::new(opts)
            .await
            .unwrap()
    }
}

/// A source that keeps how far it has read on the server (a change stream
/// on MySQL / MariaDB, a query with a cursor on Postgres) runs on one
/// instance at a time, in a cool scene that asks for two replicas and in a
/// partitioned one. A kv node after it counts per group, its keys on the
/// server too, split by the group. After the source's instance has died, and
/// another was stopped, every row was read once and each count went on.
#[cfg(unix)]
async fn a_sources_place_goes_with_it(backbone: Backbone, _: Option<Broker>) {
    let postgres = backbone.backend == "postgres";
    let url = backbone.url.clone();
    let source_plugin = if postgres { "sql_source" } else { "sql_cdc" };
    let mut spread = Spread::start(backbone, 3, "", &[source_plugin, "kv", "sql_sink"]).await;
    let rows = Rows {
        url: url.clone(),
        postgres,
        name: format!("{}_rows", spread.prefix),
    };
    let db = rows.name.clone();
    rows.run(&format!(
        "CREATE SCHEMA {db}; CREATE TABLE {db}.t (id bigint PRIMARY KEY, grp bigint NOT NULL); \
         CREATE TABLE {db}.cool_out (grp bigint NOT NULL, n bigint NOT NULL); \
         CREATE TABLE {db}.hot_out (grp bigint NOT NULL, n bigint NOT NULL)"
    ))
    .await;
    let connection = if postgres {
        json!({"type": "postgres", "url": url, "tls": "disable"})
    } else {
        json!({"type": "mysql", "url": format!("{url}/{db}"), "tls": "disable"})
    };
    let (field, source_args) = if postgres {
        let args = json!({"connection": connection,
            "query": format!("SELECT id, grp FROM {db}.t WHERE id > :@cursor ORDER BY id"),
            "trigger": "interval", "interval": "300ms",
            "emit": "new", "cursor": "id", "cursor_start": 0,
            "state": {"backend": "server"}});
        ("grp".to_string(), args)
    } else {
        let args = json!({"connection": connection, "tables": ["t"],
            "operations": ["insert"], "state": {"backend": "server"}});
        (format!("new.{db}.t.grp"), args)
    };
    let mut scenes = vec![];
    for (name, defaults) in [
        ("cool", json!({"mode": "cool", "replicas": {"min": 2}})),
        (
            "hot",
            json!({"durable": true,
                "partitioning": {"slots": 8, "hosts": {"min": 1, "max": 2}}}),
        ),
    ] {
        let scene = spread.scene(name, defaults).await;
        let mut config = json!({"launch": "local", "launch_args": source_args,
            "partition": {"key": [field]}});
        if name == "hot" && postgres {
            config["partition"]["run"] = json!("one_host");
        }
        let plugin = source_plugin.replace('_', "-");
        let source = spread
            .node(&scene, json!({"plugin_id": plugin, "config": config}))
            .await;
        let schema = json!({"fields": [{"key": "grp", "type": "I64"}]});
        let mut config = json!({"launch": "local", "launch_args": {
            "backend": {"type": "server"}, "in_schema": schema,
            "steps": [{"op": "incr", "key": "count:{grp}", "output": "n"}]}});
        if name == "cool" {
            config["delivery"] = json!({"type": "keyed", "partitions": 8, "key": ["grp"]});
        }
        let kv = spread
            .node(&scene, json!({"plugin_id": "kv", "config": config}))
            .await;
        let sink = spread
            .node(
                &scene,
                json!({"plugin_id": "sql-sink", "config": {"launch": "local", "launch_args": {
                    "connection": connection, "op": "insert",
                    "table": if postgres { format!("{db}.{name}_out") } else { format!("{name}_out") },
                    "in_schema": {"fields": [{"key": "grp", "type": "I64"},
                        {"key": "n", "type": "I64"}]}}}}),
            )
            .await;
        let (status, edge) = call(
            &spread.client,
            Method::POST,
            &format!("{}/scenes/by-id/{scene}/edges", spread.entry().base),
            Some(json!({"source_node_id": source, "target_node_id": kv,
                "mapping": {"mode": "replace", "rules": [{"target": "grp", "source": field}]}})),
        )
        .await;
        assert!(status < 300, "{status} {edge}");
        spread.edge(&scene, &kv, &sink).await;
        spread.enable(&scene).await;
        until_status_answers(&spread.client, spread.entry(), &scene, name, |b| {
            b["state"] == "RUNNING"
                && [&source, &kv, &sink]
                    .iter()
                    .all(|id| node_report(b, id)["status"]["state"] == "RUNNING")
        })
        .await;
        scenes.push((name, scene, source));
    }
    // A change stream starts at the log's end: it has to have got there.
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Three rows for each of four groups a round; the counts so far.
    let insert = async |round: i64| {
        let values: Vec<String> = (0..12)
            .map(|i| format!("({}, {})", round * 12 + i + 1, i % 4))
            .collect();
        rows.run(&format!("INSERT INTO {db}.t VALUES {}", values.join(", ")))
            .await;
    };
    let counted = async |spread: &Spread, rounds: i64| {
        let expected: Vec<(i64, i64)> = (0..4)
            .flat_map(|g| (1..=rounds * 3).map(move |n| (g, n)))
            .collect();
        for name in ["cool", "hot"] {
            let deadline = Instant::now() + 3 * FAILOVER;
            loop {
                let sql = format!("SELECT grp, n FROM {db}.{name}_out ORDER BY grp, n");
                let got = rows.pairs(&sql).await;
                if got == expected {
                    break;
                }
                if Instant::now() >= deadline {
                    let scene = &scenes.iter().find(|s| s.0 == name).unwrap().1;
                    let status = scene_status(&spread.client, spread.entry(), scene).await;
                    panic!("{name}, round {rounds}: {got:?}\n{status:#}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        // Places are written at most once a second; then nothing comes twice.
        tokio::time::sleep(Duration::from_millis(2500)).await;
    };
    insert(0).await;
    counted(&spread, 1).await;

    // One instance runs the cool scene's source, though it asks for two.
    let (_, cool, source) = &scenes[0];
    let (_, page) = get(
        &spread.client,
        spread.entry(),
        "/cluster/placements?limit=200",
    )
    .await;
    let row = page["placements"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["scene_id"] == json!(cool))
        .unwrap_or_else(|| panic!("{page:#}"));
    let on: Vec<(bool, Vec<&str>)> = row["replicas"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let instances = r["instances"].as_array().into_iter().flatten();
            (
                r["node_id"] == json!(source),
                instances.filter_map(Value::as_str).collect(),
            )
        })
        .collect();
    for (is_source, instances) in &on {
        assert_eq!(instances.len(), if *is_source { 1 } else { 2 }, "{row:#}");
    }
    let index: usize = on.iter().find(|(source, _)| *source).unwrap().1[0]
        .strip_prefix("node-")
        .unwrap()
        .parse()
        .unwrap();
    let mut dead = spread.servers.remove(index);
    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    insert(1).await;
    counted(&spread, 2).await;

    // The instance reading for the partitioned scene stops (a handover).
    let hosts = spread
        .until_hosts(&scenes[1].1, "", |h| !h.is_empty())
        .await;
    let reading = host_of_slot(&hosts, 0).unwrap();
    let names: Vec<String> = (0..3)
        .filter(|i| *i != index)
        .map(|i| format!("node-{i}"))
        .collect();
    let at = names.iter().position(|n| *n == reading).unwrap();
    let mut stopped = spread.servers.remove(at);
    common::stop_gracefully(&mut stopped);
    insert(2).await;
    counted(&spread, 3).await;
}

/// A cool scene's test on each database backbone: Postgres, MySQL, MariaDB.
macro_rules! cool_on_databases {
    ($test:ident: $postgres:ident, $mysql:ident, $mariadb:ident) => {
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread")]
        async fn $postgres() {
            let _turn = common::turn().await;
            cool_on(postgres(), "FLWRS_TEST_POSTGRES", None, $test).await;
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread")]
        async fn $mysql() {
            let _turn = common::turn().await;
            cool_on(mysql("FLWRS_TEST_MYSQL"), "FLWRS_TEST_MYSQL", None, $test).await;
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread")]
        async fn $mariadb() {
            let _turn = common::turn().await;
            cool_on(
                mysql("FLWRS_TEST_MARIADB"),
                "FLWRS_TEST_MARIADB",
                None,
                $test,
            )
            .await;
        }
    };
}

/// A cool scene's test with its shared queues on each broker (NATS
/// JetStream, Kafka), the rest on Postgres.
macro_rules! cool_on_brokers {
    ($test:ident: $nats:ident, $kafka:ident) => {
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread")]
        async fn $nats() {
            let _turn = common::turn().await;
            cool_on(postgres(), "FLWRS_TEST_POSTGRES", Some(nats()), $test).await;
        }

        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread")]
        async fn $kafka() {
            let _turn = common::turn().await;
            cool_on(postgres(), "FLWRS_TEST_POSTGRES", Some(kafka()), $test).await;
        }
    };
}

cool_on_databases!(partitioned_tunnel_sinks:
    partitioned_tunnel_sinks_on_postgres,
    partitioned_tunnel_sinks_on_mysql,
    partitioned_tunnel_sinks_on_mariadb);
cool_on_databases!(a_sources_place_goes_with_it:
    a_sources_place_goes_with_it_on_postgres,
    a_sources_place_goes_with_it_on_mysql,
    a_sources_place_goes_with_it_on_mariadb);
cool_on_databases!(tunnels_join_cool_scenes:
    tunnels_join_cool_scenes_on_postgres,
    tunnels_join_cool_scenes_on_mysql,
    tunnels_join_cool_scenes_on_mariadb);
cool_on_databases!(cool_nodes_run_as_replicas:
    cool_nodes_run_as_replicas_on_postgres,
    cool_nodes_run_as_replicas_on_mysql,
    cool_nodes_run_as_replicas_on_mariadb);
cool_on_databases!(cool_pipelines_run_on_every_instance:
    cool_pipelines_run_on_every_instance_on_postgres,
    cool_pipelines_run_on_every_instance_on_mysql,
    cool_pipelines_run_on_every_instance_on_mariadb);
cool_on_databases!(keyed_nodes_split_by_key:
    keyed_nodes_split_by_key_on_postgres,
    keyed_nodes_split_by_key_on_mysql,
    keyed_nodes_split_by_key_on_mariadb);
cool_on_databases!(keyed_state_is_kept_per_partition:
    keyed_state_is_kept_per_partition_on_postgres,
    keyed_state_is_kept_per_partition_on_mysql,
    keyed_state_is_kept_per_partition_on_mariadb);
cool_on_databases!(broadcast_nodes_get_everything:
    broadcast_nodes_get_everything_on_postgres,
    broadcast_nodes_get_everything_on_mysql,
    broadcast_nodes_get_everything_on_mariadb);
cool_on_databases!(replicas_follow_the_backlog:
    replicas_follow_the_backlog_on_postgres,
    replicas_follow_the_backlog_on_mysql,
    replicas_follow_the_backlog_on_mariadb);
cool_on_databases!(leased_events_of_a_stalled_replica_go_to_others:
    leased_events_of_a_stalled_replica_go_to_others_on_postgres,
    leased_events_of_a_stalled_replica_go_to_others_on_mysql,
    leased_events_of_a_stalled_replica_go_to_others_on_mariadb);
cool_on_databases!(leased_events_of_a_killed_replica_go_to_others:
    leased_events_of_a_killed_replica_go_to_others_on_postgres,
    leased_events_of_a_killed_replica_go_to_others_on_mysql,
    leased_events_of_a_killed_replica_go_to_others_on_mariadb);

cool_on_brokers!(cool_pipelines_run_on_every_instance:
    cool_pipelines_run_on_every_instance_on_nats,
    cool_pipelines_run_on_every_instance_on_kafka);
cool_on_brokers!(keyed_nodes_split_by_key:
    keyed_nodes_split_by_key_on_nats,
    keyed_nodes_split_by_key_on_kafka);
cool_on_brokers!(broadcast_nodes_get_everything:
    broadcast_nodes_get_everything_on_nats,
    broadcast_nodes_get_everything_on_kafka);
cool_on_brokers!(leased_events_of_a_killed_replica_go_to_others:
    leased_events_of_a_killed_replica_go_to_others_on_nats,
    leased_events_of_a_killed_replica_go_to_others_on_kafka);
