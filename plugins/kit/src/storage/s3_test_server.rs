//! Tests only (feature `s3-test-server`): an S3 server in the test process,
//! `s3s` over a temporary folder, so the S3 backend is tested over HTTP
//! without a cloud or a container. Path-style, signed with fixed keys.

use s3s::auth::SimpleAuth;
use s3s::service::S3ServiceBuilder;
use std::path::{Path, PathBuf};

pub const ACCESS_KEY: &str = "flwrs-test";
pub const SECRET_KEY: &str = "flwrs-test-secret";

/// A running server; stops when dropped.
pub struct S3TestServer {
    pub endpoint: String,
    root: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl S3TestServer {
    /// Serves `root`; each folder in it is a bucket.
    pub async fn start(root: &Path) -> S3TestServer {
        std::fs::create_dir_all(root).unwrap();
        let fs = s3s_fs::FileSystem::new(root).unwrap();
        let mut b = S3ServiceBuilder::new(fs);
        b.set_auth(SimpleAuth::from_single(ACCESS_KEY, SECRET_KEY));
        let service = b.build();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let http =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
            while let Ok((socket, _)) = listener.accept().await {
                let conn = http
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service.clone())
                    .into_owned();
                tokio::spawn(async move {
                    let _ = conn.await;
                });
            }
        });
        S3TestServer {
            endpoint,
            root: root.to_path_buf(),
            task,
        }
    }

    /// Makes a bucket (a folder).
    pub fn bucket(&self, name: &str) {
        std::fs::create_dir_all(self.root.join(name)).unwrap();
    }

    /// The location settings for `bucket` / `prefix` on this server.
    pub fn location(&self, bucket: &str, prefix: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "s3",
            "provider": "minio",
            "endpoint": self.endpoint,
            "bucket": bucket,
            "prefix": prefix,
            "access_key_id": ACCESS_KEY,
        })
    }
}

impl Drop for S3TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
