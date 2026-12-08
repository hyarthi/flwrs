use clap::Parser;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use flwrs_plugin_kit::serial::args::SchemaArgs;
use flwrs_plugin_kit::serial::event::out_schema;
use flwrs_plugin_kit::serial::link::Link;
use flwrs_serial_source::config::Args;
use flwrs_serial_source::plugin::SerialSource;
use std::process::ExitCode;

fn fail(problems: Vec<String>) -> ExitCode {
    for problem in problems {
        eprintln!("{problem}");
    }
    ExitCode::from(2)
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("out-schema") {
        return print_out_schema();
    }
    let args = Args::parse();
    // `--threads` (optional, from the server) sizes the runtime.
    match flwrs_plugin::rt::runtime(args.bootstrap.threads) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `out-schema`: the out schema the settings give, as JSON (a remote node's
/// `out_schema`: the hub expects exactly what the plugin declares).
fn print_out_schema() -> ExitCode {
    let args = SchemaArgs::parse_from(std::env::args().skip(1));
    match args.packet.read_with(&Default::default(), &args.encode) {
        Ok((packet, _)) => {
            let schema = out_schema(&packet, args.shape.shape(false));
            println!(
                "{}",
                serde_json::to_string_pretty(&schema).expect("a schema serializes")
            );
            ExitCode::SUCCESS
        }
        Err(problems) => fail(problems),
    }
}

async fn run(args: Args) -> ExitCode {
    let (settings, scripts, schema) = match args.settings() {
        Ok(s) => s,
        Err(problems) => return fail(problems),
    };
    let hooks = match scripts.hooks() {
        Ok(h) => h,
        Err(e) => return fail(vec![e]),
    };
    // The port is read from the start, connected to the hub or not.
    let link = match Link::spawn(settings, hooks) {
        Ok(l) => l,
        Err(e) => return fail(vec![format!("starting the reader: {e}")]),
    };
    let plugin = SerialSource::new(link, schema);
    let config = SourceRunnerConfig {
        plugin_id: args.bootstrap.id.clone(),
        log_level: args.bootstrap.log_level(),
        hub_connection: args.bootstrap.connection(),
    };
    let mut runner = match SourceRunner::initialize(plugin, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the source runner: {err}");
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

/// Keeps the package files (the manifests, `schema/*.json`, the template) in
/// sync with the code.
#[cfg(test)]
mod package_tests;
