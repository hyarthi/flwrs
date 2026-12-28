//! Requests about a running scene answered by the instance that runs it.
//!
//! What a scene does at run time (its status, queues, injects, live feeds,
//! event logs, node logs, pre-flight checks) is known only where it runs.
//! Any instance takes such a request; when another instance runs the scene
//! (holds its lease, or is assigned it while nobody holds it), the request
//! goes there over the internal channel (`proxy.rs`, purpose `http`:
//! HTTP/2 inside the sealed records, one connection per peer, opened when
//! first needed and closed after [`IDLE`] without requests, each request a
//! stream of its own) and its answer, streams included, comes back
//! unchanged.
//!
//! The answering instance serves it with the same API routes, without the
//! public auth guard: the asker proved it holds the cluster secret, and
//! checked the caller itself. The request is marked [`Forwarded`] there, so
//! it's never forwarded again, whatever the two instances believe about the
//! scene at that moment. `Authorization` and `Cookie` aren't passed on.
//!
//! A request may also name the instance it's for ([`INSTANCE_HEADER`]):
//! the server page's calls (`/api/server/…`), so its views stay on one
//! instance whichever one a load balancer picks. Every answer names the
//! instance that gave it (the same header).

use super::proxy::{self, Keys, MAX_PLAIN};
use crate::modules::api_error::api_error;
use axum::Router;
use axum::body::Body;
use axum::extract::{OriginalUri, Request};
use axum::http::{HeaderName, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tower::ServiceExt;

/// The API routes forwarded requests are served by (`/api/…`).
static ROUTER: OnceLock<Router> = OnceLock::new();

/// Sets the routes forwarded requests are served by (`http.rs`).
pub(crate) fn set_router(router: Router) {
    let _ = ROUTER.set(router);
}

/// A request another instance forwarded here (a request extension).
#[derive(Debug, Clone)]
pub(crate) struct Forwarded {
    /// The instance that forwarded it.
    #[allow(dead_code)] // reason: for handlers and logs that want to know
    pub by: String,
    /// Its server version (`VERSION_HEADER`), when it said: instances of
    /// different versions share a cluster during an upgrade, and a handler
    /// whose answer changed shape can answer an older one in its own.
    #[allow(dead_code)] // reason: no answer has changed shape yet
    pub version: Option<String>,
}

/// On a request: the instance it's for (only `/api/server/…`). On an
/// answer: the instance that gave it.
pub(crate) const INSTANCE_HEADER: &str = "x-flwrs-instance";

/// Between instances only: the caller's address, as the instance that took
/// the request saw it (a passed-on request's `ConnectInfo`).
const CLIENT_HEADER: &str = "x-flwrs-client";

/// Between instances only: the asking instance's server version.
const VERSION_HEADER: &str = "x-flwrs-version";

/// How long connecting to the other instance (and its hellos) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the other instance may take to start its answer (its status
/// and headers) at least: one that stalls (frozen, overloaded) fails the
/// call instead of holding it, and its caller, for ever. A streamed answer's
/// body isn't bounded: it goes on as long as it streams.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the other instance may take to start its answer: at least
/// [`ANSWER_TIMEOUT`], and longer than a configurator may take, so a
/// pre-flight check passed on gets its whole time.
fn answer_timeout() -> Duration {
    let configure = crate::modules::plugin::try_service()
        .map(|s| Duration::from_millis(s.config().configure_timeout_ms))
        .unwrap_or_default();
    ANSWER_TIMEOUT.max(configure + Duration::from_secs(30))
}

/// A connection to a peer is closed after this long without a request.
const IDLE: Duration = Duration::from_secs(60);
/// How often idle connections are looked for.
const IDLE_CHECK: Duration = Duration::from_secs(10);
/// HTTP/2 flow-control windows: a stream's, and the connection's.
const STREAM_WINDOW: u32 = 1024 * 1024;
const CONNECTION_WINDOW: u32 = 8 * 1024 * 1024;

/// A connection to a peer, shared by every request to it.
struct Connection {
    sender: hyper::client::conn::http2::SendRequest<Body>,
    /// Requests whose answer isn't over yet.
    in_flight: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
}

/// Who a connection is to, and as whom.
type PeerKey = (String, String, u16, String);
/// A peer's connection, opened under its lock.
type Slot = Arc<tokio::sync::Mutex<Option<Connection>>>;

/// The connections to peers, one each (opened under its slot's lock, so
/// requests at once share the first).
static CONNECTIONS: LazyLock<Mutex<HashMap<PeerKey, Slot>>> = LazyLock::new(Default::default);

/// Request headers not passed on: credentials (the asker checked them) and
/// those about one hop.
const NOT_PASSED: [HeaderName; 7] = [
    header::AUTHORIZATION,
    header::COOKIE,
    header::HOST,
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::TE,
    header::UPGRADE,
];

/// Whether `path` (below `/api`) is about a running scene: its id.
pub(crate) fn scene_of(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/scenes/by-id/")?;
    let (id, rest) = rest.split_once('/')?;
    let parts: Vec<&str> = rest.split('/').collect();
    let run_time = match parts.as_slice() {
        ["status"] | ["spool"] | ["events"] | ["events", "stream"] | ["preflight"] => true,
        ["nodes", "by-id", _, node @ ..] => matches!(
            node,
            ["spool"]
                | ["inject"]
                | ["live"]
                | ["live", _, "stream"]
                | ["events"]
                | ["events", "stream"]
                | ["logs"]
                | ["logs", "stream"]
                | ["preflight"]
        ),
        _ => false,
    };
    (run_time && !id.is_empty()).then_some(id)
}

/// The node a run-time path is about (`scene_of`'s node routes).
pub(crate) fn node_of(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/scenes/by-id/")?;
    let (_, rest) = rest.split_once('/')?;
    let rest = rest.strip_prefix("nodes/by-id/")?;
    let (node, _) = rest.split_once('/')?;
    (!node.is_empty()).then_some(node)
}

/// The middleware on the API routes: a request about a scene another
/// instance runs goes there, as does one for the server page pinned to
/// another instance; everything else is answered here.
pub(crate) async fn route(request: Request, next: Next) -> Response {
    if request.extensions().get::<Forwarded>().is_some() {
        return answered_here(next.run(request).await);
    }
    let path = request.uri().path();
    let (peer, what) = if let Some(id) = pinned(&request) {
        match super::instance_peer(&id) {
            Ok(Some(peer)) => (peer, "this server page's instance"),
            Ok(None) => return answered_here(next.run(request).await),
            Err(message) => {
                return answered_here(
                    api_error(StatusCode::NOT_FOUND, message, vec![]).into_response(),
                );
            }
        }
    } else if let Some(scene_id) = scene_of(path) {
        let peer = match node_of(path) {
            Some(node_id) => super::node_peer(scene_id, node_id).await,
            None => super::scene_peer(scene_id).await,
        };
        match peer {
            Some(peer) => (peer, "the instance running this scene"),
            None => return answered_here(next.run(request).await),
        }
    } else {
        return answered_here(next.run(request).await);
    };
    let uri = request
        .extensions()
        .get::<OriginalUri>()
        .map(|uri| uri.0.clone())
        .unwrap_or_else(|| request.uri().clone());
    match call(&peer, uri, request).await {
        Ok(response) => response,
        Err(err) => answered_here(
            api_error(
                StatusCode::BAD_GATEWAY,
                format!("asking instance {} ({what}) failed", peer.instance_id),
                vec![err.to_string()],
            )
            .into_response(),
        ),
    }
}

/// The instance a server-page request is pinned to, if any.
fn pinned(request: &Request) -> Option<String> {
    if !request.uri().path().starts_with("/server/") {
        return None;
    }
    let id = request
        .headers()
        .get(INSTANCE_HEADER)?
        .to_str()
        .ok()?
        .trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// Names this instance on an answer it gave.
fn answered_here(mut response: Response) -> Response {
    if let Some(id) = super::instance_id()
        && let Ok(value) = axum::http::HeaderValue::from_str(id)
    {
        response.headers_mut().insert(INSTANCE_HEADER, value);
    }
    response
}

/// Another instance: its id and internal address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pub instance_id: String,
    pub address: (String, u16),
}

/// Sends `request` (to `uri`, `/api/…`) to `peer` and returns its answer,
/// whose body streams from `peer` as it comes.
pub(crate) async fn call(
    peer: &Peer,
    uri: axum::http::Uri,
    request: Request,
) -> io::Result<Response> {
    let (secret, me) =
        super::internal_identity().ok_or_else(|| io::Error::other("cluster mode isn't running"))?;
    call_as(peer, &secret, &me, uri, request, answer_timeout()).await
}

/// [`call`] as instance `me`, with the cluster `secret`.
async fn call_as(
    peer: &Peer,
    secret: &[u8],
    me: &str,
    uri: axum::http::Uri,
    request: Request,
    answer_within: Duration,
) -> io::Result<Response> {
    let (mut sender, in_flight, last_used) = connection(peer, secret, me).await?;
    let (mut parts, body) = request.into_parts();
    // HTTP/2 names the scheme and authority: the peer's id.
    parts.uri = axum::http::Uri::builder()
        .scheme("http")
        .authority(peer.instance_id.as_str())
        .path_and_query(
            uri.path_and_query()
                .map(|p| p.as_str())
                .unwrap_or_else(|| uri.path()),
        )
        .build()
        .map_err(io::Error::other)?;
    for name in &NOT_PASSED {
        parts.headers.remove(name);
    }
    parts.headers.remove(INSTANCE_HEADER);
    parts.headers.remove(CLIENT_HEADER);
    parts.headers.insert(
        VERSION_HEADER,
        axum::http::HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    if let Some(axum::extract::ConnectInfo(client)) = parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        && let Ok(value) = axum::http::HeaderValue::from_str(&client.to_string())
    {
        parts.headers.insert(CLIENT_HEADER, value);
    }
    parts.extensions = Default::default();
    let guard = InFlight::new(in_flight, last_used);
    let response = tokio::time::timeout(
        answer_within,
        sender.send_request(Request::from_parts(parts, body)),
    )
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no answer within {} s", answer_within.as_secs()),
        )
    })?
    .map_err(io::Error::other)?;
    drop(sender);
    let (mut parts, body) = response.into_parts();
    for name in [header::CONNECTION, header::TRANSFER_ENCODING] {
        parts.headers.remove(name);
    }
    // The request counts as in flight until its answer's body is over.
    let body = Body::new(http_body_util::BodyExt::map_frame(body, move |frame| {
        let _ = &guard;
        frame
    }));
    Ok(Response::from_parts(parts, body))
}

/// A request in flight on a connection; done when dropped.
struct InFlight {
    count: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
}

impl InFlight {
    fn new(count: Arc<AtomicUsize>, last_used: Arc<Mutex<Instant>>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self { count, last_used }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        *self.last_used.lock() = Instant::now();
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The connection to `peer` (opened now when there's none, or it closed):
/// a sender of requests, its in-flight count and last use.
async fn connection(
    peer: &Peer,
    secret: &[u8],
    me: &str,
) -> io::Result<(
    hyper::client::conn::http2::SendRequest<Body>,
    Arc<AtomicUsize>,
    Arc<Mutex<Instant>>,
)> {
    let key: PeerKey = (
        peer.instance_id.clone(),
        peer.address.0.clone(),
        peer.address.1,
        me.to_string(),
    );
    let slot = CONNECTIONS.lock().entry(key.clone()).or_default().clone();
    let mut held = slot.lock().await;
    if let Some(c) = held.as_ref()
        && !c.sender.is_closed()
    {
        *c.last_used.lock() = Instant::now();
        return Ok((c.sender.clone(), c.in_flight.clone(), c.last_used.clone()));
    }
    let connect = proxy::connect(
        (peer.address.0.as_str(), peer.address.1),
        &peer.instance_id,
        secret,
        me,
        &proxy::Purpose::Http,
    );
    let (stream, keys) = tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .map_err(|_| io::Error::other("no answer in time"))??;
    let (client_side, relay_side) = tokio::io::duplex(2 * MAX_PLAIN);
    tokio::spawn(relay(relay_side, stream, keys));
    let (sender, connection) =
        hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
            .timer(hyper_util::rt::TokioTimer::new())
            .initial_stream_window_size(STREAM_WINDOW)
            .initial_connection_window_size(CONNECTION_WINDOW)
            .keep_alive_interval(IDLE_CHECK)
            .keep_alive_timeout(CONNECT_TIMEOUT)
            .handshake(TokioIo::new(client_side))
            .await
            .map_err(io::Error::other)?;
    // Runs until every sender is gone and its streams are over.
    let instance = peer.instance_id.clone();
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            log::debug!("Cluster mode: the connection to {instance} ended: {err}");
        }
    });
    let c = Connection {
        sender: sender.clone(),
        in_flight: Arc::new(AtomicUsize::new(0)),
        last_used: Arc::new(Mutex::new(Instant::now())),
    };
    let found = (sender, c.in_flight.clone(), c.last_used.clone());
    *held = Some(c);
    drop(held);
    tokio::spawn(close_when_idle(key, slot));
    Ok(found)
}

/// Drops the connection in `slot` once it's had no request for [`IDLE`]
/// (or it closed).
async fn close_when_idle(key: PeerKey, slot: Slot) {
    loop {
        tokio::time::sleep(IDLE_CHECK).await;
        let mut held = slot.lock().await;
        let done = match held.as_ref() {
            None => true,
            Some(c) => {
                c.sender.is_closed()
                    || (c.in_flight.load(Ordering::Relaxed) == 0
                        && c.last_used.lock().elapsed() >= IDLE)
            }
        };
        if done {
            *held = None;
            drop(held);
            let mut all = CONNECTIONS.lock();
            if all.get(&key).is_some_and(|s| Arc::ptr_eq(s, &slot)) {
                all.remove(&key);
            }
            return;
        }
    }
}

/// The largest JSON answer [`get_json`] reads.
const MAX_JSON: usize = 16 * 1024 * 1024;

/// `GET path` (`/api/…`) on `peer`: the status and the JSON answer.
pub(crate) async fn get_json(
    peer: &Peer,
    path: &str,
) -> io::Result<(StatusCode, serde_json::Value)> {
    call_json(peer, axum::http::Method::GET, path).await
}

/// A bodiless call by `method` whose answer is JSON.
pub(crate) async fn call_json(
    peer: &Peer,
    method: axum::http::Method,
    path: &str,
) -> io::Result<(StatusCode, serde_json::Value)> {
    let uri: axum::http::Uri = path.parse().map_err(io::Error::other)?;
    let request = Request::builder()
        .method(method)
        .uri(uri.clone())
        .header(header::ACCEPT, "application/json")
        .body(Body::empty())
        .map_err(io::Error::other)?;
    let response = call(peer, uri, request).await?;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), MAX_JSON)
        .await
        .map_err(io::Error::other)?;
    let value = serde_json::from_slice(&body).map_err(io::Error::other)?;
    Ok((status, value))
}

/// Sealed records ↔ the plain HTTP side, until either ends.
async fn relay(plain: tokio::io::DuplexStream, sealed: TcpStream, keys: Keys) {
    let (plain_in, plain_out) = tokio::io::split(plain);
    let (sealed_in, sealed_out) = sealed.into_split();
    if let Err(err) = proxy::relay(plain_in, plain_out, sealed_in, sealed_out, keys).await {
        log::debug!("Cluster mode: a forwarded request's channel ended: {err}");
    }
}

/// Serves the requests instance `them` sends over `stream` (HTTP/2, a
/// stream each) with the API routes, until it closes the connection.
pub(crate) async fn serve(stream: TcpStream, keys: Keys, them: &str) -> io::Result<()> {
    let router = ROUTER
        .get()
        .cloned()
        .ok_or_else(|| io::Error::other("this instance serves no API routes"))?;
    let (api_side, relay_side) = tokio::io::duplex(2 * MAX_PLAIN);
    let them = them.to_string();
    let service = hyper::service::service_fn(move |mut request: hyper::Request<_>| {
        let router = router.clone();
        let version = request
            .headers_mut()
            .remove(VERSION_HEADER)
            .and_then(|v| v.to_str().ok().map(str::to_string));
        request.extensions_mut().insert(Forwarded {
            by: them.clone(),
            version,
        });
        // The caller as the asking instance saw it (handlers that check it,
        // e.g. a restart's key, count it); never a loopback stand-in.
        let client = request
            .headers_mut()
            .remove(CLIENT_HEADER)
            .and_then(|v| v.to_str().ok()?.parse::<std::net::SocketAddr>().ok())
            .unwrap_or_else(|| std::net::SocketAddr::from(([0, 0, 0, 0], 0)));
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(client));
        async move { router.oneshot(request).await }
    });
    let serving = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
        .initial_stream_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .serve_connection(TokioIo::new(api_side), service);
    let (served, ()) = tokio::join!(serving, relay(relay_side, stream, keys));
    served.map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use futures_util::StreamExt;
    use tokio::net::TcpListener;

    const SECRET: &[u8] = b"a cluster secret, long enough";

    /// The routes instance `b` serves (one router per process: every test
    /// sets the same).
    fn test_router() -> Router {
        Router::new().route(
        "/api/count/{n}",
        get(
            |axum::extract::Path(n): axum::extract::Path<u32>, request: Request| async move {
                let forwarded = request.extensions().get::<Forwarded>().map(|f| {
                    assert_eq!(f.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
                    f.by.clone()
                });
                let headers = request.headers();
                assert!(headers.get(header::AUTHORIZATION).is_none());
                assert!(headers.get(header::COOKIE).is_none());
                assert_eq!(headers.get("x-kept").unwrap(), "yes");
                let by = forwarded.unwrap_or_default();
                let chunks = futures_util::stream::iter(0..200u32).then(move |i| {
                    let by = by.clone();
                    async move {
                        if i % 50 == 0 {
                            tokio::task::yield_now().await;
                        }
                        Ok::<_, std::convert::Infallible>(format!("{by}:{n}:{i}\n"))
                    }
                });
                Body::from_stream(chunks)
            },
        ),
    )
        .route(
            "/api/hang",
            get(std::future::pending::<&'static str>),
        )
        .route(
            "/api/client",
            get(|request: Request| async move {
                request
                    .extensions()
                    .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                    .map(|c| c.0.to_string())
                    .unwrap_or_default()
            }),
        )
    }

    /// Instance `b` answering internal connections with `ROUTER`.
    async fn answering() -> Peer {
        answering_counted().await.0
    }

    /// [`answering`], counting the connections it takes.
    async fn answering_counted() -> (Peer, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = Arc::new(AtomicUsize::new(0));
        let counted = taken.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let (mut keys, them) = proxy::answer_handshake(&mut stream, SECRET, "b")
                        .await
                        .unwrap();
                    let Ok(Some(purpose)) = keys.open.receive(&mut stream).await else {
                        return;
                    };
                    let purpose: proxy::Purpose = serde_json::from_slice(&purpose).unwrap();
                    assert_eq!(purpose, proxy::Purpose::Http);
                    serve(stream, keys, &them).await.unwrap();
                });
            }
        });
        (
            Peer {
                instance_id: "b".into(),
                address: ("127.0.0.1".into(), port),
            },
            taken,
        )
    }

    /// Requests at once, each a stream of its own on one connection: every
    /// answer comes back whole, never mixed with another's; the answering
    /// side sees them forwarded, without credentials.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_streams_stay_apart() {
        set_router(test_router());
        let (peer, connections) = answering_counted().await;
        let calls = (0..20u32).map(|n| {
            let peer = peer.clone();
            async move {
                let uri: axum::http::Uri = format!("/api/count/{n}").parse().unwrap();
                let request = Request::builder()
                    .uri("/count/ignored")
                    .header(header::AUTHORIZATION, "Bearer a secret key")
                    .header(header::COOKIE, "flwrs_session=x")
                    .header("x-kept", "yes")
                    .body(Body::empty())
                    .unwrap();
                let response = call_as(&peer, SECRET, "a", uri, request, ANSWER_TIMEOUT)
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let expected: String = (0..200).map(|i| format!("a:{n}:{i}\n")).collect();
                assert_eq!(String::from_utf8(body.to_vec()).unwrap(), expected);
            }
        });
        futures_util::future::join_all(calls).await;
        assert_eq!(
            connections.load(Ordering::Relaxed),
            1,
            "one connection, shared"
        );
    }

    /// The caller's address goes along (a restart's key check counts it),
    /// and the asker's own claim of it is never taken; without one, the
    /// answering side never assumes loopback.
    #[tokio::test]
    async fn the_callers_address_goes_along() {
        set_router(test_router());
        let peer = answering().await;
        let ask = |client: Option<&str>, claimed: Option<&str>| {
            let peer = peer.clone();
            let client = client.map(|c| c.parse::<std::net::SocketAddr>().unwrap());
            let claimed = claimed.map(str::to_string);
            async move {
                let mut request = Request::builder().uri("/client");
                if let Some(claimed) = claimed {
                    request = request.header(CLIENT_HEADER, claimed);
                }
                let mut request = request.body(Body::empty()).unwrap();
                if let Some(client) = client {
                    request
                        .extensions_mut()
                        .insert(axum::extract::ConnectInfo(client));
                }
                let uri: axum::http::Uri = "/api/client".parse().unwrap();
                let response = call_as(&peer, SECRET, "a", uri, request, ANSWER_TIMEOUT)
                    .await
                    .unwrap();
                let body = axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap();
                String::from_utf8(body.to_vec()).unwrap()
            }
        };
        assert_eq!(ask(Some("192.0.2.7:4321"), None).await, "192.0.2.7:4321");
        assert_eq!(
            ask(Some("192.0.2.7:4321"), Some("127.0.0.1:1")).await,
            "192.0.2.7:4321"
        );
        assert_eq!(ask(None, Some("127.0.0.1:1")).await, "0.0.0.0:0");
    }

    /// Only server-page requests are pinned, by a non-empty header.
    #[test]
    fn only_server_page_requests_are_pinned() {
        let request = |path: &str, id: &str| {
            Request::builder()
                .uri(path)
                .header(INSTANCE_HEADER, id)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(pinned(&request("/server/config", "b")), Some("b".into()));
        assert_eq!(
            pinned(&request("/server/capabilities", " b ")),
            Some("b".into())
        );
        assert_eq!(pinned(&request("/server/info", "")), None);
        assert_eq!(pinned(&request("/scenes", "b")), None);
        assert_eq!(pinned(&request("/plugins", "b")), None);
    }

    /// An instance that never starts its answer fails the call in time.
    #[tokio::test]
    async fn an_answer_that_never_starts_times_out() {
        set_router(test_router());
        let peer = answering().await;
        let request = Request::builder().body(Body::empty()).unwrap();
        let uri: axum::http::Uri = "/api/hang".parse().unwrap();
        let answer = tokio::time::timeout(
            Duration::from_secs(10),
            call_as(&peer, SECRET, "a", uri, request, Duration::from_millis(300)),
        )
        .await
        .expect("the call's own deadline ends it");
        let err = answer.expect_err("no answer");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
    }

    /// An instance without the secret gets nowhere.
    #[tokio::test]
    async fn another_secret_is_refused() {
        let peer = answering().await;
        let request = Request::builder().body(Body::empty()).unwrap();
        let uri: axum::http::Uri = "/api/count/1".parse().unwrap();
        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            call_as(
                &peer,
                b"another secret, long enough",
                "a",
                uri,
                request,
                ANSWER_TIMEOUT,
            ),
        )
        .await
        .unwrap();
        assert!(answer.is_err());
    }

    #[test]
    fn run_time_scene_routes_are_recognised() {
        for path in [
            "/scenes/by-id/s1/status",
            "/scenes/by-id/s1/spool",
            "/scenes/by-id/s1/events",
            "/scenes/by-id/s1/events/stream",
            "/scenes/by-id/s1/preflight",
            "/scenes/by-id/s1/nodes/by-id/n1/spool",
            "/scenes/by-id/s1/nodes/by-id/n1/inject",
            "/scenes/by-id/s1/nodes/by-id/n1/live",
            "/scenes/by-id/s1/nodes/by-id/n1/live/preview/stream",
            "/scenes/by-id/s1/nodes/by-id/n1/events",
            "/scenes/by-id/s1/nodes/by-id/n1/events/stream",
            "/scenes/by-id/s1/nodes/by-id/n1/logs",
            "/scenes/by-id/s1/nodes/by-id/n1/logs/stream",
            "/scenes/by-id/s1/nodes/by-id/n1/preflight",
        ] {
            assert_eq!(scene_of(path), Some("s1"), "{path}");
            assert_eq!(node_of(path).is_some(), path.contains("/nodes/"), "{path}");
        }
        for path in [
            "/scenes",
            "/scenes/by-id/s1",
            "/scenes/by-id/s1/stream",
            "/scenes/by-id/s1/nodes",
            "/scenes/by-id/s1/nodes/by-id/n1",
            "/scenes/by-id/s1/nodes/by-id/n1/describe",
            "/scenes/by-id/s1/nodes/by-id/n1/uploads",
            "/scenes/by-id/s1/draft",
            "/scenes/by-id/s1/export",
            "/scenes/by-id//status",
            "/plugins/by-id/p/status",
        ] {
            assert_eq!(scene_of(path), None, "{path}");
        }
    }
}
