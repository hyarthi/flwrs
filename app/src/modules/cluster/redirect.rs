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
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::time::Duration;

/// A remote node of an enabled scene, as the hub that runs it expects it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub scene_id: String,
    pub node_id: String,
    pub auth: NodeAuth,
    /// In a partitioned scene: it runs only on the host of slot 0.
    pub one_host: bool,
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
                    one_host: runs_on_one_host(snapshot, n),
                },
            ))
        })
        .collect()
}

/// Whether a partitioned scene runs `node` on one host only.
fn runs_on_one_host(snapshot: &SceneSnapshot, node: &crate::modules::scene::service::Node) -> bool {
    let manifest = snapshot
        .plugins
        .get(&node.plugin_id)
        .and_then(|p| p.parsed_manifest());
    crate::modules::slots::run_of(
        &node.config.partition.clone().unwrap_or_default(),
        &node.node_type,
        &node.plugin_id,
        manifest.as_ref().and_then(|m| m.partitioning),
        &manifest.map(|m| m.filter_keys()).unwrap_or_default(),
    )
    .one_host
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

/// Which instances have a plugin connected for which replicated nodes:
/// instance → (scene, node), from their status reports.
pub(crate) type Connected = BTreeMap<String, BTreeSet<(String, String)>>;

/// The connected replicas the status reports list.
pub(crate) fn connected_of(reports: &[super::backbone::StatusReport]) -> Connected {
    let mut out = Connected::new();
    for r in reports {
        let Some(scenes) = r.report.get("scenes").and_then(|s| s.as_array()) else {
            continue;
        };
        for scene in scenes {
            let Some(id) = scene.get("scene_id").and_then(|v| v.as_str()) else {
                continue;
            };
            for node in scene
                .get("connected_replicas")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|n| n.as_str())
            {
                out.entry(r.instance_id.clone())
                    .or_default()
                    .insert((id.to_string(), node.to_string()));
            }
        }
    }
    out
}

/// Whether several instances may run the assignment's nodes, each expecting
/// a remote plugin of its own.
fn on_several(a: &Assignment) -> bool {
    a.is_cool() || a.hosts.len() > 1
}

/// The instances to send a plugin for `c` to: its scene's owner (the host
/// of slot 0), or for a partitioned scene's node on every host the hosts,
/// for a cool scene's its replicas' instances; of several, those without a
/// plugin for it (a second plugin would only replace the first); never this
/// one.
fn targets_of<'a>(
    c: &Candidate,
    assignments: &'a [Assignment],
    self_id: &str,
    connected: &Connected,
) -> Vec<&'a str> {
    let Some(a) = assignments.iter().find(|a| a.scene_id == c.scene_id) else {
        return vec![];
    };
    if !on_several(a) || (!a.is_cool() && c.one_host) {
        return a
            .instance_id
            .as_deref()
            .filter(|owner| *owner != self_id)
            .into_iter()
            .collect();
    }
    let key = (c.scene_id.clone(), c.node_id.clone());
    let replicas = a
        .replicas
        .iter()
        .find(|r| r.node_id == c.node_id)
        .into_iter()
        .flat_map(|r| r.instances.iter());
    a.hosts
        .iter()
        .map(|h| &h.instance_id)
        .chain(replicas)
        .map(String::as_str)
        .filter(|i| *i != self_id)
        .filter(|i| !connected.get(*i).is_some_and(|set| set.contains(&key)))
        .collect()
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
    connected: &Connected,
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
        .flat_map(|c| {
            targets_of(c, assignments, self_id, connected)
                .into_iter()
                .map(move |owner| (*c, owner))
        })
        .find_map(|(c, owner)| {
            let published = addresses.get(owner)?;
            let reason = format!(
                "node {} of scene {} runs on instance {owner}",
                c.node_id, c.scene_id
            );
            let at = |key: &str| parse_address(published.get(key)?.as_str()?);
            // Redirected when it can be; else (an ingress or load balancer
            // in front of the hubs, or a plugin that doesn't follow
            // redirects) passed through.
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

/// Remote nodes of enabled scenes, per scene: kept up to date by the
/// scenes the change log names (all read again when it can't tell).
struct Index {
    /// Read whole once at least.
    loaded: bool,
    changes: tokio::sync::broadcast::Receiver<super::SceneChange>,
    by_scene: HashMap<String, Vec<(String, Candidate)>>,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            loaded: false,
            changes: super::scene_changes(),
            by_scene: HashMap::new(),
        }
    }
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

    /// Which instances have plugins connected for replicated nodes, by
    /// their overviews (none when they don't come in time: every replica a
    /// candidate then).
    async fn connected(&self) -> Connected {
        match tokio::time::timeout(PROXY_CONNECT, super::status::reports(self.rt)).await {
            Ok(reports) => connected_of(&reports),
            _ => Connected::new(),
        }
    }

    /// The candidates for `instance_id`, the index read again first if
    /// scenes changed since. `None` when the main database didn't answer.
    async fn candidates(&self, instance_id: &str) -> Option<Vec<Candidate>> {
        let scenes = crate::modules::scene::service();
        let mut index = self.index.lock().await;
        // The scenes changed since: `None` = all of them.
        let mut changed: Option<std::collections::BTreeSet<String>> = Some(Default::default());
        loop {
            use tokio::sync::broadcast::error::TryRecvError;
            match index.changes.try_recv() {
                Ok(super::SceneChange::Some(ids)) => {
                    if let Some(c) = &mut changed {
                        c.extend(ids.iter().cloned());
                    }
                }
                Ok(super::SceneChange::All) | Err(TryRecvError::Lagged(_)) => changed = None,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if !index.loaded {
            changed = None;
        }
        let reread: Vec<String> = match changed {
            None => {
                let ids = scenes
                    .enabled_scene_ids()
                    .await
                    .inspect_err(|e| log::warn!("Hub: can't read the enabled scenes: {e}"))
                    .ok()?;
                index.by_scene.clear();
                index.loaded = true;
                ids
            }
            Some(ids) => ids.into_iter().collect(),
        };
        for id in reread {
            index.by_scene.remove(&id);
            // A scene deleted or disabled meanwhile is simply left out.
            let Ok(snapshot) = scenes.snapshot(&id).await else {
                continue;
            };
            if !snapshot.scene.enabled {
                continue;
            }
            let found = candidates_of(&snapshot, self.tls_available);
            if !found.is_empty() {
                index.by_scene.insert(id, found);
            }
        }
        Some(
            index
                .by_scene
                .values()
                .flatten()
                .filter(|(instance, _)| instance == instance_id)
                .map(|(_, c)| c.clone())
                .collect(),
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
        let assignments = self.rt.assignments();
        let connected = if candidates.iter().any(|c| {
            assignments
                .iter()
                .any(|a| a.scene_id == c.scene_id && on_several(a))
        }) {
            self.connected().await
        } else {
            Connected::new()
        };
        choose(
            &candidates,
            init,
            transport,
            &assignments,
            &self.rt.settings().instance_id,
            &self.rt.view().addresses,
            &connected,
        )
    }

    async fn locate_replica(
        &self,
        init: &InitInfo,
        transport: &Transport,
        scene_id: &str,
        node_id: &str,
    ) -> Located {
        let Some(candidates) = self.candidates(&init.instance_id).await else {
            return Located::Later("the main database didn't answer".into());
        };
        let candidates: Vec<Candidate> = candidates
            .into_iter()
            .filter(|c| c.scene_id == scene_id && c.node_id == node_id)
            .collect();
        match choose(
            &candidates,
            init,
            transport,
            &self.rt.assignments(),
            &self.rt.settings().instance_id,
            &self.rt.view().addresses,
            &self.connected().await,
        ) {
            Located::Unknown => Located::Later("no other replica".into()),
            other => other,
        }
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
    let purpose = proxy::Purpose::Plugin(open);
    let connect = proxy::connect(
        (to.address.0.as_str(), to.address.1),
        &to.instance_id,
        secret,
        me,
        &purpose,
    );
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
            ..Default::default()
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
            one_host: false,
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

    /// A cool scene's row: `node`'s replicas on `instances`.
    fn cool(scene: &str, node: &str, instances: &[&str]) -> Assignment {
        Assignment {
            scene_id: scene.into(),
            instance_id: instances.first().map(|i| i.to_string()),
            replicas: vec![crate::modules::cool::NodeReplicas {
                node_id: node.into(),
                instances: instances.iter().map(|i| i.to_string()).collect(),
                partitions: vec![],
                single: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_partitioned_scenes_plugins_go_to_hosts_without_one() {
        let init = init_with("rid", "secret");
        let row = Assignment {
            hosts: ["me", "a", "c"]
                .iter()
                .enumerate()
                .map(|(i, id)| crate::modules::slots::HostSlots {
                    instance_id: id.to_string(),
                    slots: vec![serde_json::from_value(json!([i, i + 1])).expect("a slot range")],
                })
                .collect(),
            ..assignment("s1", Some("c"))
        };
        let on = |one_host: bool, me: &str, busy: &[&str]| {
            let connected: Connected = busy
                .iter()
                .map(|i| {
                    (
                        i.to_string(),
                        BTreeSet::from([("s1".to_string(), "s1-node".to_string())]),
                    )
                })
                .collect();
            let candidate = Candidate {
                one_host,
                ..token("s1", "secret", false)
            };
            choose(
                &[candidate],
                &init,
                &PLAIN,
                std::slice::from_ref(&row),
                me,
                &addresses(),
                &connected,
            )
        };
        // Every host runs the node: one that has no plugin for it yet.
        assert_eq!(
            sent(on(false, "me", &["me"])).hubs,
            [("10.0.0.1".to_string(), 7400)]
        );
        assert_eq!(passed(on(false, "me", &["me", "a"])).instance_id, "c");
        assert!(matches!(
            on(false, "me", &["me", "a", "c"]),
            Located::Later(_)
        ));
        // Reached through an instance that isn't a host.
        assert_eq!(passed(on(false, "b", &["me", "a"])).instance_id, "c");
        // A node on one host only: that of slot 0, whoever is connected.
        assert_eq!(passed(on(true, "me", &[])).instance_id, "c");
        assert!(matches!(on(true, "c", &[]), Located::Later(_)));
    }

    #[test]
    fn replicas_go_where_none_is_connected_redirected_or_passed_through() {
        let init = init_with("rid", "secret");
        let candidates = [token("s1", "secret", false)];
        let rows = [cool("s1", "s1-node", &["me", "a", "c"])];
        let busy = |on: &[&str]| -> Connected {
            on.iter()
                .map(|i| {
                    (
                        i.to_string(),
                        BTreeSet::from([("s1".to_string(), "s1-node".to_string())]),
                    )
                })
                .collect()
        };
        // The first free replica elsewhere: a takes redirects.
        let got = sent(choose(
            &candidates,
            &init,
            &PLAIN,
            &rows,
            "me",
            &addresses(),
            &busy(&["me"]),
        ));
        assert_eq!(got.hubs, [("10.0.0.1".to_string(), 7400)]);
        // a has one: c, which takes no redirects (an ingress in front of
        // it): passed through.
        let got = passed(choose(
            &candidates,
            &init,
            &PLAIN,
            &rows,
            "me",
            &addresses(),
            &busy(&["me", "a"]),
        ));
        assert_eq!(got.instance_id, "c");
        assert_eq!(got.address, ("10.0.0.3".to_string(), 7402));
        // A plugin that doesn't follow redirects: passed through to a.
        let mut plain = init_with("rid", "secret");
        plain.capabilities.clear();
        let got = passed(choose(
            &candidates,
            &plain,
            &PLAIN,
            &rows,
            "me",
            &addresses(),
            &busy(&["me"]),
        ));
        assert_eq!(got.instance_id, "a");
        // Every replica has one: later.
        assert!(matches!(
            choose(
                &candidates,
                &init,
                &PLAIN,
                &rows,
                "me",
                &addresses(),
                &busy(&["me", "a", "c"]),
            ),
            Located::Later(_)
        ));
        // Reported connections are read from the status reports.
        let report = super::super::backbone::StatusReport {
            instance_id: "a".into(),
            incarnation: "i".into(),
            report: json!({"scenes": [{"scene_id": "s1", "connected_replicas": ["s1-node"]}]}),
            age_ms: 0,
            time_ms: 0,
        };
        assert_eq!(connected_of(&[report]), busy(&["a"]));
    }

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
            &Connected::new(),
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
            &Connected::new(),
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
            &Connected::new(),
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
            &Connected::new(),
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
                &addresses(),
                &Connected::new()
            ),
            Located::Unknown
        );
        // A node that requires TLS isn't found over plain TCP.
        let candidates = [token("s1", "secret", true)];
        let init = init_with("rid", "secret");
        assert_eq!(
            choose(
                &candidates,
                &init,
                &PLAIN,
                &assignments,
                "me",
                &addresses(),
                &Connected::new()
            ),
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
                &addresses(),
                &Connected::new()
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
                &addresses(),
                &Connected::new()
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
            &Connected::new(),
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
            &Connected::new(),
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
                    choose(
                        &candidates,
                        &init,
                        &PLAIN,
                        &assignments,
                        "me",
                        &addresses(),
                        &Connected::new()
                    ),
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
            &Connected::new(),
        ));
        assert_eq!(got.hubs[0].0, "fd00::2");
    }
}
