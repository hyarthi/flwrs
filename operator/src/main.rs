//! The flwrs Kubernetes operator: `FlwrsCluster` resources become running
//! clusters ([`objects`]: what one consists of; [`cluster`]: keeping it so),
//! `Scene` resources scenes on them ([`scene`]), `Plugin` resources plugins
//! installed there ([`plugin`]).

mod cluster;
mod crd;
mod objects;
mod plugin;
mod scene;
mod server;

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
        /// Where the clusters' API is, {name} and {namespace} standing for
        /// the cluster's: for an operator outside Kubernetes.
        #[arg(long, default_value = server::SERVER_URL)]
        server_url: String,
        /// Where Plugins may be read from with the operator's own cloud
        /// identity: s3://bucket/prefix, gcs://bucket/prefix,
        /// azure://account/container/prefix, separated by commas. None:
        /// every Plugin needs a Secret.
        #[arg(long, env = "PLUGIN_SOURCES", value_delimiter = ',')]
        plugin_sources: Vec<String>,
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
            server_url,
            plugin_sources,
        } => match run(namespace, &log_level, server_url, plugin_sources).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("flwrs-operator: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

fn crds() -> String {
    [
        crd::FlwrsCluster::crd(),
        crd::Scene::crd(),
        crd::Plugin::crd(),
    ]
    .iter()
    .map(|crd| yaml_serde::to_string(crd).expect("a CRD serializes"))
    .collect::<Vec<_>>()
    .join("---\n")
}

async fn run(
    namespace: Option<String>,
    log_level: &str,
    server_url: String,
    plugin_sources: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let _logger = flexi_logger::Logger::try_with_str(log_level)?
        .log_to_stdout()
        .format(flexi_logger::detailed_format)
        .start()?;
    let plugin_sources = plugin::own_sources(&plugin_sources)?;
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
    tokio::join!(
        cluster::run(client.clone(), namespace.as_deref()),
        scene::run(client.clone(), namespace.as_deref(), server_url.clone()),
        plugin::run(client, namespace.as_deref(), server_url, plugin_sources),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The Helm chart's copy; `FLWRS_UPDATE=1` writes it.
    #[test]
    fn the_chart_has_these_definitions() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../deploy/helm/flwrs-operator/files/crds.yaml"
        );
        if std::env::var_os("FLWRS_UPDATE").is_some() {
            std::fs::write(path, super::crds()).unwrap();
        }
        assert!(
            std::fs::read_to_string(path).unwrap_or_default() == super::crds(),
            "{path} is out of date: run this test with FLWRS_UPDATE=1"
        );
    }
}
