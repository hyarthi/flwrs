//! `suite deploy` and `suite run`: the kit onto the target, then each
//! scenario on a fresh server, phase by phase.

use super::build::git_facts;
use super::loadgen::{Loadgen, Mark};
use super::machine::{Sampler, Shell, host_platform, quote, wall_s};
use super::results::{resources, write_summary};
use super::scenario::{Scenario, load_all, pick, subst};
use super::server::{self, Server, State};
use super::{Suite, log};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn now(fmt: &str) -> String {
    jiff::Zoned::now().strftime(fmt).to_string()
}

fn zips(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut z: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("{}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "zip"))
        .collect();
    z.sort();
    Ok(z)
}

pub async fn deploy(suite: &Suite, shell: Shell) -> Result<()> {
    let m = shell.machine.clone();
    let kit = suite.builds().join(&m.platform);
    let build_json = kit.join("build.json");
    if !kit.join("bin/flwrs-app").exists() {
        bail!(
            "no kit in {}: trellis suite build --target {} (or put bin/flwrs-app and packages/ there)",
            kit.display(),
            m.name
        );
    }
    std::fs::create_dir_all(suite.state())?;
    let path = suite.state().join(format!("{}.json", m.name));
    let mut state: State = match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => State {
            secret: server::new_secret(24),
            admin: server::new_secret(16),
            build: Value::Null,
            facts: Value::Null,
            sizes: Value::Null,
            deploy_start_s: 0.0,
        },
    };
    // A kit put together by hand has no build facts: what's known.
    state.build = match std::fs::read(&build_json) {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => json!({"platform": m.platform, "flwrs": {"describe": "kit"}}),
    };
    let mut server = Server::new(shell.clone(), &state);
    server.stop_all().await;
    shell
        .run(&format!(
            "mkdir -p {d} && rm -rf {d}/.data {d}/packages",
            d = shell.dir()
        ))
        .await?;
    log(&format!(
        "copying the server, packages and sampler to {}:{}",
        m.name, m.dir
    ));
    shell.push(&[kit.join("bin/flwrs-app")], "bin").await?;
    let packages = zips(&kit.join("packages"))?;
    shell.push(&packages, "packages").await?;
    let tmp = suite.state().join(format!("{}.remote", m.name));
    std::fs::create_dir_all(&tmp)?;
    std::fs::write(tmp.join("sample.py"), super::machine::SAMPLER)?;
    std::fs::write(
        tmp.join("config.toml"),
        server::config(&state.secret, &state.admin),
    )?;
    shell.push(&[tmp.join("sample.py")], "remote").await?;
    shell.push(&[tmp.join("config.toml")], "").await?;
    let started = server.start().await?;
    for p in &packages {
        let t0 = Instant::now();
        let name = p.file_name().unwrap().to_string_lossy();
        server.install(&name).await?;
        log(&format!(
            "  installed {name} ({:.1} s)",
            t0.elapsed().as_secs_f64()
        ));
    }
    state.facts = shell.facts().await?;
    let sizes: Map<String, Value> = packages
        .iter()
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                json!(p.metadata().map(|m| m.len()).unwrap_or(0)),
            )
        })
        .collect();
    state.sizes = json!({
        "server_bytes": kit.join("bin/flwrs-app").metadata()?.len(),
        "packages": sizes,
    });
    state.deploy_start_s = started;
    server.stop().await;
    std::fs::write(&path, serde_json::to_string_pretty(&state)? + "\n")?;
    log(&format!(
        "deployed to {}; server start {started:.2} s",
        m.name
    ));
    Ok(())
}

pub struct RunOptions {
    pub scenarios: Vec<String>,
    pub resume: Option<PathBuf>,
    /// `NAME=VALUE`s scenarios ask for (`${var.NAME}`).
    pub vars: BTreeMap<String, String>,
    pub quick: bool,
    /// Overrides the target's `cpu_governor`.
    pub cpu_governor: Option<String>,
}

pub async fn run(suite: &Suite, shell: Shell, o: RunOptions) -> Result<()> {
    if cfg!(debug_assertions) {
        bail!(
            "trellis is a debug build: the load generator would be the bottleneck. \
             Run a release build (cargo trellis-release suite …, or cargo run --release -p flwrs-trellis -- suite …)"
        );
    }
    let m = shell.machine.clone();
    let state: State = serde_json::from_slice(
        &std::fs::read(suite.state().join(format!("{}.json", m.name))).with_context(|| {
            format!(
                "{} isn't deployed: trellis suite deploy --target {}",
                m.name, m.name
            )
        })?,
    )?;
    let all = load_all(&suite.scenarios())?;
    let mut chosen = pick(&all, &o.scenarios)?;
    let missing: Vec<String> = chosen
        .iter()
        .flat_map(|s| s.needed_vars())
        .filter(|v| !o.vars.contains_key(v))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if !missing.is_empty() {
        let skip: Vec<String> = chosen
            .iter()
            .filter(|s| s.needed_vars().iter().any(|v| missing.contains(v)))
            .map(|s| s.id.clone())
            .collect();
        log(&format!("no --var for {missing:?}: skipping {skip:?}"));
        chosen.retain(|s| !skip.contains(&s.id));
    }
    let outdir = match (&o.resume, o.quick) {
        (Some(r), _) => r.clone(),
        (None, true) => suite
            .state()
            .join("quick")
            .join(&m.name)
            .join(now("%Y%m%d-%H%M%S")),
        (None, false) => suite.results().join(&m.name).join(format!(
            "{}-{}",
            now("%Y%m%d-%H%M%S"),
            state.build["flwrs"]["describe"]
                .as_str()
                .unwrap_or("unknown")
        )),
    };
    std::fs::create_dir_all(outdir.join("scenarios"))?;
    let mut server = Server::new(shell.clone(), &state);
    server.stop_all().await;

    // The CPU governor the run needs: set for it if we may, put back after.
    let want = o.cpu_governor.clone().or(m.cpu_governor.clone());
    let mut restore = None;
    if let Some(want) = &want {
        let have = shell.governors().await;
        if have.is_empty() {
            bail!(
                "{} has no CPU governor to set (cpu_governor = {want:?})",
                m.name
            );
        }
        if have.iter().any(|g| g != want) {
            if let Err(e) = shell.set_governor(want).await {
                bail!(
                    "{}'s CPU governor is {}, not {want}, and sudo needs a password there ({e}). \
                     Set it, e.g. ssh -t <target> 'echo {want} | sudo tee \
                     /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor', and run again",
                    m.name,
                    have.join(" ")
                );
            }
            log(&format!("CPU governor {} → {want} for the run", have[0]));
            restore = Some(have[0].clone());
        }
    }

    let outcome = run_all(suite, &shell, &state, &mut server, &outdir, chosen, &o).await;
    if let Some(g) = restore
        && let Err(e) = shell.set_governor(&g).await
    {
        log(&format!("couldn't put the CPU governor back to {g}: {e:#}"));
    }
    outcome
}

async fn run_all(
    suite: &Suite,
    shell: &Shell,
    state: &State,
    server: &mut Server,
    outdir: &Path,
    chosen: Vec<Scenario>,
    o: &RunOptions,
) -> Result<()> {
    let m = &shell.machine;
    let offset = shell.clock_offset().await?;
    let (mut suite_facts, _) = git_facts(&suite.dir, Some(&suite.scenarios()), None);
    suite_facts["trellis"] = env!("CARGO_PKG_VERSION").into();
    let run_info = json!({
        "target": m.name,
        "description": m.description,
        "machine": shell.facts().await?,
        "build": state.build,
        "sizes": state.sizes,
        "suite": suite_facts,
        "loadgen_machine": {"platform": host_platform()},
        "clock_offset_ns": offset,
        "started": now("%Y-%m-%dT%H:%M:%S%z"),
        "server_config": server::config("(secret)", "(secret)"),
    });
    if !outdir.join("run.json").exists() {
        std::fs::write(
            outdir.join("run.json"),
            serde_json::to_string_pretty(&run_info)? + "\n",
        )?;
        let diff = suite.builds().join(&m.platform).join("flwrs.diff");
        if diff.exists() {
            std::fs::copy(&diff, outdir.join("flwrs.diff"))?;
        }
    }
    log(&format!(
        "run → {} ({} scenarios; clock offset {:.2} ms)",
        outdir.display(),
        chosen.len(),
        offset as f64 / 1e6
    ));
    let mut failures = Vec::new();
    for s in &chosen {
        let dest = outdir.join("scenarios").join(format!("{}.json", s.id));
        if dest.exists() {
            log(&format!("  {}: done already", s.id));
            continue;
        }
        log(&format!("  {} (v{}): {}", s.id, s.version, s.title));
        let t0 = Instant::now();
        match run_scenario(suite, s, shell, server, offset, o).await {
            Ok(mut res) => {
                res["seconds"] = t0.elapsed().as_secs().into();
                std::fs::write(&dest, serde_json::to_string_pretty(&res)? + "\n")?;
            }
            Err(e) => {
                log(&format!("    FAILED: {e:#}"));
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(outdir.join("failures.log"))?;
                writeln!(f, "{}: {e:#}", s.id)?;
                failures.push(s.id.clone());
                server.stop().await;
                server.stop_all().await;
            }
        }
        write_summary(outdir)?;
    }
    log(&format!(
        "done: {}{}",
        outdir.join("summary.csv").display(),
        if failures.is_empty() {
            String::new()
        } else {
            format!("; {} failed: {failures:?}", failures.len())
        }
    ));
    Ok(())
}

/// Downloads the models a scenario's nodes upload (pinned in the family's
/// `models.txt`: file, sha256, url, tab-separated), once; name → sha256.
async fn fetch_models(suite: &Suite, s: &Scenario) -> Result<Map<String, Value>> {
    let wanted: std::collections::BTreeSet<&String> =
        s.nodes.values().flat_map(|n| &n.uploads).collect();
    let mut out = Map::new();
    if wanted.is_empty() {
        return Ok(out);
    }
    let pins_text = std::fs::read_to_string(s.folder().join("models.txt"))
        .with_context(|| format!("{}: models.txt", s.id))?;
    let pins: BTreeMap<&str, (&str, &str)> = pins_text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((f.next()?, (f.next()?, f.next()?)))
        })
        .collect();
    let dir = suite.models();
    std::fs::create_dir_all(&dir)?;
    for name in wanted {
        let (sha, url) = pins
            .get(name.as_str())
            .with_context(|| format!("{name} isn't pinned in {}'s models.txt", s.id))?;
        let path = dir.join(name);
        let ok = std::fs::read(&path).is_ok_and(|b| sha256::digest(&b[..]) == *sha);
        if !ok {
            log(&format!("    downloading {name}"));
            let bytes = reqwest::get(*url)
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            let got = sha256::digest(&bytes[..]);
            if got != *sha {
                bail!("{name}: sha256 {got}, expected {sha}");
            }
            std::fs::write(&path, &bytes)?;
        }
        out.insert(name.clone(), (*sha).into());
    }
    Ok(out)
}

/// Copies a scenario's `[files]` to the target once (by content): their
/// paths there as `file.NAME`, and what they were.
async fn push_files(
    s: &Scenario,
    shell: &Shell,
    vars: &BTreeMap<String, String>,
) -> Result<(Map<String, Value>, Map<String, Value>)> {
    let (mut paths, mut facts) = (Map::new(), Map::new());
    let cli: Map<String, Value> = vars
        .iter()
        .map(|(k, v)| (format!("var.{k}"), Value::String(v.clone())))
        .collect();
    for (key, local) in &s.files {
        let local = subst(&Value::String(local.clone()), &cli)?;
        let local = local.as_str().unwrap_or_default();
        let path = PathBuf::from(match (local.strip_prefix("~/"), std::env::var("HOME")) {
            (Some(r), Ok(h)) => format!("{h}/{r}"),
            _ => local.to_string(),
        });
        let bytes = std::fs::read(&path)
            .with_context(|| format!("[files] {key}: {} (pass --var for it)", path.display()))?;
        let sha = sha256::digest(&bytes[..]);
        let ext = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let name = format!("{}{ext}", &sha[..16]);
        let home = shell.run(&format!("cd {} && pwd", shell.dir())).await?;
        let there = shell
            .try_run(&format!("test -f {}/files/{name} && echo yes", shell.dir()))
            .await;
        let file_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if there.trim() != "yes" {
            log(&format!("    copying {file_name} to the target"));
            shell.push(std::slice::from_ref(&path), "files").await?;
            shell
                .run(&format!(
                    "cd {}/files && mv {} {name}",
                    shell.dir(),
                    quote(&file_name)
                ))
                .await?;
        }
        facts.insert(
            key.clone(),
            json!({"name": file_name, "sha256": sha, "bytes": bytes.len()}),
        );
        paths.insert(
            format!("file.{key}"),
            format!("{}/files/{name}", home.trim()).into(),
        );
    }
    Ok((paths, facts))
}

async fn node_counters(server: &Server, scenes: &[String]) -> Result<Value> {
    let mut out = Map::new();
    for sid in scenes {
        let st = server
            .api("GET", &format!("/scenes/by-id/{sid}/status"), None)
            .await?;
        for n in st["nodes"].as_array().cloned().unwrap_or_default() {
            let id = n
                .get("node_id")
                .or(n.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string();
            out.insert(
                id,
                json!({"counters": n.get("counters").cloned().unwrap_or(json!({})),
                       "queue": n.get("queue").cloned().unwrap_or(json!({}))}),
            );
        }
    }
    Ok(Value::Object(out))
}

/// Creates replica `r`'s scene through the REST API and enables it: its id
/// and node ids by name.
async fn build_scene(
    suite: &Suite,
    server: &Server,
    s: &Scenario,
    vars: &Map<String, Value>,
    r: u32,
) -> Result<(String, Map<String, Value>)> {
    let sc = server
        .api(
            "POST",
            "/scenes",
            Some(json!({"name": format!("bench {} r{r}", s.id)})),
        )
        .await?;
    let sid = sc["id"]
        .as_str()
        .context("a scene without an id")?
        .to_string();
    if let Some(h) = s.scene.max_hops {
        server
            .api(
                "PUT",
                &format!("/scenes/by-id/{sid}"),
                Some(json!({"name": sc["name"], "max_hops": h})),
            )
            .await?;
    }
    let mut ids = Map::new();
    for (name, node) in &s.nodes {
        let mut config =
            json!({"launch": "local", "launch_args": subst(&s.node_args(node)?, vars)?});
        if let Some(rt) = &node.runtime {
            config["runtime"] = subst(rt, vars)?;
        }
        let n = server
            .api(
                "POST",
                &format!("/scenes/by-id/{sid}/nodes"),
                Some(json!({"name": name, "plugin_id": node.plugin, "config": config})),
            )
            .await?;
        let nid = n["id"]
            .as_str()
            .context("a node without an id")?
            .to_string();
        for upload in &node.uploads {
            let bytes = std::fs::read(suite.models().join(upload))?;
            server
                .request(
                    "PUT",
                    &format!("/scenes/by-id/{sid}/nodes/by-id/{nid}/uploads/{upload}"),
                    None,
                    Some(bytes),
                    Duration::from_secs(600),
                )
                .await?;
        }
        ids.insert(name.clone(), nid.into());
    }
    for e in &s.edges {
        for to in e.to.list() {
            let mut body = json!({"source_node_id": ids[&e.from], "target_node_id": ids[&to]});
            if let Some(mapping) = &e.mapping {
                body["mapping"] = subst(mapping, vars)?;
            }
            server
                .api("POST", &format!("/scenes/by-id/{sid}/edges"), Some(body))
                .await?;
        }
    }
    server
        .api("POST", &format!("/scenes/by-id/{sid}/enable"), None)
        .await?;
    Ok((sid, ids))
}

async fn wait_running(server: &Server, scenes: &[String]) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let mut states = Vec::new();
        for sid in scenes {
            let st = server
                .api("GET", &format!("/scenes/by-id/{sid}/status"), None)
                .await?;
            if st["state"] == "FAILED" {
                let text = st.to_string();
                bail!("scene {sid} failed: {}", &text[..text.len().min(2000)]);
            }
            for n in st["nodes"].as_array().cloned().unwrap_or_default() {
                states.push(n["status"]["state"].as_str().unwrap_or("?").to_string());
            }
        }
        if !states.is_empty() && states.iter().all(|s| s == "RUNNING") {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("not every node is running after 180 s: {states:?}");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn run_scenario(
    suite: &Suite,
    s: &Scenario,
    shell: &Shell,
    server: &mut Server,
    offset_ns: i64,
    o: &RunOptions,
) -> Result<Value> {
    let m = &shell.machine;
    let mut result = json!({
        "id": s.id, "version": s.version, "hash": s.hash, "title": s.title,
        "scenario": s.text, "phases": [],
    });
    result["models"] = fetch_models(suite, s).await?.into();
    let (files, file_facts) = push_files(s, shell, &o.vars).await?;
    result["files"] = file_facts.into();
    let spec = s.loadgen_spec(&m.address, &m.loadgen_address, &files, offset_ns)?;
    // What the load generator was set up with (placeholders filled in).
    result["loadgen"] = serde_json::to_value(&spec)?;
    let start_s = server.start().await?;
    let leftovers = server.api("GET", "/scenes?limit=1000", None).await?;
    for sc in leftovers["scenes"].as_array().cloned().unwrap_or_default() {
        // Left by a run that broke off.
        let id = sc["id"].as_str().unwrap_or_default();
        server
            .api("POST", &format!("/scenes/by-id/{id}/disable"), None)
            .await?;
        server
            .api("DELETE", &format!("/scenes/by-id/{id}"), None)
            .await?;
    }
    let sampler = Sampler::start(shell)?;
    let lg = tokio::task::spawn_blocking(move || Loadgen::start(spec)).await?;
    let outcome = async {
        let mut lg = lg?;
        let offset_s = offset_ns as f64 / 1e9;
        let mut scenes = Vec::new();
        let t0 = Instant::now();
        let mut built = Vec::new();
        for r in 0..s.replicas() {
            let mut vars = s.replica_vars(&m.address, &m.loadgen_address, r, &files);
            for (k, v) in &lg.ports {
                vars.insert(format!("recv.{k}"), (*v).into());
            }
            let (sid, ids) = build_scene(suite, server, s, &vars, r).await?;
            built.push(json!({"replica": r, "scene_id": sid, "nodes": ids}));
            scenes.push(sid);
        }
        result["scenes"] = built.into();
        wait_running(server, &scenes).await?;
        result["setup_s"] = t0.elapsed().as_secs_f64().into();
        result["server_start_s"] = start_s.into();
        tokio::time::timeout(Duration::from_secs(60), lg.connect())
            .await
            .context("the load generator didn't connect within 60 s")??;
        let mut best: Option<f64> = None;
        let mut phases = Vec::new();
        for ph in s.phases(o.quick) {
            let rate = match ph.load {
                super::loadgen::spec::Load::Open { rate } => Some(rate),
                _ => None,
            };
            if let (Some(rate), Some(b)) = (rate, best)
                && rate > 1.5 * b
            {
                phases.push(json!({"name": ph.name, "skipped": format!("over 1.5 × the {b:.0}/s reached")}));
                log(&format!("    {}: skipped (over 1.5 × {b:.0}/s)", ph.name));
                continue;
            }
            let idle = matches!(ph.load, super::loadgen::spec::Load::Idle);
            if !idle && !lg.sends() {
                continue;
            }
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let timeout = Duration::from_secs_f64(ph.warmup_s + ph.duration_s + ph.drain_s + 60.0);
            let phase_json = serde_json::to_value(&ph)?;
            let model = phase_json["model"].as_str().unwrap_or("").to_string();
            let run = tokio::time::timeout(timeout, lg.phase(ph.clone(), tx));
            tokio::pin!(run);
            let mut marks: BTreeMap<&str, (f64, Value)> = BTreeMap::new();
            let res = loop {
                tokio::select! {
                    Some(mark) = rx.recv() => {
                        let t = wall_s();
                        let nodes = node_counters(server, &scenes).await
                            .unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
                        marks.insert(if mark == Mark::MeasureStart { "start" } else { "end" }, (t, nodes));
                    }
                    r = &mut run => break r.context("the phase didn't end in time")??,
                }
            };
            while let Ok(mark) = rx.try_recv() {
                let nodes = node_counters(server, &scenes).await.unwrap_or(Value::Null);
                marks.insert(if mark == Mark::MeasureStart { "start" } else { "end" }, (wall_s(), nodes));
            }
            tokio::time::sleep(Duration::from_millis(1200)).await; // the sampler's next line, past the window
            let mut res = serde_json::to_value(&res)?;
            let (start, end) = (
                marks.get("start").map(|m| m.0).unwrap_or(0.0),
                marks.get("end").map(|m| m.0).unwrap_or(0.0),
            );
            let samples = sampler.samples.lock().clone();
            res["resources"] = resources(&samples, start, end, offset_s);
            res["nodes_start"] = marks.get("start").map(|m| m.1.clone()).unwrap_or(Value::Null);
            res["nodes_end"] = marks.get("end").map(|m| m.1.clone()).unwrap_or(Value::Null);
            res["phase"] = phase_json;
            let r = &res["resources"];
            let lat = &res["latency_ms"];
            let num = |v: &Value| v.as_f64().unwrap_or(f64::NAN);
            log(&format!(
                "    {:>12}: {:9.1}/s  p50 {:8.2} ms  p99 {:8.2} ms  lost {}  failed {}  refused {}  server {:5.1}%  plugins {:5.1}%  {}",
                res["name"].as_str().unwrap_or(""),
                num(&res["throughput"]),
                num(&lat["p50"]),
                num(&lat["p99"]),
                res["lost"], res["failed"], res["refused"],
                r["server_cpu_pct"].as_f64().unwrap_or(0.0),
                r["plugins_cpu_pct"].as_f64().unwrap_or(0.0),
                r["machine"]["temp_max_c"].as_f64().map(|t| format!("{t}°C")).unwrap_or_default(),
            ));
            let sent = res["sent"].as_u64().unwrap_or(0);
            let tp = num(&res["throughput"]);
            if model == "closed" {
                best = Some(if sent > 0 { tp } else { 0.0 });
            } else if let Some(rate) = rate {
                let bad = res["lost"].as_u64().unwrap_or(0)
                    + res["failed"].as_u64().unwrap_or(0)
                    + res["refused"].as_u64().unwrap_or(0);
                if bad as f64 > 0.01 * sent.max(1) as f64 || tp < 0.9 * rate {
                    best = Some(best.unwrap_or(rate).min(rate / 1.5)); // no higher rates
                }
            }
            phases.push(res);
        }
        result["phases"] = phases.into();
        result["logs"] = shell
            .try_run(&format!("tail -c 20000 {}/server.log", shell.dir()))
            .await
            .into();
        for sid in &scenes {
            server
                .request("POST", &format!("/scenes/by-id/{sid}/disable"), None, None, Duration::from_secs(120))
                .await?;
            server.api("DELETE", &format!("/scenes/by-id/{sid}"), None).await?;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    sampler.stop().await;
    server.stop().await;
    outcome?;
    Ok(result)
}
