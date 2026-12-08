use clap::Parser;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_plugin_kit::serial::args::SchemaArgs;
use flwrs_plugin_kit::serial::commander::Commander;
use flwrs_plugin_kit::serial::event::{in_schema, out_schema};
use flwrs_plugin_kit::serial::link::Link;
use flwrs_serial_transform::config::Args;
use flwrs_serial_transform::plugin::SerialTransform;
use std::process::ExitCode;
use std::sync::Arc;

fn fail(problems: Vec<String>) -> ExitCode {
    for problem in problems {
        eprintln!("{problem}");
    }
    ExitCode::from(2)
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("in-schema") => return print_schema(true),
        Some("out-schema") => return print_schema(false),
        _ => {}
    }
    let args = Args::parse();
    // `--threads` (optional, from the server) sizes the runtime. At least two:
    // an exchange blocks its thread, and the connection's other work (and
    // the events of messages nobody asked for) runs on the other.
    let threads = args.bootstrap.threads.map(|n| n.max(2));
    match flwrs_plugin::rt::runtime(threads) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `in-schema` / `out-schema`: the schema the settings give, as JSON (a
/// remote node's: the hub expects exactly what the plugin declares).
fn print_schema(input: bool) -> ExitCode {
    let args = SchemaArgs::parse_from(std::env::args().skip(1));
    match args.packet.read_with(&Default::default(), &args.encode) {
        Ok((packet, _)) => {
            let schema = if input {
                in_schema(&packet)
            } else {
                out_schema(&packet, args.shape.shape(true))
            };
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
    let configured = match args.settings() {
        Ok(s) => s,
        Err(problems) => return fail(problems),
    };
    let hooks = match configured.scripts.hooks() {
        Ok(h) => h,
        Err(e) => return fail(vec![e]),
    };
    let packet = configured.link.packet.clone();
    let shape = configured.link.shape;
    // The port is read from the start, connected to the hub or not.
    let link = match Link::spawn(configured.link, hooks) {
        Ok(l) => Arc::new(l),
        Err(e) => return fail(vec![format!("starting the reader: {e}")]),
    };
    let commander = Commander::new(link, packet, args.commands.retry_on_restart);
    let commander = match &configured.scripts.encode {
        None => commander,
        #[cfg(feature = "lua")]
        Some(code) => match commander.with_encoder(code) {
            Ok(c) => c,
            Err(e) => return fail(vec![e]),
        },
        #[cfg(not(feature = "lua"))]
        Some(_) => return fail(vec!["--encode needs a build with Lua".into()]),
    };
    let plugin = SerialTransform::new(
        Arc::new(commander),
        shape,
        configured.in_schema,
        configured.out_schema,
    );
    let config = TransformRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    let mut runner = match TransformRunner::initialize(plugin, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the transform runner: {err}");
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
