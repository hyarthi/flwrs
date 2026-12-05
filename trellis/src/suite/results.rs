//! What a run leaves: per phase resources from the target's samples, the
//! summary (`summary.csv`) and the Markdown report.

use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

fn f(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

/// Per process (by name, instances added up) and machine use between two
/// times on this clock (s), from the sampler's samples.
pub fn resources(samples: &[Value], start: f64, end: f64, offset_s: f64) -> Value {
    let win: Vec<&Value> = samples
        .iter()
        .filter(|s| f(s, "t").is_some_and(|t| start <= t - offset_s && t - offset_s <= end))
        .collect();
    if win.len() < 2 {
        return Value::Null;
    }
    let (a, b) = (win[0], win[win.len() - 1]);
    let dt = f(b, "t").unwrap_or(0.0) - f(a, "t").unwrap_or(0.0);
    let procs_of = |s: &Value| {
        s.get("procs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let first: BTreeMap<u64, Value> = procs_of(a)
        .into_iter()
        .filter_map(|p| Some((p.get("pid")?.as_u64()?, p)))
        .collect();
    let mut procs: BTreeMap<String, [f64; 4]> = BTreeMap::new(); // instances, cpu %, rss max, rss mean (MB)
    for p in procs_of(b) {
        let pid = p.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let cpu = first
            .get(&pid)
            .and_then(|q| Some((f(&p, "cpu_s")? - f(q, "cpu_s")?) / dt * 100.0))
            .unwrap_or(0.0);
        let rss: Vec<f64> = win
            .iter()
            .flat_map(|s| procs_of(s))
            .filter(|x| x.get("pid").and_then(Value::as_u64) == Some(pid))
            .filter_map(|x| f(&x, "rss"))
            .collect();
        let e = procs.entry(name).or_default();
        e[0] += 1.0;
        e[1] += cpu;
        if !rss.is_empty() {
            e[2] += rss.iter().cloned().fold(0.0, f64::max) / 1048576.0;
            e[3] += rss.iter().sum::<f64>() / rss.len() as f64 / 1048576.0;
        }
    }
    let (ma, mb) = (&a["machine"], &b["machine"]);
    let mut m = Map::new();
    m.insert("cpu_count_s".into(), json!(dt));
    if let (Some(x), Some(y)) = (f(ma, "cpu_busy_s"), f(mb, "cpu_busy_s")) {
        let rate = |k: &str, div: f64| -> Value {
            match (f(ma, k), f(mb, k)) {
                (Some(x), Some(y)) => json!((y - x) / dt / div),
                _ => Value::Null,
            }
        };
        m.insert("cpu_busy_pct".into(), json!((y - x) / dt * 100.0));
        m.insert("iowait_pct".into(), json!(rate("cpu_iowait_s", 0.01)));
        let used = win
            .iter()
            .filter_map(|s| {
                Some(
                    (f(&s["machine"], "mem_total")? - f(&s["machine"], "mem_available")?)
                        / 1048576.0,
                )
            })
            .fold(f64::NAN, f64::max);
        if used.is_finite() {
            m.insert("mem_used_mb".into(), json!(used));
        }
        m.insert("disk_write_kbps".into(), rate("disk_written", 1024.0));
        m.insert("net_rx_kbps".into(), rate("net_rx", 1024.0));
        m.insert("net_tx_kbps".into(), rate("net_tx", 1024.0));
    }
    let series = |k: &str| -> Vec<f64> { win.iter().filter_map(|s| f(&s["machine"], k)).collect() };
    let temps = series("temp_c");
    if !temps.is_empty() {
        m.insert(
            "temp_max_c".into(),
            json!(temps.iter().cloned().fold(f64::MIN, f64::max)),
        );
    }
    let mhz = series("cpu_mhz");
    if !mhz.is_empty() {
        m.insert(
            "cpu_mhz_min".into(),
            json!(mhz.iter().cloned().fold(f64::MAX, f64::min)),
        );
        m.insert(
            "cpu_mhz_mean".into(),
            json!(mhz.iter().sum::<f64>() / mhz.len() as f64),
        );
    }
    let thr: Vec<u64> = win
        .iter()
        .filter_map(|s| s["machine"].get("throttled").and_then(Value::as_u64))
        .collect();
    if !thr.is_empty() {
        m.insert(
            "throttled_now".into(),
            json!(thr.iter().fold(0, |a, t| a | (t & 0xF))),
        );
    }
    let processes: Map<String, Value> = procs
        .iter()
        .map(|(k, e)| {
            (
                k.clone(),
                json!({"instances": e[0] as u64, "cpu_pct": e[1], "rss_max_mb": e[2], "rss_mean_mb": e[3]}),
            )
        })
        .collect();
    let server = procs.get("flwrs-app");
    let plugins = procs
        .iter()
        .filter(|(k, _)| *k != "flwrs-app")
        .map(|(_, e)| e);
    let (pcpu, prss) = plugins.fold((0.0, 0.0), |a, e| (a.0 + e[1], a.1 + e[2]));
    json!({
        "processes": processes,
        "machine": m,
        "server_cpu_pct": server.map(|e| e[1]),
        "server_rss_mb": server.map(|e| e[2]),
        "plugins_cpu_pct": pcpu,
        "plugins_rss_mb": prss,
    })
}

pub const SUMMARY_FIELDS: [&str; 30] = [
    "scenario",
    "version",
    "phase",
    "model",
    "concurrency",
    "offered_rate",
    "throughput",
    "sent",
    "completed",
    "lost",
    "failed",
    "refused",
    "lat_p50_ms",
    "lat_p90_ms",
    "lat_p99_ms",
    "lat_p999_ms",
    "lat_max_ms",
    "pacing_p99_us",
    "server_cpu_pct",
    "plugins_cpu_pct",
    "machine_cpu_pct",
    "server_rss_mb",
    "plugins_rss_mb",
    "mem_used_mb",
    "temp_max_c",
    "cpu_mhz_min",
    "throttled_now",
    "disk_write_kbps",
    "net_rx_kbps",
    "net_tx_kbps",
];

fn round(v: Option<f64>, digits: i32) -> Value {
    match v {
        Some(x) if x.is_finite() => {
            let p = 10f64.powi(digits);
            json!((x * p).round() / p)
        }
        _ => Value::Null,
    }
}

/// A row per phase of a scenario's results.
pub fn summary_rows(result: &Value) -> Vec<Map<String, Value>> {
    let mut rows = Vec::new();
    let empty = Vec::new();
    for ph in result["phases"].as_array().unwrap_or(&empty) {
        let mut row = Map::new();
        row.insert("scenario".into(), result["id"].clone());
        row.insert("version".into(), result["version"].clone());
        row.insert("phase".into(), ph["name"].clone());
        let Some(p) = ph.get("phase") else {
            // a phase that wasn't run
            row.insert("model".into(), "skipped".into());
            rows.push(row);
            continue;
        };
        let lat = &ph["latency_ms"];
        let r = &ph["resources"];
        let m = &r["machine"];
        let completed = match ph["completed"].as_u64() {
            Some(c) if c > 0 => json!(c),
            _ => ph["arrivals"].clone(),
        };
        let vals = [
            ("model", p["model"].clone()),
            (
                "concurrency",
                p.get("concurrency").cloned().unwrap_or(Value::Null),
            ),
            (
                "offered_rate",
                p.get("rate").cloned().unwrap_or(Value::Null),
            ),
            ("throughput", round(f(ph, "throughput"), 1)),
            ("sent", ph["sent"].clone()),
            ("completed", completed),
            ("lost", ph["lost"].clone()),
            ("failed", ph["failed"].clone()),
            ("refused", ph["refused"].clone()),
            ("lat_p50_ms", round(f(lat, "p50"), 2)),
            ("lat_p90_ms", round(f(lat, "p90"), 2)),
            ("lat_p99_ms", round(f(lat, "p99"), 2)),
            ("lat_p999_ms", round(f(lat, "p999"), 2)),
            ("lat_max_ms", round(f(lat, "max"), 2)),
            ("pacing_p99_us", ph["pacing_us"]["p99"].clone()),
            ("server_cpu_pct", round(f(r, "server_cpu_pct"), 1)),
            ("plugins_cpu_pct", round(f(r, "plugins_cpu_pct"), 1)),
            ("machine_cpu_pct", round(f(m, "cpu_busy_pct"), 1)),
            ("server_rss_mb", round(f(r, "server_rss_mb"), 1)),
            ("plugins_rss_mb", round(f(r, "plugins_rss_mb"), 1)),
            ("mem_used_mb", round(f(m, "mem_used_mb"), 0)),
            ("temp_max_c", m["temp_max_c"].clone()),
            ("cpu_mhz_min", m["cpu_mhz_min"].clone()),
            ("throttled_now", m["throttled_now"].clone()),
            ("disk_write_kbps", round(f(m, "disk_write_kbps"), 1)),
            ("net_rx_kbps", round(f(m, "net_rx_kbps"), 1)),
            ("net_tx_kbps", round(f(m, "net_tx_kbps"), 1)),
        ];
        for (k, v) in vals {
            row.insert(k.into(), v);
        }
        rows.push(row);
    }
    rows
}

/// A cell as text: nothing for null, numbers without a trailing `.0`.
fn cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(x) if n.is_f64() => {
                if x.fract() == 0.0 {
                    format!("{x:.1}")
                } else {
                    format!("{x}")
                }
            }
            _ => n.to_string(),
        },
        Some(other) => other.to_string(),
    }
}

fn csv_cell(s: String) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// Reads every scenario's results in a run folder and writes `summary.csv`.
pub fn write_summary(run: &Path) -> Result<Vec<Map<String, Value>>> {
    let mut rows = Vec::new();
    let mut files: Vec<_> = std::fs::read_dir(run.join("scenarios"))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    for p in files {
        let v: Value = serde_json::from_slice(&std::fs::read(&p)?)?;
        rows.extend(summary_rows(&v));
    }
    let mut out = SUMMARY_FIELDS.join(",") + "\n";
    for r in &rows {
        let line: Vec<String> = SUMMARY_FIELDS
            .iter()
            .map(|k| csv_cell(cell(r.get(*k))))
            .collect();
        out += &line.join(",");
        out += "\n";
    }
    std::fs::write(run.join("summary.csv"), out)?;
    Ok(rows)
}

/// A Markdown table per run and, for two runs, events/s of the second
/// against the first (same scenario versions only).
pub fn report(runs: &[&Path]) -> Result<String> {
    let mut out = String::new();
    let mut tables = Vec::new();
    for run in runs {
        let rows = write_summary(run)?;
        let info: Value = serde_json::from_slice(&std::fs::read(run.join("run.json"))?)?;
        let mach = &info["machine"];
        let what = mach["model"]
            .as_str()
            .or(mach["cpu"].as_str())
            .unwrap_or("?");
        let governor = mach["cpu_governor"]
            .as_str()
            .map(|g| format!(", governor {g}"))
            .unwrap_or_default();
        writeln!(
            out,
            "\n## {}: {what}{governor}, flwrs {}\n",
            cell(info.get("target")),
            cell(info["build"]["flwrs"].get("describe"))
        )?;
        out += "| scenario | phase | events/s | p50 ms | p99 ms | lost | server CPU % | plugins CPU % | server MB | plugins MB | °C max |\n";
        out += "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n";
        for x in &rows {
            if x.get("model").and_then(Value::as_str) == Some("skipped") {
                continue;
            }
            let c = |k: &str| cell(x.get(k));
            writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                c("scenario"),
                c("phase"),
                c("throughput"),
                c("lat_p50_ms"),
                c("lat_p99_ms"),
                c("lost"),
                c("server_cpu_pct"),
                c("plugins_cpu_pct"),
                c("server_rss_mb"),
                c("plugins_rss_mb"),
                c("temp_max_c")
            )?;
        }
        let by_key: BTreeMap<(String, String), Map<String, Value>> = rows
            .into_iter()
            .map(|r| ((cell(r.get("scenario")), cell(r.get("phase"))), r))
            .collect();
        tables.push(by_key);
    }
    if let [a, b] = &tables[..] {
        let name = |p: &Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        writeln!(
            out,
            "\n## {} vs {} (events/s ratio, same scenario version)\n",
            name(runs[1]),
            name(runs[0])
        )?;
        out += "| scenario | phase | A events/s | B events/s | B/A |\n|---|---|---:|---:|---:|\n";
        for (k, x) in a {
            let Some(y) = b.get(k) else { continue };
            let (Some(tx), Some(ty)) = (
                f(&Value::Object(x.clone()), "throughput"),
                f(&Value::Object(y.clone()), "throughput"),
            ) else {
                continue;
            };
            if x.get("version") != y.get("version") || tx == 0.0 {
                continue;
            }
            writeln!(out, "| {} | {} | {tx} | {ty} | {:.2} |", k.0, k.1, ty / tx)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resources_add_up_processes_and_rate_the_machine() {
        let s = |t: f64, cpu: f64, busy: f64| {
            json!({"t": t, "machine": {"cpu_busy_s": busy, "cpu_iowait_s": 0.0, "mem_total": 1e9,
                   "mem_available": 5e8, "disk_written": 0, "net_rx": t * 1024.0, "net_tx": 0, "temp_c": 50.0},
                   "procs": [{"pid": 1, "name": "flwrs-app", "cpu_s": cpu, "rss": 1048576.0},
                             {"pid": 2, "name": "ws-sink", "cpu_s": cpu / 2.0, "rss": 2097152.0}]})
        };
        let r = resources(
            &[s(10.0, 1.0, 5.0), s(11.0, 1.5, 5.5), s(12.0, 2.0, 6.0)],
            10.0,
            12.0,
            0.0,
        );
        assert_eq!(r["server_cpu_pct"], json!(50.0));
        assert_eq!(r["plugins_cpu_pct"], json!(25.0));
        assert_eq!(r["server_rss_mb"], json!(1.0));
        assert_eq!(r["machine"]["cpu_busy_pct"], json!(50.0));
        assert_eq!(r["machine"]["net_rx_kbps"], json!(1.0));
        assert_eq!(r["machine"]["temp_max_c"], json!(50.0));
        assert!(resources(&[s(10.0, 1.0, 5.0)], 0.0, 20.0, 0.0).is_null());
    }

    #[test]
    fn cells_read_like_the_numbers() {
        assert_eq!(cell(Some(&json!(1810.0))), "1810.0");
        assert_eq!(cell(Some(&json!(1.68))), "1.68");
        assert_eq!(cell(Some(&json!(3))), "3");
        assert_eq!(cell(None), "");
        assert_eq!(csv_cell("a,b".into()), "\"a,b\"");
    }
}
