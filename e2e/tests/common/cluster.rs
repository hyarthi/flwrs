//! What the cluster tests share: the backbones the test variables name,
//! an instance's config on one, and dropping what a run made.

use super::base_config;

/// The cluster's secret in these tests.
pub const SECRET: &str = "e2e-cluster-secret-0123456789";

/// A database the cluster shares (main, cluster, queues): its backend, URL
/// and TLS setting.
pub struct Backbone {
    pub backend: &'static str,
    pub url: String,
    /// The server itself, when `url` goes through a pooler (the test
    /// variable's `…_DIRECT`).
    pub direct_url: Option<String>,
    pub tls: &'static str,
}

impl Backbone {
    pub fn postgres_store(&self) -> flwrs_core::store::PostgresStore {
        let mut store = flwrs_core::store::PostgresStore::at(&self.url);
        store.direct_url = self.direct_url.clone();
        if self.tls == "disable" {
            store.tls = flwrs_core::store::PostgresTls::Disable;
        }
        store
    }

    pub fn mysql_store(&self) -> flwrs_core::store::MysqlStore {
        let mut store = flwrs_core::store::MysqlStore::at(&self.url);
        store.direct_url = self.direct_url.clone();
        store.tls = flwrs_core::store::PostgresTls::Disable;
        store
    }
}

/// Drops the schemas / databases the cluster made under `prefix` (main,
/// cluster, queues, tunnel logs, the script transform's state) when dropped:
/// declared before the servers, so they're stopped first.
pub fn dropped_after(backbone: &Backbone, prefix: &str) -> flwrs_core::testing::Cleanup {
    let names = [
        "main",
        "cluster",
        "queues",
        "tunnels",
        // The plugin state store's own (its pool works there), then a
        // schema per plugin type.
        "state",
        "state_script-transform",
        "state_sql-source",
        "state_sql-cdc",
        "state_kv",
        "rows",
    ]
    .map(|n| format!("{prefix}_{n}"));
    let mut all = flwrs_core::testing::Cleanup::none();
    for name in names {
        all = all.and(match backbone.backend {
            "postgres" => {
                flwrs_core::postgres::drop_schema_later(&backbone.postgres_store(), &name)
            }
            _ => flwrs_core::mysql::drop_database_later(&backbone.mysql_store(), &name),
        });
    }
    all
}

pub fn postgres() -> Option<Backbone> {
    let url = std::env::var("FLWRS_TEST_POSTGRES").ok()?;
    let tls = if url.contains("sslmode=require") {
        "verify_full"
    } else {
        "disable"
    };
    Some(Backbone {
        backend: "postgres",
        url,
        direct_url: std::env::var("FLWRS_TEST_POSTGRES_DIRECT").ok(),
        tls,
    })
}

pub fn mysql(var: &str) -> Option<Backbone> {
    // The server works in databases of its own: the URL's isn't needed.
    let server = |url: String| {
        let start = url.find("://").map_or(0, |i| i + 3);
        match url[start..].find('/') {
            Some(i) => url[..start + i].to_string(),
            None => url,
        }
    };
    Some(Backbone {
        backend: "mysql",
        url: server(std::env::var(var).ok()?),
        direct_url: std::env::var(format!("{var}_DIRECT")).ok().map(server),
        tls: "disable",
    })
}

/// One instance's config: everything in `shared` (the main and cluster
/// databases and node queues, under names starting with `prefix`).
/// The folder every instance of a run keeps its shared files in.
pub fn shared_files(prefix: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("{prefix}_files"))
}

pub fn cluster_config(port: u16, backbone: &Backbone, prefix: &str, id: Option<&str>) -> String {
    let id = id.map_or(String::new(), |id| format!("instance_id = \"{id}\"\n"));
    // Asked for, and still off: cluster mode never edits the file.
    let base = base_config(port).replace("[http]\n", "[http]\nconfig_edit = true\n");
    format!(
        r#"{base}
[stores.shared]
backend = "{backend}"
url = "{url}"
tls = "{tls}"
{direct}
[db.main]
store = "shared"
schema = "{prefix}_main"

[db.cluster]
schema = "{prefix}_cluster"

[director]
queue_store = "shared"
queue_schema = "{prefix}_queues"
tunnel_schema = "{prefix}_tunnels"
plugin_threads = 1
nodes_dir = "nodes"
files_dir = "files"

[cluster]
enabled = true
{id}secret = "{secret}"
labels = {{ api = "{port}" }}
lease_ttl = "3s"
lease_renew_every = "1s"
check_every = "1s"

[cluster.internal]
host = "127.0.0.1"
port = 0

[cluster.files]
type = "local"
root = "{files}"
"#,
        files = shared_files(prefix)
            .display()
            .to_string()
            .replace('\\', "/"),
        secret = SECRET,
        base = base,
        port = port,
        backend = backbone.backend,
        url = backbone.url,
        tls = backbone.tls,
        direct = backbone
            .direct_url
            .as_ref()
            .map_or(String::new(), |url| format!("direct_url = \"{url}\"\n")),
    )
}
