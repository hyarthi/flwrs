mod plugin;
mod settings;
mod store;

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
use settings::{Settings, TextSearch};
use std::path::PathBuf;
use std::process::ExitCode;

/// flwrs sink plugin that keeps every event it receives, readable through the
/// hub's event log
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub(crate) struct Args {
    #[command(flatten)]
    bootstrap: Bootstrap,

    /// One file per this period (UTC-aligned): 30m, 1h, 1d, …
    #[arg(long, default_value = "1h")]
    partition: String,

    /// Files kept, the current one included (0 = no limit)
    #[arg(long, default_value = "48")]
    max_files: u32,

    /// Bytes kept, all files together (0 = no limit)
    #[arg(long, default_value = "268435456")]
    max_bytes: u64,

    /// Files whose period ended longer ago than this are removed (7d, …)
    #[arg(long)]
    max_age: Option<String>,

    /// Payloads larger than this (encoded) are logged without their contents
    /// (0 = keep none)
    #[arg(long, default_value = "1048576", value_parser = clap::value_parser!(u32).range(0..=16_777_216))]
    max_payload_bytes: u32,

    /// Index the payloads' text for search
    #[arg(long, value_enum, default_value = "on")]
    text_search: TextSearch,

    /// Also write a line per event to the log
    #[arg(long)]
    log_events: bool,

    /// Where the files go (relative to the working directory)
    #[arg(long, default_value = "events")]
    dir: PathBuf,

    /// JSON file: the node's payload schema (default: none declared)
    #[arg(long)]
    in_schema: Option<PathBuf>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let settings = match Settings::from_args(&args) {
        Ok(settings) => settings,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    match flwrs_plugin::rt::runtime(args.bootstrap.threads) {
        Ok(runtime) => runtime.block_on(run(args, settings)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args, settings: Settings) -> ExitCode {
    let plugin = match plugin::DebugSink::new(settings) {
        Ok(plugin) => plugin,
        Err(err) => {
            eprintln!("Failed to open the event log: {err}");
            return ExitCode::FAILURE;
        }
    };
    let cfg = SinkRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    let mut runner = match SinkRunner::initialize(plugin, cfg).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize sink runner: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runner.run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log::error!("Plugin stopped with an error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Keeps the package files (`manifest.json`, `schema/*.json`) in sync with the code.
#[cfg(test)]
mod package_tests {
    use super::Args;
    use clap::CommandFactory;
    use flwrs_plugin::cli::Bootstrap;
    use std::collections::BTreeSet;

    fn json(path: &str) -> serde_json::Value {
        let text =
            std::fs::read_to_string(format!("{}/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn manifest_matches_the_crate() {
        let manifest = json("manifest.json");
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["type"], "SINK");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
    }

    #[test]
    fn launch_args_schema_matches_the_cli() {
        let schema = json("schema/launch_args.json");
        // keep_blobs comes in an environment variable (a flag can't say false).
        let keep = &schema["properties"]["keep_blobs"];
        assert_eq!(keep["x-flwrs-launch"], serde_json::json!({"via": "env"}));
        assert_eq!(keep["default"], true);
        assert_eq!(crate::settings::KEEP_BLOBS_ENV, "KEEP_BLOBS");
        let from_schema: BTreeSet<String> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| *k != "keep_blobs")
            .map(|k| k.replace('_', "-"))
            .collect();
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(from_schema, from_cli);
        // Defaults agree.
        for arg in Args::command().get_arguments() {
            let Some(long) = arg.get_long() else { continue };
            let key = long.replace('-', "_");
            let Some(default) = schema["properties"][&key].get("default") else {
                continue;
            };
            let cli: Vec<String> = arg
                .get_default_values()
                .iter()
                .map(|v| v.to_string_lossy().into_owned())
                .collect();
            let expected = match default {
                serde_json::Value::String(s) => vec![s.clone()],
                serde_json::Value::Bool(false) => vec![],
                other => vec![other.to_string()],
            };
            if !(default == &serde_json::Value::Bool(false) && cli == ["false"]) {
                assert_eq!(cli, expected, "--{long}");
            }
        }
    }
}
