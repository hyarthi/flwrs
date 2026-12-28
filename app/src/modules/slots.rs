//! Slots: how a scene's events are split between the instances running it.
//!
//! Every scene has slots, `0..slots`. A scene without `partitioning` has one
//! slot and runs on one instance, as a single server runs it. A partitioned
//! scene's events are hashed into its slots on a key, and its slots are
//! spread over its hosts: each host runs every node of the scene for the
//! slots it holds. Who holds which slots is the assigner's slot map
//! (`Assignment.hosts`); an instance proves it holds a range by its lease
//! (`scene/<id>/<from>-<to>`).

#![cfg_attr(
    not(feature = "cluster"),
    allow(dead_code, reason = "slot maps are the assigner's (cluster mode)")
)]

use std::collections::BTreeMap;
#[cfg(any(feature = "mapping-template", feature = "mapping-lua"))]
use std::sync::Arc;

use flwrs_types::{path::Path, value::Value};
use std::fmt;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The most slots a scene may have.
pub(crate) const MAX_SLOTS: u32 = 4096;
/// The slots a partitioned scene has unless it says.
pub(crate) const DEFAULT_SLOTS: u32 = 256;
/// The most hosts a partitioned scene may name.
pub(crate) const MAX_HOSTS: u32 = 256;

/// How a scene runs in a cluster. Hot: whole on its hosts, each running
/// every node for its slots. Cool: each node placed on its own, as
/// replicas on several instances sharing the node's queue
/// (`crate::modules::cool`).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SceneMode {
    #[default]
    Hot,
    Cool,
}

/// A scene's partitioning (`defaults.partitioning`).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Partitioning {
    /// How many slots its events are hashed into (1–4096, default 256).
    /// Changing it starts slot state over.
    #[serde(default = "default_slots")]
    pub slots: u32,
    /// How many instances run it at once.
    #[serde(default)]
    pub hosts: Hosts,
}

fn default_slots() -> u32 {
    DEFAULT_SLOTS
}

/// How many instances run a partitioned scene: at least `min` (the scene
/// waits for them) and at most `max` (default: `min`).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Hosts {
    #[serde(default = "one")]
    pub min: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
}

fn one() -> u32 {
    1
}

impl Default for Hosts {
    fn default() -> Self {
        Self { min: 1, max: None }
    }
}

impl Partitioning {
    /// Range checks, as `defaults.partitioning.…` problems.
    pub(crate) fn validate(&self) -> Vec<String> {
        let mut problems = vec![];
        if !(1..=MAX_SLOTS).contains(&self.slots) {
            problems.push(format!(
                "defaults.partitioning.slots: between 1 and {MAX_SLOTS}"
            ));
        }
        let Hosts { min, max } = self.hosts;
        if !(1..=MAX_HOSTS).contains(&min) {
            problems.push(format!(
                "defaults.partitioning.hosts.min: between 1 and {MAX_HOSTS}"
            ));
        }
        if let Some(max) = max {
            if !(1..=MAX_HOSTS).contains(&max) {
                problems.push(format!(
                    "defaults.partitioning.hosts.max: between 1 and {MAX_HOSTS}"
                ));
            } else if max < min {
                problems.push("defaults.partitioning.hosts.max: at least min".into());
            }
        }
        if min > self.slots {
            problems.push("defaults.partitioning.hosts.min: at most slots".into());
        }
        problems
    }
}

/// A scene's slots and hosts as the assigner uses them: one slot and one
/// host without `partitioning`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub slots: u32,
    pub min_hosts: u32,
    pub max_hosts: u32,
}

impl Default for Layout {
    fn default() -> Self {
        Self::SINGLE
    }
}

impl Layout {
    pub(crate) const SINGLE: Layout = Layout {
        slots: 1,
        min_hosts: 1,
        max_hosts: 1,
    };

    pub(crate) fn of(partitioning: Option<&Partitioning>) -> Self {
        let Some(p) = partitioning else {
            return Self::SINGLE;
        };
        let slots = p.slots.clamp(1, MAX_SLOTS);
        let min = p.hosts.min.clamp(1, slots);
        let max = p.hosts.max.unwrap_or(min).clamp(min, slots);
        Self {
            slots,
            min_hosts: min,
            max_hosts: max,
        }
    }

    pub(crate) fn all(&self) -> SlotRange {
        SlotRange {
            from: 0,
            to: self.slots,
        }
    }
}

/// Slots `from..to` (half-open, `from < to`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "[u32; 2]", into = "[u32; 2]")]
pub(crate) struct SlotRange {
    pub from: u32,
    pub to: u32,
}

impl SlotRange {
    pub(crate) fn new(from: u32, to: u32) -> Option<Self> {
        (from < to).then_some(Self { from, to })
    }

    pub(crate) fn len(&self) -> u32 {
        self.to - self.from
    }

    pub(crate) fn contains(&self, slot: u32) -> bool {
        (self.from..self.to).contains(&slot)
    }

    pub(crate) fn overlaps(&self, other: &SlotRange) -> bool {
        self.from < other.to && other.from < self.to
    }

    pub(crate) fn intersect(&self, other: &SlotRange) -> Option<SlotRange> {
        SlotRange::new(self.from.max(other.from), self.to.min(other.to))
    }

    /// What's left of it without `other`: none, one or two ranges.
    pub(crate) fn minus(&self, other: &SlotRange) -> Vec<SlotRange> {
        if !self.overlaps(other) {
            return vec![*self];
        }
        [
            SlotRange::new(self.from, other.from.min(self.to)),
            SlotRange::new(other.to.max(self.from), self.to),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// `"<from>-<to>"`, as lease names carry it.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (from, to) = text.split_once('-')?;
        SlotRange::new(from.parse().ok()?, to.parse().ok()?)
    }
}

impl fmt::Display for SlotRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.from, self.to)
    }
}

impl TryFrom<[u32; 2]> for SlotRange {
    type Error = String;
    fn try_from([from, to]: [u32; 2]) -> Result<Self, String> {
        SlotRange::new(from, to).ok_or_else(|| format!("slot range [{from}, {to}) is empty"))
    }
}

impl From<SlotRange> for [u32; 2] {
    fn from(r: SlotRange) -> Self {
        [r.from, r.to]
    }
}

impl utoipa::PartialSchema for SlotRange {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::schema::ArrayBuilder::new()
            .items(
                utoipa::openapi::schema::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::Integer),
            )
            .min_items(Some(2))
            .max_items(Some(2))
            .description(Some("Slots `from..to` (half-open)"))
            .into()
    }
}

impl utoipa::ToSchema for SlotRange {}

/// Ranges in order, merged where they touch.
pub(crate) fn normalize(mut ranges: Vec<SlotRange>) -> Vec<SlotRange> {
    ranges.sort();
    let mut out: Vec<SlotRange> = Vec::with_capacity(ranges.len());
    for r in ranges {
        match out.last_mut() {
            Some(last) if last.to >= r.from => last.to = last.to.max(r.to),
            _ => out.push(r),
        }
    }
    out
}

pub(crate) fn count(ranges: &[SlotRange]) -> u32 {
    ranges.iter().map(SlotRange::len).sum()
}

/// One host's slots in a scene's slot map.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub(crate) struct HostSlots {
    pub instance_id: String,
    pub slots: Vec<SlotRange>,
}

/// Spreads `layout`'s slots over `hosts` (in order of preference), moving
/// as few as it can from `current` (the map as it was): each host keeps
/// what it had up to its share, and the slots of hosts gone or over their
/// share go to those under theirs, the lowest slots first. Shares differ by
/// one slot at most, the larger ones first in `hosts`' order. Hosts end up
/// in `hosts`' order; one with no slots is left out.
pub(crate) fn spread(layout: Layout, hosts: &[String], current: &[HostSlots]) -> Vec<HostSlots> {
    let all = layout.all();
    if hosts.is_empty() {
        return vec![];
    }
    let n = hosts.len() as u32;
    let base = layout.slots / n;
    let extra = layout.slots % n;
    // A host that had more slots keeps the larger share.
    let had: BTreeMap<&str, u32> = current
        .iter()
        .map(|h| (h.instance_id.as_str(), count(&clip(&h.slots, &all))))
        .collect();
    let mut order: Vec<usize> = (0..hosts.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(had.get(hosts[i].as_str()).copied().unwrap_or(0)));
    let mut share = vec![base; hosts.len()];
    for &i in order.iter().take(extra as usize) {
        share[i] += 1;
    }
    // Kept: the lowest of what each host had, up to its share.
    let mut kept: Vec<Vec<SlotRange>> = vec![vec![]; hosts.len()];
    let mut taken: Vec<SlotRange> = vec![];
    for (i, host) in hosts.iter().enumerate() {
        let Some(h) = current.iter().find(|h| &h.instance_id == host) else {
            continue;
        };
        let mut left = share[i];
        for r in normalize(clip(&h.slots, &all)) {
            // A slot two hosts claim in `current` goes to the first.
            for r in subtract(&[r], &taken) {
                if left == 0 {
                    break;
                }
                let part = SlotRange {
                    from: r.from,
                    to: r.from + r.len().min(left),
                };
                left -= part.len();
                kept[i].push(part);
                taken.push(part);
            }
        }
    }
    // Free: every slot nobody kept, handed out lowest first.
    let mut free = subtract(&[all], &normalize(taken)).into_iter();
    let mut pending = free.next();
    for (i, k) in kept.iter_mut().enumerate() {
        let mut need = share[i] - count(k);
        while need > 0 {
            let Some(r) = pending else { break };
            let part = SlotRange {
                from: r.from,
                to: r.from + r.len().min(need),
            };
            need -= part.len();
            k.push(part);
            pending = SlotRange::new(part.to, r.to).or_else(|| free.next());
        }
    }
    hosts
        .iter()
        .zip(kept)
        .filter(|(_, k)| !k.is_empty())
        .map(|(h, k)| HostSlots {
            instance_id: h.clone(),
            slots: normalize(k),
        })
        .collect()
}

/// Ranges cut to `within`.
fn clip(ranges: &[SlotRange], within: &SlotRange) -> Vec<SlotRange> {
    ranges.iter().filter_map(|r| r.intersect(within)).collect()
}

/// `ranges` without any of `minus`.
pub(crate) fn subtract(ranges: &[SlotRange], minus: &[SlotRange]) -> Vec<SlotRange> {
    let mut left = ranges.to_vec();
    for m in minus {
        left = left.iter().flat_map(|r| r.minus(m)).collect();
    }
    left
}

/// The host holding `slot` in a slot map.
pub(crate) fn host_of(map: &[HostSlots], slot: u32) -> Option<&str> {
    map.iter()
        .find(|h| h.slots.iter().any(|r| r.contains(slot)))
        .map(|h| h.instance_id.as_str())
}

/// Scene id → the slot ranges this instance runs of it, each with the epoch
/// its lease is held at (cluster mode).
pub(crate) type OwnedSlots = BTreeMap<String, Vec<(SlotRange, i64)>>;

/// Most fields a key is made of.
pub(crate) const MAX_KEY_FIELDS: usize = 8;

/// A node's `config.partition`: what its new traces' slots come from, and
/// where it runs in a scene with several hosts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodePartition {
    /// Dot paths into the events it produces (sources) or starts traces
    /// with (transforms' outputs without an input). Empty: no key, so its
    /// events stay on the host that produced them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Vec<String>,
    /// A fixed key instead (not with `key`): every new trace of the node
    /// gets it, e.g. a camera's name, so all of its events go together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<String>,
    /// A template instead (Jinja syntax, MiniJinja; the server's
    /// `mapping-template` feature): the event's fields as variables, the
    /// rendered text the key. Filtering sources whose manifest lists
    /// `template` in `filter_keys` filter by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// A Lua script instead (the body of `function(payload, meta)`; the
    /// server's `mapping-lua` feature), returning the key: a string, a
    /// number or a boolean (`nil`: the empty key). A source keyed by Lua
    /// runs on one host (no plugin filters by it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua: Option<String>,
    /// Where it runs when the scene has several hosts (none: its plugin's
    /// manifest `partitioning` says, else one host for a source and every
    /// host for the rest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunOn>,
}

/// Where the key of a node's new traces comes from.
#[derive(Debug, Clone, Default)]
pub(crate) enum KeySource {
    /// None: its events stay where they're produced.
    #[default]
    None,
    /// Fields of each event.
    Fields(Vec<Path>),
    /// One fixed key.
    Constant(Key),
    /// A template (`flwrs_plugin::plugin::partition::KeyTemplate`, as
    /// filtering plugins render it).
    #[cfg(feature = "mapping-template")]
    Template(Arc<flwrs_plugin::plugin::partition::KeyTemplate>),
    /// A Lua script.
    #[cfg(feature = "mapping-lua")]
    Lua(Arc<LuaKey>),
}

/// What a filtering node's claims carry as its key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Filter {
    pub fields: Vec<String>,
    pub template: Option<String>,
}

/// The key of a template's rendered text: XXH3-64 of it (what
/// `flwrs_plugin::plugin::partition::text_hash` gives).
pub(crate) fn text_key(text: String) -> Key {
    let bytes = text.into_bytes();
    let hash = twox_hash::XxHash3_64::oneshot(&bytes);
    Key { bytes, hash }
}

/// A Lua key script, compiled in the mapping sandbox (its default limits).
#[cfg(feature = "mapping-lua")]
pub(crate) struct LuaKey {
    runtime: flwrs_types::lua::Runtime,
    chunk: flwrs_types::lua::Chunk,
}

#[cfg(feature = "mapping-lua")]
impl fmt::Debug for LuaKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LuaKey")
    }
}

#[cfg(feature = "mapping-lua")]
impl LuaKey {
    pub(crate) fn compile(code: &str) -> Result<Self, String> {
        let runtime = flwrs_types::lua::Runtime::new(flwrs_types::lua::Limits::default())?;
        let chunk = runtime.chunk("config.partition.lua", code)?;
        Ok(Self { runtime, chunk })
    }

    /// The key the script gives for `payload`: an integer is its own hash
    /// (as a single integer field's), other values their text's.
    pub(crate) fn key(
        &self,
        payload: &Value,
        meta: Option<&flwrs_plugin::schema::protocol::EventMetadata>,
    ) -> Result<Key, String> {
        let out = self.runtime.call(&self.chunk, payload, meta)?;
        let out = flwrs_types::lua::from_lua_lossless(out)?;
        Ok(match out {
            Value::Null => text_key(String::new()),
            v => {
                if let Some(n) = integer(&v) {
                    Key {
                        bytes: n.to_string().into_bytes(),
                        hash: n as u64,
                    }
                } else {
                    match v {
                        Value::String(_) | Value::Bool(_) | Value::F64(_) | Value::F32(_) => {
                            let bytes = canonical(&v);
                            let hash = twox_hash::XxHash3_64::oneshot(&bytes);
                            Key { bytes, hash }
                        }
                        _ => return Err("the key script returned a table: return a string, a number or a boolean".into()),
                    }
                }
            }
        })
    }
}

/// Where a node runs in a scene several hosts run at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    /// Only on the host of slot 0.
    pub one_host: bool,
    /// On every host, each emitting only what belongs to its slots (the
    /// key's paths go to the plugin in its slot claims).
    pub filter: bool,
}

/// Where `partition`'s node runs, given its plugin's type and manifest
/// `partitioning` (`declared`). Built-ins: a tunnel source always on one
/// host, an error catch on every host (each catches its own failures).
/// A source running on every host that its plugin doesn't say splits its
/// input (manifest `partitioning`), nor filters: each host may read the
/// same events (the scene's check warns).
pub(crate) fn may_read_twice(
    node_type: &str,
    plugin_id: &str,
    run: Run,
    declared: Option<flwrs_plugin::package::Partitioning>,
) -> bool {
    node_type == "SOURCE"
        && plugin_id != crate::modules::catch::CATCH
        && !run.one_host
        && !run.filter
        && declared != Some(flwrs_plugin::package::Partitioning::EveryHost)
}

/// `filter_keys`: the key kinds its plugin can filter by (manifest
/// `filter_keys`): a filtering source keyed by another kind (a Lua key, a
/// template its plugin can't render) runs on one host.
pub(crate) fn run_of(
    partition: &NodePartition,
    node_type: &str,
    plugin_id: &str,
    declared: Option<flwrs_plugin::package::Partitioning>,
    filter_keys: &[flwrs_plugin::package::FilterKey],
) -> Run {
    use flwrs_plugin::package::{FilterKey, Partitioning};
    let keyed = (!partition.key.is_empty() && filter_keys.contains(&FilterKey::Fields))
        || (partition.template.is_some() && filter_keys.contains(&FilterKey::Template));
    let filters = declared == Some(Partitioning::Filtered) && keyed;
    if plugin_id == crate::modules::tunnel::SOURCE {
        return Run {
            one_host: true,
            filter: false,
        };
    }
    match partition.run {
        Some(RunOn::OneHost) => Run {
            one_host: true,
            filter: false,
        },
        Some(RunOn::EveryHost) => Run {
            one_host: false,
            filter: filters,
        },
        None if node_type != "SOURCE" || plugin_id == crate::modules::catch::CATCH => Run {
            one_host: false,
            filter: false,
        },
        None => match declared {
            Some(Partitioning::EveryHost) => Run {
                one_host: false,
                filter: false,
            },
            // Without a key it can't tell its share: one host reads it all.
            Some(Partitioning::Filtered) => Run {
                one_host: !keyed,
                filter: keyed,
            },
            Some(Partitioning::OneHost) | None => Run {
                one_host: true,
                filter: false,
            },
        },
    }
}

/// Where a node of a scene with several hosts runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunOn {
    /// On every host (each a share of the work: servers behind a load
    /// balancer, a shared subscription).
    #[default]
    EveryHost,
    /// Only on the host of slot 0 (one camera, one timer, one log reader).
    OneHost,
}

impl NodePartition {
    pub(crate) fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        if self.key.len() > MAX_KEY_FIELDS {
            errors.push(format!(
                "config.partition.key: at most {MAX_KEY_FIELDS} fields"
            ));
        }
        for (i, field) in self.key.iter().enumerate() {
            if let Err(e) = Path::parse(field) {
                errors.push(format!("config.partition.key[{i}]: {e}"));
            }
        }
        let kinds = usize::from(!self.key.is_empty())
            + usize::from(self.constant.is_some())
            + usize::from(self.template.is_some())
            + usize::from(self.lua.is_some());
        if kinds > 1 {
            errors.push(
                "config.partition: one of key, constant, template and lua, not several".into(),
            );
        }
        if self.constant.as_ref().is_some_and(|c| c.len() > 1024) {
            errors.push("config.partition.constant: at most 1024 bytes".into());
        }
        if let Some(t) = &self.template {
            #[cfg(feature = "mapping-template")]
            if let Err(e) = flwrs_plugin::plugin::partition::KeyTemplate::parse(t) {
                errors.push(format!("config.partition.template: {e}"));
            }
            #[cfg(not(feature = "mapping-template"))]
            {
                let _ = t;
                errors.push(
                    "config.partition.template: this server was built without template support (the mapping-template feature)".into(),
                );
            }
        }
        if let Some(code) = &self.lua {
            if code.len() > 64 * 1024 {
                errors.push("config.partition.lua: at most 64 KiB".into());
            }
            #[cfg(feature = "mapping-lua")]
            if let Err(e) = flwrs_types::lua::check_syntax(
                "config.partition.lua",
                code,
                &["payload".to_string(), "meta".to_string()],
            ) {
                errors.push(format!("config.partition.lua: {e}"));
            }
            #[cfg(not(feature = "mapping-lua"))]
            errors.push(
                "config.partition.lua: this server was built without Lua support (the mapping-lua feature)".into(),
            );
        }
        errors
    }

    /// The server build features its key needs (a cluster places scenes by them).
    pub(crate) fn features(&self) -> Vec<&'static str> {
        let mut out = vec![];
        if self.template.is_some() {
            out.push("mapping-template");
        }
        if self.lua.is_some() {
            out.push("mapping-lua");
        }
        out
    }

    /// What its claims carry when it filters by slot.
    pub(crate) fn filter(&self) -> Filter {
        Filter {
            fields: self.key.clone(),
            template: self.template.clone(),
        }
    }

    /// Where its new traces' key comes from.
    pub(crate) fn key_source(&self) -> KeySource {
        if let Some(constant) = &self.constant {
            let bytes = constant.as_bytes().to_vec();
            let hash = twox_hash::XxHash3_64::oneshot(&bytes);
            return KeySource::Constant(Key { bytes, hash });
        }
        #[cfg(feature = "mapping-template")]
        if let Some(t) = &self.template {
            return match flwrs_plugin::plugin::partition::KeyTemplate::parse(t) {
                Ok(t) => KeySource::Template(Arc::new(t)),
                Err(_) => KeySource::None,
            };
        }
        #[cfg(feature = "mapping-lua")]
        if let Some(code) = &self.lua {
            return match LuaKey::compile(code) {
                Ok(k) => KeySource::Lua(Arc::new(k)),
                Err(_) => KeySource::None,
            };
        }
        let paths = self.paths();
        if paths.is_empty() {
            KeySource::None
        } else {
            KeySource::Fields(paths)
        }
    }

    /// The key's paths (valid ones: `validate` reports the rest).
    pub(crate) fn paths(&self) -> Vec<Path> {
        self.key
            .iter()
            .filter_map(|f| Path::parse(f).ok())
            .collect()
    }
}

/// A partition key read from an event: its canonical bytes and its hash
/// (the slot is the hash modulo the scene's slots).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    pub bytes: Vec<u8>,
    pub hash: u64,
}

/// The key `fields` (dot paths) give in `payload`: one integer field is its
/// own hash (as unsigned 64 bits), anything else XXH3-64 of the canonical
/// bytes. A missing field is an empty part. (The protocol spec,
/// `EventMetadata.partition_key`, says the same for plugin authors.)
pub(crate) fn key_of(payload: &Value, fields: &[Path]) -> Key {
    let parts: Vec<Option<&Value>> = fields.iter().map(|p| p.get(payload)).collect();
    if let [Some(v)] = parts.as_slice()
        && let Some(n) = integer(v)
    {
        return Key {
            bytes: n.to_string().into_bytes(),
            hash: n as u64,
        };
    }
    let bytes = if let [one] = parts.as_slice() {
        one.map(canonical).unwrap_or_default()
    } else {
        let mut out = vec![];
        for part in parts {
            let b = part.map(canonical).unwrap_or_default();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(&b);
        }
        out
    };
    let hash = twox_hash::XxHash3_64::oneshot(&bytes);
    Key { bytes, hash }
}

/// The slot of `hash` among `slots`.
pub(crate) fn slot_of(hash: u64, slots: u32) -> u32 {
    (hash % u64::from(slots.max(1))) as u32
}

/// An integer value as i128 (so u64 and i64 both fit), else `None`.
fn integer(v: &Value) -> Option<i128> {
    Some(match v {
        Value::I32(n) => i128::from(*n),
        Value::I64(n) => i128::from(*n),
        Value::U32(n) => i128::from(*n),
        Value::U64(n) => i128::from(*n),
        _ => return None,
    })
}

fn canonical(v: &Value) -> Vec<u8> {
    match v {
        Value::String(s) => s.as_bytes().to_vec(),
        Value::Bytes(b) => b.clone(),
        // As the SDK keys one: its content (SHA-256 in hex), else its id.
        Value::Blob(b) => flwrs_plugin::plugin::blob::key(b).into_bytes(),
        Value::Null => vec![],
        v => match integer(v) {
            Some(n) => n.to_string().into_bytes(),
            None => flwrs_types::json::to_json(v)
                .map(|j| j.to_string().into_bytes())
                .unwrap_or_default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(from: u32, to: u32) -> SlotRange {
        SlotRange::new(from, to).unwrap()
    }

    fn hosts(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn layout(slots: u32) -> Layout {
        Layout {
            slots,
            min_hosts: 1,
            max_hosts: slots,
        }
    }

    fn map(entries: &[(&str, &[SlotRange])]) -> Vec<HostSlots> {
        entries
            .iter()
            .map(|(h, s)| HostSlots {
                instance_id: h.to_string(),
                slots: s.to_vec(),
            })
            .collect()
    }

    #[test]
    fn ranges() {
        assert_eq!(SlotRange::parse("0-1"), Some(r(0, 1)));
        assert_eq!(SlotRange::parse("4-4"), None);
        assert_eq!(SlotRange::parse("a-1"), None);
        assert_eq!(r(0, 256).to_string(), "0-256");
        assert_eq!(r(0, 10).minus(&r(3, 5)), vec![r(0, 3), r(5, 10)]);
        assert_eq!(r(0, 10).minus(&r(0, 10)), vec![]);
        assert_eq!(r(0, 10).minus(&r(10, 12)), vec![r(0, 10)]);
        assert_eq!(normalize(vec![r(5, 8), r(0, 3), r(3, 5)]), vec![r(0, 8)]);
        assert_eq!(
            serde_json::to_string(&r(1, 2)).unwrap(),
            "[1,2]",
            "ranges are pairs in JSON"
        );
        assert!(serde_json::from_str::<SlotRange>("[2,2]").is_err());
    }

    #[test]
    fn layouts() {
        assert_eq!(Layout::of(None), Layout::SINGLE);
        let p = Partitioning {
            slots: 8,
            hosts: Hosts {
                min: 2,
                max: Some(20),
            },
        };
        assert_eq!(
            Layout::of(Some(&p)),
            Layout {
                slots: 8,
                min_hosts: 2,
                max_hosts: 8
            }
        );
        assert!(p.validate().is_empty());
        let bad = Partitioning {
            slots: 0,
            hosts: Hosts {
                min: 3,
                max: Some(2),
            },
        };
        assert_eq!(bad.validate().len(), 3, "{:?}", bad.validate());
        let p: Partitioning = serde_json::from_str("{}").unwrap();
        assert_eq!(p.slots, DEFAULT_SLOTS);
        assert_eq!(p.hosts, Hosts::default());
    }

    #[test]
    fn spread_from_nothing() {
        let m = spread(layout(10), &hosts(&["a", "b", "c"]), &[]);
        assert_eq!(
            m,
            map(&[("a", &[r(0, 4)]), ("b", &[r(4, 7)]), ("c", &[r(7, 10)])])
        );
        assert_eq!(
            spread(Layout::SINGLE, &hosts(&["a"]), &[]),
            map(&[("a", &[r(0, 1)])])
        );
        assert!(spread(layout(4), &[], &[]).is_empty());
    }

    #[test]
    fn spread_is_sticky() {
        let now = map(&[("a", &[r(0, 4)]), ("b", &[r(4, 7)]), ("c", &[r(7, 10)])]);
        assert_eq!(spread(layout(10), &hosts(&["a", "b", "c"]), &now), now);
        // Order of preference doesn't move slots.
        assert_eq!(
            normalize_map(spread(layout(10), &hosts(&["c", "b", "a"]), &now)),
            normalize_map(now.clone())
        );
    }

    #[test]
    fn a_new_host_takes_from_each() {
        let now = map(&[("a", &[r(0, 5)]), ("b", &[r(5, 10)])]);
        let m = spread(layout(10), &hosts(&["a", "b", "c"]), &now);
        // a and b keep their lowest slots; c takes the rest.
        assert_eq!(
            m,
            map(&[
                ("a", &[r(0, 4)]),
                ("b", &[r(5, 8)]),
                ("c", &[r(4, 5), r(8, 10)])
            ])
        );
        moved(&now, &m, 3);
    }

    #[test]
    fn a_gone_host_is_shared() {
        let now = map(&[("a", &[r(0, 4)]), ("b", &[r(4, 7)]), ("c", &[r(7, 10)])]);
        let m = spread(layout(10), &hosts(&["a", "c"]), &now);
        assert_eq!(m, map(&[("a", &[r(0, 5)]), ("c", &[r(5, 10)])]));
        moved(&now, &m, 3);
    }

    #[test]
    fn overlapping_claims_go_to_the_first() {
        let now = map(&[("a", &[r(0, 6)]), ("b", &[r(3, 10)])]);
        let m = spread(layout(10), &hosts(&["a", "b"]), &now);
        assert_eq!(m, map(&[("a", &[r(0, 5)]), ("b", &[r(5, 10)])]));
    }

    fn normalize_map(mut m: Vec<HostSlots>) -> Vec<HostSlots> {
        m.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
        m
    }

    /// Exactly `n` slots changed hands between `a` and `b`.
    fn moved(a: &[HostSlots], b: &[HostSlots], n: u32) {
        let changed = (0..10).filter(|&s| host_of(a, s) != host_of(b, s)).count() as u32;
        assert_eq!(changed, n);
    }

    #[test]
    fn keys() {
        use flwrs_types::value::Value as V;
        let payload = V::Object(vec![
            ("n".into(), V::I64(-1)),
            ("u".into(), V::U64(7)),
            ("s".into(), V::String("abc".into())),
        ]);
        let p = |t: &str| Path::parse(t).unwrap();
        // An integer is its own hash.
        assert_eq!(key_of(&payload, &[p("u")]).hash, 7);
        assert_eq!(key_of(&payload, &[p("n")]).hash, u64::MAX);
        assert_eq!(key_of(&payload, &[p("n")]).bytes, b"-1");
        // Text by XXH3-64 of its bytes.
        let s = key_of(&payload, &[p("s")]);
        assert_eq!(s.bytes, b"abc");
        assert_eq!(s.hash, twox_hash::XxHash3_64::oneshot(b"abc"));
        // Several fields: length-prefixed parts; a missing one empty.
        let both = key_of(&payload, &[p("s"), p("missing")]);
        assert_eq!(
            both.bytes,
            [&3u32.to_le_bytes()[..], b"abc", &0u32.to_le_bytes()].concat()
        );
        assert_eq!(slot_of(7, 4), 3);
        assert_eq!(slot_of(7, 0), 0);
    }

    #[test]
    fn where_nodes_run() {
        use flwrs_plugin::package::Partitioning as P;
        let part = |key: &[&str], run: Option<RunOn>| NodePartition {
            key: key.iter().map(|k| k.to_string()).collect(),
            run,
            ..Default::default()
        };
        let run = |p: &NodePartition, t: &str, plugin: &str, d: Option<P>| {
            let r = run_of(p, t, plugin, d, &[flwrs_plugin::package::FilterKey::Fields]);
            (r.one_host, r.filter)
        };
        let none = part(&[], None);
        let keyed = part(&["id"], None);
        // Sources: by their plugin, one host unless it says.
        assert_eq!(run(&none, "SOURCE", "x", None), (true, false));
        assert_eq!(
            run(&none, "SOURCE", "x", Some(P::EveryHost)),
            (false, false)
        );
        assert_eq!(run(&none, "SOURCE", "x", Some(P::Filtered)), (true, false));
        assert_eq!(run(&keyed, "SOURCE", "x", Some(P::Filtered)), (false, true));
        // The node's say wins.
        assert_eq!(
            run(
                &part(&["id"], Some(RunOn::OneHost)),
                "SOURCE",
                "x",
                Some(P::Filtered)
            ),
            (true, false)
        );
        assert_eq!(
            run(&part(&[], Some(RunOn::EveryHost)), "SOURCE", "x", None),
            (false, false)
        );
        assert_eq!(
            run(
                &part(&["id"], Some(RunOn::EveryHost)),
                "SOURCE",
                "x",
                Some(P::Filtered)
            ),
            (false, true)
        );
        // Other nodes and the catch: every host; tunnel sources: one.
        assert_eq!(run(&none, "TRANSFORM", "x", None), (false, false));
        assert_eq!(
            run(&none, "SOURCE", crate::modules::catch::CATCH, None),
            (false, false)
        );
        assert_eq!(
            run(
                &part(&[], Some(RunOn::EveryHost)),
                "SOURCE",
                crate::modules::tunnel::SOURCE,
                None
            ),
            (true, false)
        );
        // Every host without a split: warned about.
        let twice = |p: &NodePartition, d: Option<P>| {
            may_read_twice(
                "SOURCE",
                "x",
                run_of(
                    p,
                    "SOURCE",
                    "x",
                    d,
                    &[flwrs_plugin::package::FilterKey::Fields],
                ),
                d,
            )
        };
        assert!(twice(&part(&[], Some(RunOn::EveryHost)), None));
        assert!(twice(&part(&[], Some(RunOn::EveryHost)), Some(P::Filtered)));
        assert!(!twice(
            &part(&["id"], Some(RunOn::EveryHost)),
            Some(P::Filtered)
        ));
        assert!(!twice(&none, Some(P::EveryHost)) && !twice(&none, None));
        // A constant key, not with fields.
        let constant = NodePartition {
            constant: Some("orders".into()),
            ..Default::default()
        };
        let KeySource::Constant(key) = constant.key_source() else {
            panic!("a constant");
        };
        assert_eq!(key.bytes, b"orders");
        assert_eq!(key.hash, twox_hash::XxHash3_64::oneshot(b"orders"));
    }

    /// The SDK's key hash (what filtering sources compute) is the hub's.
    #[test]
    fn the_sdk_hashes_keys_as_the_hub_does() {
        use flwrs_plugin::plugin::partition::{KeyPath, key_hash};
        use flwrs_types::value::Value as V;
        let time = |s: i64, n: i32| {
            V::DateTime(pbjson_types::Timestamp {
                seconds: s,
                nanos: n,
            })
        };
        let nested = V::Object(vec![
            ("b".into(), V::Bool(true)),
            ("f".into(), V::F64(1.5)),
            ("x".into(), V::Bytes(b"hi!".to_vec())),
            (
                "list".into(),
                V::Array(vec![V::I32(1), V::String("two".into())]),
            ),
        ]);
        let payload = V::Object(vec![
            ("i".into(), V::I32(-5)),
            ("u".into(), V::U64(u64::MAX)),
            ("s".into(), V::String("caf\u{e9}".into())),
            ("bytes".into(), V::Bytes(vec![0, 1, 255])),
            ("b".into(), V::Bool(false)),
            ("f".into(), V::F32(0.25)),
            ("t0".into(), time(0, 0)),
            ("t1".into(), time(1_709_210_096, 5_000_000)),
            ("t2".into(), time(1_709_210_096, 123_456_789)),
            ("o".into(), nested),
            ("null".into(), V::Null),
        ]);
        let wire = payload.clone().into_payload().unwrap();
        let cases: &[&[&str]] = &[
            &["i"],
            &["u"],
            &["s"],
            &["bytes"],
            &["b"],
            &["f"],
            &["t0"],
            &["t1"],
            &["t2"],
            &["o"],
            &["o.list"],
            &["o.list[1]"],
            &["o.x"],
            &["null"],
            &["missing"],
            &["s", "i"],
            &["o.b", "missing", "t1"],
        ];
        for fields in cases {
            let hub = key_of(
                &payload,
                &fields
                    .iter()
                    .map(|f| Path::parse(f).unwrap())
                    .collect::<Vec<_>>(),
            );
            let sdk = key_hash(
                &wire,
                &fields
                    .iter()
                    .map(|f| KeyPath::parse(f).unwrap())
                    .collect::<Vec<_>>(),
            );
            assert_eq!(hub.hash, sdk, "{fields:?}");
        }
    }

    #[test]
    fn key_kinds_are_checked_and_run_where_their_plugin_can_filter() {
        use flwrs_plugin::package::{FilterKey, Partitioning};
        let p = |json: serde_json::Value| serde_json::from_value::<NodePartition>(json).unwrap();
        let both = p(serde_json::json!({"key": ["a"], "template": "{{ a }}"}));
        assert!(
            both.validate().iter().any(|e| e.contains("not several")),
            "{:?}",
            both.validate()
        );
        let template = p(serde_json::json!({"template": "{{ region }}"}));
        let lua = p(serde_json::json!({"lua": "return payload.region"}));
        assert_eq!(template.features(), ["mapping-template"]);
        assert_eq!(lua.features(), ["mapping-lua"]);
        let filtered = Some(Partitioning::Filtered);
        let fields = [FilterKey::Fields];
        let with_templates = [FilterKey::Fields, FilterKey::Template];
        // A template: filtered where the plugin renders templates, else one host.
        let run = run_of(&template, "SOURCE", "x", filtered, &with_templates);
        assert!(run.filter && !run.one_host);
        let run = run_of(&template, "SOURCE", "x", filtered, &fields);
        assert!(run.one_host && !run.filter);
        // Lua: never filtered.
        let run = run_of(&lua, "SOURCE", "x", filtered, &with_templates);
        assert!(run.one_host && !run.filter);
        assert_eq!(
            template.filter(),
            Filter {
                fields: vec![],
                template: Some("{{ region }}".into())
            }
        );
    }

    #[cfg(feature = "mapping-template")]
    #[test]
    fn a_template_key_is_what_the_sdk_renders() {
        use flwrs_types::value::Value as V;
        let partition: NodePartition =
            serde_json::from_value(serde_json::json!({"template": "{{ region }}-{{ n }}"}))
                .unwrap();
        assert!(partition.validate().is_empty());
        let KeySource::Template(t) = partition.key_source() else {
            panic!("a template key")
        };
        let payload = V::Object(vec![
            ("region".into(), V::String("eu".into())),
            ("n".into(), V::I64(3)),
        ])
        .into_payload()
        .unwrap();
        let key = text_key(t.render(&payload).unwrap());
        assert_eq!(key.bytes, b"eu-3");
        assert_eq!(key.hash, flwrs_plugin::plugin::partition::text_hash("eu-3"));
        let bad: NodePartition =
            serde_json::from_value(serde_json::json!({"template": "{{ unclosed"})).unwrap();
        assert!(
            bad.validate()
                .iter()
                .any(|e| e.contains("config.partition.template"))
        );
    }

    #[cfg(feature = "mapping-lua")]
    #[test]
    fn a_lua_key_is_its_scripts_result() {
        use flwrs_types::value::Value as V;
        let partition: NodePartition = serde_json::from_value(
            serde_json::json!({"lua": "if payload.n then return payload.n end return payload.region"}),
        )
        .unwrap();
        assert!(partition.validate().is_empty());
        let KeySource::Lua(script) = partition.key_source() else {
            panic!("a Lua key")
        };
        let n = V::Object(vec![("n".into(), V::I64(42))]);
        // An integer is its own hash, as a single integer field's.
        assert_eq!(
            script.key(&n, None).unwrap(),
            key_of(&n, &[Path::parse("n").unwrap()])
        );
        let region = V::Object(vec![("region".into(), V::String("eu".into()))]);
        assert_eq!(script.key(&region, None).unwrap(), text_key("eu".into()));
        assert_eq!(
            script.key(&V::Object(vec![]), None).unwrap(),
            text_key(String::new())
        );
        let table: NodePartition =
            serde_json::from_value(serde_json::json!({"lua": "return {}"})).unwrap();
        let KeySource::Lua(script) = table.key_source() else {
            panic!()
        };
        assert!(script.key(&region, None).is_err());
        let bad: NodePartition =
            serde_json::from_value(serde_json::json!({"lua": "return ("})).unwrap();
        assert!(
            bad.validate()
                .iter()
                .any(|e| e.contains("config.partition.lua"))
        );
    }
}
