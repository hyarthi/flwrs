use clap::Parser;
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
use flwrs_plugin_kit::serial::args::SchemaArgs;
use flwrs_plugin_kit::serial::commander::Commander;
use flwrs_plugin_kit::serial::event::in_schema;
use flwrs_plugin_kit::serial::link::Link;
use flwrs_serial_sink::config::Args;
use flwrs_serial_sink::plugin::SerialSink;
use std::process::ExitCode;
use std::sync::Arc;

fn fail(problems: Vec<String>) -> ExitCode {
    for problem in problems {
        eprintln!("{problem}");
    }
    ExitCode::from(2)
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("in-schema") {
        return print_in_schema();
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

/// `in-schema`: the in schema the settings give, as JSON (a remote node's
/// `in_schema`: the hub expects exactly what the plugin declares).
fn print_in_schema() -> ExitCode {
    let args = SchemaArgs::parse_from(std::env::args().skip(1));
    match args.packet.read_with(&Default::default(), &args.encode) {
        Ok((packet, _)) => {
            let schema = in_schema(&packet);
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
    let packet = settings.packet.clone();
    // The port is opened from the start, connected to the hub or not.
    let link = match Link::spawn(settings, hooks) {
        Ok(l) => Arc::new(l),
        Err(e) => return fail(vec![format!("starting the reader: {e}")]),
    };
    let commander = Commander::new(link, packet, args.commands.retry_on_restart);
    let commander = match &scripts.encode {
        None => commander,
        #[cfg(feature = "lua")]
        Some(code) => match commander.with_encoder(code) {
            Ok(c) => c,
            Err(e) => return fail(vec![e]),
        },
        #[cfg(not(feature = "lua"))]
        Some(_) => return fail(vec!["--encode needs a build with Lua".into()]),
    };
    let plugin = SerialSink {
        commander: Arc::new(commander),
        in_schema: schema,
    };
    // One command at a time, in order: the device sees them as they came.
    let config = SinkRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    let mut runner = match SinkRunner::initialize(plugin, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the sink runner: {err}");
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
