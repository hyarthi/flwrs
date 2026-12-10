//! The accumulator as a program: parses its arguments, opens the state
//! store, runs the transform.

use crate::config::Args;
use crate::engine::{Accumulator, Code};
use crate::plugin::AccumulatorTransform;
use clap::Parser;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_script_transform::store::Store;
use std::path::Path;
use std::process::ExitCode;

/// The state file, in the working directory: the node's own folder.
const STATE_FILE: &str = "state.db";

/// The accumulator's program: its own binary's, and each preset package's
/// (their configurators write its settings).
pub fn main() -> ExitCode {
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

async fn run(args: Args) -> ExitCode {
    let settings = match args.settings() {
        Ok(settings) => settings,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    let engine = Store::open(Path::new(STATE_FILE), settings.state.clone()).and_then(|store| {
        Accumulator::new(
            Code {
                init: settings.init.as_deref(),
                step: &settings.step,
                finish: settings.finish.as_deref(),
                on_timer: settings.on_timer.as_deref(),
            },
            settings.key.clone(),
            settings.window,
            settings.output.clone(),
            settings.late_close,
            settings.limits,
            store,
        )
    });
    let engine = match engine {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let transform =
        AccumulatorTransform::new(engine, settings.input, settings.output, settings.on_error);
    let config = TransformRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    let mut runner = match TransformRunner::initialize(transform, config).await {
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
