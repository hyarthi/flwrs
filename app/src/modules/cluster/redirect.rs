//! Remote plugins that connect to an instance whose hub doesn't run their
//! node: the hub asks [`ClusterRedirector`] where the node's scene runs. A
//! plugin that offered `REDIRECT` is sent there (`Shutdown.redirect`);
//! any other has its connection passed through ([`super::proxy`]).
//!
//! An instance with `[cluster.remote_plugins] redirect = false` (behind a
//! shared address, e.g. an ingress) publishes no redirect address, so no
//! plugin is sent to it: its nodes' plugins are proxied to it instead.
//!
//! Only a plugin whose credentials match the node's (as the owner's hub
//! will check them) learns where it runs; anything else is refused as an
//! unknown instance, as before. Nodes are indexed by instance id from the
//! enabled scenes, read again when scenes change (here or elsewhere: the
//! change feed bumps the scene service's counter).

use super::backbone::Assignment;
use super::proxy;
use super::runtime::Runtime;
use crate::modules::hub::wire::InitInfo;
use crate::modules::hub::{
    BoxedReader, BoxedWriter, Located, NodeAuth, Proxy, Redirect, Redirector, Transport,
    credentials_match_auth,
};
use crate::modules::node_config::{EffectiveAuth, LaunchMode};
use crate::modules::scene::service::SceneSnapshot;
use flwrs_plugin::schema::protocol::capability::Enum as Capability;
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::time::Duration;

/// A remote node of an enabled scene, as the hub that runs it expects it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub scene_id: String,
    pub node_id: String,
    pub auth: NodeAuth,
}

/// The remote nodes of a scene, by instance id. Nodes whose credentials
/// aren't complete (a token node without a token) are left out: no plugin
/// could connect as them.
pub(crate) fn candidates_of(
    snapshot: &SceneSnapshot,
    tls_available: bool,
) -> Vec<(String, Candidate)> {
    let defaults = &snapshot.scene.defaults;
    snapshot
        .nodes
        .iter()
        .filter(|n| n.config.launch == LaunchMode::Remote)
        .filter_map(|n| {
            let auth = match n.config.effective_auth(defaults, tls_available) {
                EffectiveAuth::Token { require_tls } => NodeAuth::Token {
                    token: n.config.token.clone().filter(|t| !t.is_empty())?,
                    require_tls,
                },
                EffectiveAuth::Mtls { pin } => NodeAuth::Mtls { pin },
            };
            Some((
                n.config.instance_id(&n.id).to_string(),
                Candidate {
                    scene_id: n.scene_id.clone(),
                    node_id: n.id.clone(),
                    auth,
                },
            ))
        })
        .collect()
}

/// `host:port` or `[v6]:port` → (host without brackets, port).
pub(crate) fn parse_address(address: &str) -> Option<(String, u16)> {
    let (host, port) = address.rsplit_once(':')?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let port = port.parse().ok().filter(|p| *p > 0)?;
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// Where to send the plugin. Among the candidates its credentials match,
/// the first whose scene is assigned to another live instance: a plugin
/// that follows redirects is sent there if that instance takes redirects
/// for the transport it used (its published `redirect_tls` over TLS, else
/// `redirect`; none with `[cluster.remote_plugins] redirect = false`);
/// otherwise its connection is passed through to the instance's `internal`
/// address. `Later` when its credentials match but none is (its scene
/// assigned here and starting, or nowhere); `Unknown` when they match
/// none.
pub(crate) fn choose(
    candidates: &[Candidate],
    init: &InitInfo,
    transport: &Transport,
    assignments: &[Assignment],
    self_id: &str,
    addresses: &BTreeMap<String, serde_json::Value>,
) -> Located {
    let key = if transport.tls {
        "redirect_tls"
    } else {
        "redirect"
    };
    let matching: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| credentials_match_auth(&c.auth, &init.instance_id, init, transport))
        .collect();
    let Some(first) = matching.first() else {
        return Located::Unknown;
    };
    let follows = init.capabilities.contains(&Capability::Redirect);
    matching
        .iter()
        .find_map(|c| {
            let owner = assignments
                .iter()
                .find(|a| a.scene_id == c.scene_id)?
                .instance_id
                .as_deref()
                .filter(|owner| *owner != self_id)?;
            let published = addresses.get(owner)?;
            let reason = format!(
                "node {} of scene {} runs on instance {owner}",
                c.node_id, c.scene_id
            );
            let at = |key: &str| parse_address(published.get(key)?.as_str()?);
            if follows && let Some(hub) = at(key) {
                return Some(Located::Redirect(Redirect {
                    hubs: vec![hub],
                    reason,
                }));
            }
            Some(Located::Proxy(Proxy {
                instance_id: owner.to_string(),
                address: at("internal")?,
                reason,
            }))
        })
        .unwrap_or_else(|| {
            Located::Later(format!(
                "scene {} runs nowhere a plugin can be sent to now",
                first.scene_id
            ))
        })
}

/// The index of remote nodes, as of a scene service change counter.
#[derive(Default)]
struct Index {
    version: Option<u64>,
    by_instance: HashMap<String, Vec<Candidate>>,
}

/// The hub's [`Redirector`] in cluster mode.
pub(crate) struct ClusterRedirector {
    rt: &'static Runtime,
    tls_available: bool,
    index: tokio::sync::Mutex<Index>,
}

impl ClusterRedirector {
    pub(crate) fn new(rt: &'static Runtime, tls_available: bool) -> Self {
        Self {
            rt,
            tls_available,
            index: tokio::sync::Mutex::new(Index::default()),
        }
    }

    /// The candidates for `instance_id`, the index read again first if
    /// scenes changed since. `None` when the main database didn't answer.
    async fn candidates(&self, instance_id: &str) -> Option<Vec<Candidate>> {
        let scenes = crate::modules::scene::service();
        let mut index = self.index.lock().await;
        let version = *scenes.changes().borrow();
        if index.version != Some(version) {
            let mut by_instance: HashMap<String, Vec<Candidate>> = HashMap::new();
            let ids = scenes
                .enabled_scene_ids()
                .await
                .inspect_err(|e| log::warn!("Hub: can't read the enabled scenes: {e}"))
                .ok()?;
            for id in ids {
                // A scene deleted meanwhile is simply left out.
                let Ok(snapshot) = scenes.snapshot(&id).await else {
                    continue;
                };
                for (instance, candidate) in candidates_of(&snapshot, self.tls_available) {
                    by_instance.entry(instance).or_default().push(candidate);
                }
            }
            *index = Index {
                version: Some(version),
                by_instance,
            };
        }
        Some(
            index
                .by_instance
                .get(instance_id)
                .cloned()
                .unwrap_or_default(),
        )
    }
}

#[async_trait::async_trait]
impl Redirector for ClusterRedirector {
    async fn locate(&self, init: &InitInfo, transport: &Transport) -> Located {
        // Without the main database nothing can be told: closed, so the
        // plugin comes back (rather than stops, as a refusal would make it).
        let Some(candidates) = self.candidates(&init.instance_id).await else {
            return Located::Later("the main database didn't answer".into());
        };
        if candidates.is_empty() {
            return Located::Unknown;
        }
        choose(
            &candidates,
            init,
            transport,
            &self.rt.assignments(),
            &self.rt.settings().instance_id,
            &self.rt.view().addresses,
        )
    }

    async fn proxy(
        &self,
        to: Proxy,
        initialize: Vec<u8>,
        transport: Transport,
        peer: SocketAddr,
        reader: BoxedReader,
        writer: BoxedWriter,
    ) {
        let settings = self.rt.settings();
        if let Err(err) = pass_through(
            &to,
            &settings.secret,
            &settings.instance_id,
            proxy::Open::new(peer, &transport, &initialize),
            reader,
            writer,
        )
        .await
        {
            log::warn!(
                "Hub: the connection of plugin {peer} passed through to instance {} ended: {err}",
                to.instance_id
            );
        }
    }
}

/// How long the instance that runs a node may take to answer.
const PROXY_CONNECT: Duration = Duration::from_secs(5);

/// Passes a plugin's connection through to `to`, until either side ends.
async fn pass_through(
    to: &Proxy,
    secret: &[u8],
    me: &str,
    open: proxy::Open,
    reader: BoxedReader,
    mut writer: BoxedWriter,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let connect = async {
        let mut stream =
            tokio::net::TcpStream::connect((to.address.0.as_str(), to.address.1)).await?;
        stream.set_nodelay(true)?;
        let (mut keys, them) = proxy::open_handshake(&mut stream, secret, me).await?;
        if them != to.instance_id {
            return Err(std::io::Error::other(format!(
                "instance {them} answered at {}:{}, not {}",
                to.address.0, to.address.1, to.instance_id
            )));
        }
        let open = serde_json::to_vec(&open).map_err(std::io::Error::other)?;
        keys.seal.send(&mut stream, &open).await?;
        Ok((stream, keys))
    };
    let (stream, keys) = match tokio::time::timeout(PROXY_CONNECT, connect).await {
        Ok(Ok(connected)) => connected,
        // The plugin is closed without a word: it comes back.
        Ok(Err(err)) => {
            let _ = writer.shutdown().await;
            return Err(err);
        }
        Err(_) => {
            let _ = writer.shutdown().await;
            return Err(std::io::Error::other("no answer in time"));
        }
    };
    let (from_owner, to_owner) = stream.into_split();
    proxy::relay(reader, writer, from_owner, to_owner, keys).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::hub::ClientCert;
    use flwrs_plugin::schema::protocol::Initialize;
    use serde_json::json;

    fn sent(located: Located) -> Redirect {
        match located {
            Located::Redirect(redirect) => redirect,
            other => panic!("not redirected: {other:?}"),
        }
    }

    /// A plugin following redirects.
    fn init_with(instance_id: &str, token: &str) -> InitInfo {
        InitInfo::from(Initialize {
            instance_id: instance_id.into(),
            token: token.into(),
            capabilities: vec![Capability::Redirect as i32],
            ..Default::default()
        })
    }

    fn passed(located: Located) -> Proxy {
        match located {
            Located::Proxy(proxy) => proxy,
            other => panic!("not passed through: {other:?}"),
        }
    }

    fn cert(sha256: &str, names: &[&str], ca_verified: bool) -> ClientCert {
        ClientCert {
            sha256: sha256.into(),
            names: names.iter().map(|n| n.to_string()).collect(),
            ca_verified,
        }
    }

    fn assignment(scene: &str, owner: Option<&str>) -> Assignment {
        Assignment {
            scene_id: scene.into(),
            instance_id: owner.map(Into::into),
            problem: None,
            assign_time: None,
        }
    }

    fn token(scene: &str, token: &str, require_tls: bool) -> Candidate {
        Candidate {
            scene_id: scene.into(),
            node_id: format!("{scene}-node"),
            auth: NodeAuth::Token {
                token: token.into(),
                require_tls,
            },
        }
    }

    fn addresses() -> BTreeMap<String, serde_json::Value> {
        BTreeMap::from([
            (
                "a".to_string(),
                json!({"internal": "10.0.0.1:7402", "hub": "10.0.0.1:7400", "redirect": "10.0.0.1:7400", "redirect_tls": "10.0.0.1:7401"}),
            ),
            (
                "b".to_string(),
                json!({"internal": "[fd00::2]:7402", "hub": "[fd00::2]:7400", "redirect": "[fd00::2]:7400"}),
            ),
            // Takes no redirects ([cluster.remote_plugins] redirect = false).
            (
                "c".to_string(),
                json!({"internal": "10.0.0.3:7402", "hub": "10.0.0.3:7400"}),
            ),
        ])
    }

    const PLAIN: Transport = Transport {
        tls: false,
        client_cert: None,
        via: None,
    };

    #[test]
    fn addresses_parse_with_and_without_brackets() {
        assert_eq!(
            parse_address("10.0.0.1:7400"),
            Some(("10.0.0.1".into(), 7400))
        );
        assert_eq!(parse_address("[fd00::2]:1"), Some(("fd00::2".into(), 1)));
        assert_eq!(parse_address("host:0"), None);
        assert_eq!(parse_address("host"), None);
        assert_eq!(parse_address(":7400"), None);
    }

    #[test]
    fn the_plugin_is_sent_to_its_scenes_owner_by_its_transport() {
        let init = init_with("rid", "secret");
        let candidates = [token("s1", "secret", false)];
        let got = sent(choose(
            &candidates,
            &init,
            &PLAIN,
            &[assignment("s1", Some("a"))],
            "me",
            &addresses(),
        ));
        assert_eq!(got.hubs, [("10.0.0.1".to_string(), 7400)]);
        assert!(got.reason.contains("instance a"), "{}", got.reason);

        let tls = Transport {
            tls: true,
            client_cert: None,
            via: None,
        };
        let got = sent(choose(
            &candidates,
            &init,
            &tls,
            &[assignment("s1", Some("a"))],
            "me",
            &addresses(),
        ));
        assert_eq!(got.hubs[0].1, 7401);
        // b has no TLS listener: a TLS plugin is passed through.
        let got = passed(choose(
            &candidates,
            &init,
            &tls,
            &[assignment("s1", Some("b"))],
            "me",
            &addresses(),
        ));
        assert_eq!(
            (got.instance_id.as_str(), got.address),
            ("b", ("fd00::2".to_string(), 7402))
        );
        let got = sent(choose(
            &candidates,
            &init,
            &PLAIN,
            &[assignment("s1", Some("b"))],
            "me",
            &addresses(),
        ));
        assert_eq!(got.hubs, [("fd00::2".to_string(), 7400)]);
    }

    #[test]
    fn nothing_is_told_without_the_right_credentials() {
        let assignments = [assignment("s1", Some("a"))];
        let candidates = [token("s1", "secret", false)];
        let wrong = init_with("rid", "guess");
        assert_eq!(
            choose(
                &candidates,
                &wrong,
                &PLAIN,
                &assignments,
                "me",
                &addresses()
            ),
            Located::Unknown
        );
        // A node that requires TLS isn't found over plain TCP.
        let candidates = [token("s1", "secret", true)];
        let init = init_with("rid", "secret");
        assert_eq!(
            choose(&candidates, &init, &PLAIN, &assignments, "me", &addresses()),
            Located::Unknown
        );
        // mTLS: the pinned certificate only.
        let candidates = [Candidate {
            auth: NodeAuth::Mtls {
                pin: Some("ab".repeat(32)),
            },
            ..token("s1", "", false)
        }];
        let with = |sha: &str| Transport {
            tls: true,
            client_cert: Some(cert(sha, &[], false)),
            via: None,
        };
        let init = init_with("rid", "");
        assert_eq!(
            choose(
                &candidates,
                &init,
                &with(&"cd".repeat(32)),
                &assignments,
                "me",
                &addresses()
            ),
            Located::Unknown
        );
        assert!(matches!(
            choose(
                &candidates,
                &init,
                &with(&"ab".repeat(32)),
                &assignments,
                "me",
                &addresses()
            ),
            Located::Redirect(_)
        ));
    }

    #[test]
    fn plugins_are_passed_through_where_they_cant_be_sent() {
        let candidates = [token("s1", "secret", false)];
        // To an instance taking no redirects.
        let got = passed(choose(
            &candidates,
            &init_with("rid", "secret"),
            &PLAIN,
            &[assignment("s1", Some("c"))],
            "me",
            &addresses(),
        ));
        assert_eq!(got.address, ("10.0.0.3".to_string(), 7402));
        assert!(got.reason.contains("instance c"), "{}", got.reason);
        // A plugin that doesn't follow redirects.
        let without = InitInfo::from(Initialize {
            instance_id: "rid".into(),
            token: "secret".into(),
            ..Default::default()
        });
        let got = passed(choose(
            &candidates,
            &without,
            &PLAIN,
            &[assignment("s1", Some("a"))],
            "me",
            &addresses(),
        ));
        assert_eq!(got.address, ("10.0.0.1".to_string(), 7402));
    }

    #[test]
    fn nodes_assigned_here_or_nowhere_are_not_sent_anywhere() {
        let init = init_with("rid", "secret");
        let candidates = [token("s1", "secret", false)];
        for assignments in [
            vec![],
            vec![assignment("s1", None)],
            vec![assignment("s1", Some("me"))],
            vec![assignment("s1", Some("gone"))],
        ] {
            // Known, so closed for now (it comes back), not refused.
            assert!(
                matches!(
                    choose(&candidates, &init, &PLAIN, &assignments, "me", &addresses()),
                    Located::Later(_)
                ),
                "{assignments:?}"
            );
        }
    }

    #[test]
    fn the_credentials_pick_among_nodes_sharing_an_instance_id() {
        let init = init_with("rid", "two");
        let candidates = [token("s1", "one", false), token("s2", "two", false)];
        let got = sent(choose(
            &candidates,
            &init,
            &PLAIN,
            &[assignment("s1", Some("a")), assignment("s2", Some("b"))],
            "me",
            &addresses(),
        ));
        assert_eq!(got.hubs[0].0, "fd00::2");
    }
}
