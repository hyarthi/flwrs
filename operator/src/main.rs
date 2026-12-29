//! The flwrs Kubernetes operator: `FlwrsCluster` resources become running
//! clusters ([`objects`]: what one consists of; [`cluster`]: keeping it so).

mod cluster;
mod crd;
mod objects;

use clap::{Parser, Subcommand};
use kube::CustomResourceExt;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Runs the operator, inside Kubernetes or with a kubeconfig.
    Run {
        /// Only this namespace's resources (default: every namespace's).
        #[arg(long, env = "WATCH_NAMESPACE")]
        namespace: Option<String>,
        #[arg(long, env = "LOG_LEVEL", default_value = "info")]
        log_level: String,
    },
    /// Prints the custom resource definitions, as YAML.
    Crds,
}

#[tokio::main]
async fn main() -> ExitCode {
    match Args::parse().command {
        Command::Crds => {
            print!("{}", crds());
            ExitCode::SUCCESS
        }
        Command::Run {
            namespace,
            log_level,
        } => match run(namespace, &log_level).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("flwrs-operator: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

fn crds() -> String {
    yaml_serde::to_string(&crd::FlwrsCluster::crd()).expect("a CRD serializes")
}

async fn run(namespace: Option<String>, log_level: &str) -> Result<(), Box<dyn std::error::Error>> {
    let _logger = flexi_logger::Logger::try_with_str(log_level)?
        .log_to_stdout()
        .format(flexi_logger::detailed_format)
        .start()?;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let namespace = namespace.filter(|n| !n.is_empty());
    let client = kube::Client::try_default().await?;
    let version = client.apiserver_version().await?;
    log::info!(
        "flwrs-operator {} on Kubernetes {}, watching {}",
        env!("CARGO_PKG_VERSION"),
        version.git_version,
        namespace.as_deref().unwrap_or("every namespace")
    );
    cluster::run(client, namespace.as_deref()).await;
    Ok(())
}
