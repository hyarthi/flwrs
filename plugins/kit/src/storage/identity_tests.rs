//! Signing in without a key, against stand-ins of the clouds' identity
//! services: a role's temporary keys (EKS IRSA and Pod Identity, EC2) open a
//! real S3 server; Azure's workload and managed identities get a token that a
//! stand-in of the blob service checks. Google's isn't here: its client reads
//! the metadata server's address from the process' environment only.

use super::super::s3_test_server::{ACCESS_KEY, S3TestServer, SECRET_KEY};
use super::*;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

fn vars(pairs: &[(&str, &str)]) -> std::vec::IntoIter<(String, String)> {
    let owned: Vec<_> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    owned.into_iter()
}

/// When keys given out now stop working.
fn expiry(seconds: i64) -> String {
    (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(seconds)).to_string()
}

/// Serves `app` over HTTP; its address.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// Serves `app` over HTTPS; its address and the certificate to trust.
async fn serve_tls(app: Router) -> (String, Vec<u8>) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let (acceptor, app) = (acceptor.clone(), app.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(socket).await else {
                    return;
                };
                let service = hyper_util::service::TowerToHyperService::new(app);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    (url, cert.cert.pem().into_bytes())
}

/// A bucket on the S3 server, and its settings without a key.
async fn bucket(dir: &Path) -> (S3TestServer, S3Config) {
    let server = S3TestServer::start(dir).await;
    server.bucket("data");
    let config = serde_json::from_value(serde_json::json!({
        "bucket": "data", "provider": "minio", "endpoint": server.endpoint, "auth": "identity",
    }))
    .unwrap();
    (server, config)
}

/// Writes and reads an object: the keys that came are the server's.
async fn works(location: &ObjectLocation) {
    location
        .put("a.txt", b"hello".to_vec(), IfExists::Overwrite)
        .await
        .unwrap();
    assert_eq!(location.stat("a.txt").await.unwrap().unwrap().size, 5);
}

fn container_keys(lasting: i64) -> String {
    serde_json::json!({
        "AccessKeyId": ACCESS_KEY, "SecretAccessKey": SECRET_KEY, "Token": "session",
        "Expiration": expiry(lasting),
    })
    .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pods_role_by_web_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, config) = bucket(dir.path()).await;
    let token = dir.path().join("token");
    std::fs::write(&token, "the-pods-token").unwrap();
    let sts = |Query(q): Query<HashMap<String, String>>| async move {
        if q["Action"] != "AssumeRoleWithWebIdentity"
            || q["RoleArn"] != "arn:aws:iam::1:role/flwrs"
            || q["WebIdentityToken"] != "the-pods-token"
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        format!(
            "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials>\
             <AccessKeyId>{ACCESS_KEY}</AccessKeyId><SecretAccessKey>{SECRET_KEY}</SecretAccessKey>\
             <SessionToken>session</SessionToken><Expiration>{}</Expiration>\
             </Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>",
            expiry(3600)
        )
        .into_response()
    };
    let (url, ca) = serve_tls(Router::new().route("/", post(sts))).await;
    let secrets = Secrets {
        ca: Some(ca),
        ..Default::default()
    };
    let env = |role: &str| {
        vars(&[
            ("AWS_ROLE_ARN", role),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", token.to_str().unwrap()),
            ("AWS_ENDPOINT_URL_STS", &url),
            // Someone's key lying about: a role was asked for.
            ("AWS_ACCESS_KEY_ID", "other"),
            ("AWS_SECRET_ACCESS_KEY", "other"),
        ])
    };
    works(&open_s3_in(&config, &secrets, env("arn:aws:iam::1:role/flwrs")).unwrap()).await;
    // A role the pod may not take: refused, for good.
    let e = open_s3_in(&config, &secrets, env("arn:aws:iam::1:role/admin"))
        .unwrap()
        .list("", true)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Refused, "{e:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pods_role_by_pod_identity_renewed_before_it_expires() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, config) = bucket(dir.path()).await;
    let token = dir.path().join("token");
    std::fs::write(&token, "first").unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let agent = |State(asked): State<Arc<AtomicUsize>>, headers: HeaderMap| async move {
        // Kubernetes replaces the token's file: it's read again each time.
        let n = asked.fetch_add(1, Ordering::SeqCst);
        let expected = if n == 0 { "first" } else { "second" };
        if headers[header::AUTHORIZATION] != expected {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        // The first keys are about to expire, the next ones last.
        container_keys(if n == 0 { 60 } else { 3600 }).into_response()
    };
    let url = serve(
        Router::new()
            .route("/v1/credentials", get(agent))
            .with_state(asked.clone()),
    )
    .await;
    let location = open_s3_in(
        &config,
        &Secrets::default(),
        vars(&[
            (
                "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                &format!("{url}/v1/credentials"),
            ),
            (
                "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
                token.to_str().unwrap(),
            ),
        ]),
    )
    .unwrap();
    works(&location).await;
    std::fs::write(&token, "second").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while asked.load(Ordering::SeqCst) < 2 {
        assert!(std::time::Instant::now() < deadline, "never renewed");
        works(&location).await;
    }
    // Lasting keys are kept.
    works(&location).await;
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instances_role() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, config) = bucket(dir.path()).await;
    const ROLES: &str = "/latest/meta-data/iam/security-credentials/";
    let url = serve(
        Router::new()
            .route("/latest/api/token", put(|| async { "imds" }))
            .route(ROLES, get(|| async { "flwrs" }))
            .route(
                &format!("{ROLES}flwrs"),
                get(|headers: HeaderMap| async move {
                    if headers["x-aws-ec2-metadata-token"] != "imds" {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    container_keys(3600).into_response()
                }),
            ),
    )
    .await;
    let env = || vars(&[("AWS_METADATA_ENDPOINT", &url)]);
    works(&open_s3_in(&config, &Secrets::default(), env()).unwrap()).await;
    // Without `auth` too, when no key is set anywhere.
    let mut unset = config.clone();
    unset.auth = None;
    works(&open_s3_in(&unset, &Secrets::default(), env()).unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_and_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, config) = bucket(dir.path()).await;
    let with = |auth: Option<S3Auth>, id: Option<&str>| S3Config {
        auth,
        access_key_id: id.map(String::from),
        ..config.clone()
    };
    let secret = Secrets {
        secret: Some(SECRET_KEY.into()),
        ..Default::default()
    };
    // The environment's key, when nothing is said.
    let env = vars(&[
        ("AWS_ACCESS_KEY_ID", ACCESS_KEY),
        ("AWS_SECRET_ACCESS_KEY", SECRET_KEY),
    ]);
    works(&open_s3_in(&with(None, None), &Secrets::default(), env).unwrap()).await;
    // Ours over another one there.
    let other = || {
        vars(&[
            ("AWS_ACCESS_KEY_ID", "other"),
            ("AWS_SECRET_ACCESS_KEY", "other"),
            ("AWS_SESSION_TOKEN", "other"),
        ])
    };
    works(&open_s3_in(&with(Some(S3Auth::Key), Some(ACCESS_KEY)), &secret, other()).unwrap()).await;
    // A forgotten half of a key, or a key beside a role: said at once.
    for (config, secrets) in [
        (with(Some(S3Auth::Key), Some("a")), &Secrets::default()),
        (with(Some(S3Auth::Key), None), &secret),
        (with(Some(S3Auth::Identity), Some("a")), &Secrets::default()),
        (with(Some(S3Auth::Identity), None), &secret),
    ] {
        let e = open_s3_in(&config, secrets, other()).err().unwrap();
        assert!(e.message.contains("auth "), "{}", e.message);
    }
    let problems = |c: S3Config| {
        let mut p = vec![];
        c.check(&mut p);
        p.len()
    };
    assert_eq!(problems(with(Some(S3Auth::Key), None)), 1);
    assert_eq!(problems(with(Some(S3Auth::Identity), Some("a"))), 1);
    assert_eq!(problems(with(Some(S3Auth::Key), Some("a"))), 0);
    assert_eq!(problems(with(Some(S3Auth::Identity), None)), 0);
}

#[tokio::test]
async fn the_region_is_the_environments_unless_set() {
    // A signed URL names the region it was signed for.
    let region = async |settings: serde_json::Value, env: &[(&str, &str)]| {
        let mut all = vec![("AWS_ACCESS_KEY_ID", "a"), ("AWS_SECRET_ACCESS_KEY", "b")];
        all.extend(env);
        let location = open_s3_in(
            &serde_json::from_value(settings).unwrap(),
            &Secrets::default(),
            vars(&all),
        )
        .unwrap();
        let url = location
            .signed_url("x", false, std::time::Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap()
            .to_string();
        let scope = url.split("X-Amz-Credential=").nth(1).unwrap();
        scope.split("%2F").nth(2).unwrap().to_string()
    };
    let aws = serde_json::json!({"bucket": "b"});
    let here = [("AWS_REGION", "eu-west-1")];
    assert_eq!(region(aws.clone(), &[]).await, "us-east-1");
    assert_eq!(region(aws.clone(), &here).await, "eu-west-1");
    assert_eq!(
        region(aws, &[("AWS_DEFAULT_REGION", "eu-west-2")]).await,
        "eu-west-2"
    );
    let set = serde_json::json!({"bucket": "b", "region": "eu-north-1"});
    assert_eq!(region(set, &here).await, "eu-north-1");
    // Another provider's region has nothing to do with AWS'.
    let r2 = serde_json::json!({"bucket": "b", "provider": "r2", "account_id": "x"});
    assert_eq!(region(r2, &here).await, "auto");
}

/// A stand-in of Azure's blob service: an empty listing for `token`.
async fn blobs(token: &'static str) -> String {
    let list = move |headers: HeaderMap| async move {
        let given = headers.get(header::AUTHORIZATION).map(|v| v.as_bytes());
        if given != Some(format!("Bearer {token}").as_bytes()) {
            return StatusCode::FORBIDDEN.into_response();
        }
        Response::new(axum::body::Body::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><EnumerationResults><Prefix/>\
             <Blobs></Blobs><NextMarker/></EnumerationResults>",
        ))
    };
    serve(Router::new().fallback(any(list))).await
}

fn azure(endpoint: &str) -> AzureConfig {
    serde_json::from_value(serde_json::json!({
        "account": "acct", "container": "c", "endpoint": endpoint,
    }))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn azures_workload_identity() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    std::fs::write(&file, "the-pods-token").unwrap();
    let entra = serve(Router::new().route(
        "/tenant/oauth2/v2.0/token",
        post(|body: String| async move {
            if !body.contains("client_id=app") || !body.contains("client_assertion=the-pods-token")
            {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            r#"{"access_token": "workload", "expires_in": 3600}"#.into_response()
        }),
    ))
    .await;
    let env = vars(&[
        ("AZURE_CLIENT_ID", "app"),
        ("AZURE_TENANT_ID", "tenant"),
        ("AZURE_FEDERATED_TOKEN_FILE", file.to_str().unwrap()),
        ("AZURE_AUTHORITY_HOST", &entra),
    ]);
    let config = azure(&blobs("workload").await);
    let location = open_azure_in(&config, &Secrets::default(), env).unwrap();
    assert!(location.list("", true).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn azures_managed_identity() {
    let url = serve(Router::new().route(
        "/token",
        get(|headers: HeaderMap| async move {
            if headers.get("metadata").is_none() {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let until = jiff::Timestamp::now().as_second() + 3600;
            format!(r#"{{"access_token": "managed", "expires_on": "{until}"}}"#).into_response()
        }),
    ))
    .await;
    let env = vars(&[("IDENTITY_ENDPOINT", &format!("{url}/token"))]);
    let config = azure(&blobs("managed").await);
    let location = open_azure_in(&config, &Secrets::default(), env).unwrap();
    assert!(location.list("", true).await.unwrap().is_empty());
}

/// A node's or a resource's own secret is what signs in, also where the pod
/// has an identity of its own.
#[tokio::test(flavor = "multi_thread")]
async fn azures_secrets_win_over_the_pods_identity() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    std::fs::write(&file, "the-pods-token").unwrap();
    let env = || {
        vars(&[
            ("AZURE_CLIENT_ID", "pod"),
            ("AZURE_TENANT_ID", "tenant"),
            ("AZURE_FEDERATED_TOKEN_FILE", file.to_str().unwrap()),
            ("AZURE_AUTHORITY_HOST", "http://127.0.0.1:9"),
        ])
    };
    // Answers a request signed with a SAS token or an account key alone.
    let answers = |sign: fn(&str, &HeaderMap) -> bool| {
        serve(
            Router::new().fallback(any(move |request: axum::extract::Request| async move {
                let query = request.uri().query().unwrap_or_default();
                if !sign(query, request.headers()) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                "<EnumerationResults><Prefix/><Blobs></Blobs><NextMarker/></EnumerationResults>"
                    .into_response()
            })),
        )
    };
    let sas = answers(|query, headers| {
        query.contains("sig=mine") && !headers.contains_key(header::AUTHORIZATION)
    })
    .await;
    let key = answers(|_, headers| {
        headers[header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("SharedKey acct:")
    })
    .await;
    for (auth, secret, endpoint) in [
        (AzureAuth::Sas, "sv=1&sig=mine", sas),
        (AzureAuth::Key, "a2V5", key),
    ] {
        let config = AzureConfig {
            auth,
            ..azure(&endpoint)
        };
        let secrets = Secrets {
            secret: Some(secret.into()),
            ..Default::default()
        };
        let location = open_azure_in(&config, &secrets, env()).unwrap();
        let listed = location.list("", true).await;
        assert!(listed.unwrap().is_empty(), "{auth:?}");
    }
    // A client secret: an application's sign-in, not the pod's token.
    let entra = serve(Router::new().route(
        "/theirs/oauth2/v2.0/token",
        post(|body: String| async move {
            if !body.contains("client_id=app") || !body.contains("client_secret=mine") {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            r#"{"access_token": "application", "expires_in": 3600}"#.into_response()
        }),
    ))
    .await;
    let config = AzureConfig {
        auth: AzureAuth::ClientSecret,
        client_id: Some("app".into()),
        tenant_id: Some("theirs".into()),
        ..azure(&blobs("application").await)
    };
    let secrets = Secrets {
        secret: Some("mine".into()),
        ..Default::default()
    };
    let env = env()
        .filter(|(k, _)| k != "AZURE_AUTHORITY_HOST")
        .chain(vars(&[("AZURE_AUTHORITY_HOST", &entra)]));
    let location = open_azure_in(&config, &secrets, env).unwrap();
    assert!(location.list("", true).await.unwrap().is_empty());
}
