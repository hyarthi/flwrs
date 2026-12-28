//! Which instance should be the assigner: a plain one. The role costs CPU,
//! so it goes where that's cheapest: an instance with devices, accelerators
//! or labels and libraries few others have is better left to the scenes
//! that need them. `[cluster] assigner` says whether an instance may take
//! it (`allow`, `avoid`: only while no other can, `never`).
//!
//! The role is handed over only to a clearly plainer instance that has been
//! live for a while ([`SETTLED`]), so it doesn't move about; when its
//! holder dies, whichever instance asks first takes it.

use super::config::AssignerRole;
use flwrs_plugin::package::Capabilities;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

/// How long an instance must have been live before the role goes to it.
pub(crate) const SETTLED: Duration = Duration::from_secs(300);

/// How much plainer it must be: a device or accelerator is 1, a label only
/// one of three instances has is 0.5, zones of two and three instances are
/// 0.33 apart.
const CLEARLY: f64 = 0.5;

/// What an instance's `[cluster] assigner` says, from its capabilities row
/// (one that says nothing, e.g. an older build's, allows it).
pub(crate) fn role_of(caps: &Value) -> AssignerRole {
    caps.get("assigner")
        .and_then(|r| serde_json::from_value(r.clone()).ok())
        .unwrap_or_default()
}

/// How special each instance is: 0 = plain. One for each class of device
/// and each accelerator it has, and for each label and library, how much
/// rarer its value (or having the library) is than the commonest: a label
/// every instance has a value of its own for (a pod's name) counts nothing.
pub(crate) fn specialness<'a>(members: &[(&'a str, Capabilities)]) -> BTreeMap<&'a str, f64> {
    // Label → value (`None`: without it) → instances.
    let mut labels: BTreeMap<&str, HashMap<Option<&str>, usize>> = BTreeMap::new();
    let mut libraries: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, caps) in members {
        for name in caps.labels.keys() {
            labels.entry(name).or_default();
        }
        for name in caps.libraries.keys() {
            *libraries.entry(name).or_default() += 1;
        }
    }
    for (name, values) in &mut labels {
        for (_, caps) in members {
            let value = caps.labels.get(*name).map(String::as_str);
            *values.entry(value).or_default() += 1;
        }
    }
    let rarer = |have: usize, commonest: usize| (commonest - have) as f64 / commonest as f64;
    members
        .iter()
        .map(|(id, caps)| {
            let devices: BTreeSet<&str> = caps.devices.iter().map(|d| d.class.as_str()).collect();
            let mut score = (devices.len() + caps.accelerators.len()) as f64;
            for (name, value) in &caps.labels {
                let values = &labels[name.as_str()];
                let most = values.values().copied().max().unwrap_or(0);
                score += rarer(values[&Some(value.as_str())], most);
            }
            for name in caps.libraries.keys() {
                let have = libraries[name.as_str()];
                score += rarer(have, have.max(members.len() - have));
            }
            (*id, score)
        })
        .collect()
}

/// The instance `me`, the assigner, should hand the role to, if any: the
/// plainest of the `active` instances (id, capabilities row) that allow it
/// and are `settled`, when clearly plainer than `me` (or `me` avoids the
/// role and it doesn't).
pub(crate) fn successor(
    me: &str,
    active: &[(&str, &Value)],
    settled: impl Fn(&str) -> bool,
) -> Option<String> {
    let caps: Vec<(&str, Capabilities)> = active
        .iter()
        .filter_map(|(id, row)| Some((*id, super::read_caps(row)?)))
        .collect();
    let scores = specialness(&caps);
    let of = |id: &str| {
        let (_, row) = active.iter().find(|(m, _)| *m == id)?;
        Some((role_of(row), *scores.get(id)?))
    };
    let (my_role, mine) = of(me)?;
    active
        .iter()
        .filter(|(id, _)| *id != me && settled(id))
        .filter_map(|(id, _)| Some((*id, of(id)?)))
        .filter(|(_, (role, score))| match (my_role, role) {
            (_, AssignerRole::Never) => false,
            (AssignerRole::Allow, AssignerRole::Avoid) => false,
            (AssignerRole::Avoid | AssignerRole::Never, AssignerRole::Allow) => true,
            _ => mine - score >= CLEARLY,
        })
        .min_by(|(a, (ra, sa)), (b, (rb, sb))| {
            (*ra == AssignerRole::Avoid)
                .cmp(&(*rb == AssignerRole::Avoid))
                .then(sa.total_cmp(sb))
                .then(a.cmp(b))
        })
        .map(|(id, _)| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(extra: Value) -> Value {
        let mut row = json!({"os": "linux", "arch": "x86_64"});
        for (k, v) in extra.as_object().unwrap() {
            row[k] = v.clone();
        }
        row
    }

    fn next(me: &str, rows: &[(&str, Value)]) -> Option<String> {
        let rows: Vec<(&str, &Value)> = rows.iter().map(|(id, v)| (*id, v)).collect();
        successor(me, &rows, |_| true)
    }

    #[test]
    fn the_role_goes_to_a_clearly_plainer_instance() {
        let gpu = row(json!({"accelerators": {"cuda": "12.4"}}));
        let camera = row(json!({"devices": [{"class": "camera", "name": "/dev/video0"}]}));
        let plain = row(json!({}));
        let rows = [("a", gpu.clone()), ("b", camera), ("c", plain.clone())];
        assert_eq!(next("a", &rows).as_deref(), Some("c"));
        assert_eq!(next("b", &rows).as_deref(), Some("c"));
        assert_eq!(next("c", &rows), None);
        // Nowhere better, or not live long enough.
        assert_eq!(next("a", &[("a", gpu.clone()), ("b", gpu.clone())]), None);
        let unsettled = [("a", &gpu), ("c", &plain)];
        assert_eq!(successor("a", &unsettled, |_| false), None);
    }

    #[test]
    fn only_rare_labels_count() {
        // Pod names and zones are nobody's speciality.
        let of = |i: usize, extra: &str| {
            let zone = ["a", "b"][i % 2];
            let mut labels = json!({"pod": format!("flwrs-{i}"), "zone": zone});
            if !extra.is_empty() {
                labels["pool"] = extra.into();
            }
            row(json!({"labels": labels}))
        };
        let ids: Vec<String> = (0..12).map(|i| format!("i{i:02}")).collect();
        let all: Vec<(&str, Value)> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), of(i, "")))
            .collect();
        assert_eq!(next("i00", &all), None);
        let pools: Vec<(&str, Value)> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), of(i, if i == 0 { "line-3" } else { "" })))
            .collect();
        assert_eq!(next("i00", &pools).as_deref(), Some("i01"));
        assert_eq!(next("i05", &pools), None);
        // Three instances are enough to tell (i01 is alone in its zone).
        assert_eq!(next("i00", &pools[..3]).as_deref(), Some("i02"));
        // Zones of three and two aren't.
        assert_eq!(next("i01", &all[..5]), None);
    }

    #[test]
    fn allow_avoid_and_never() {
        let gpu = json!({"accelerators": {"cuda": "12"}});
        let with = |mut extra: Value, role: &str| {
            extra["assigner"] = role.into();
            row(extra)
        };
        let avoid = with(json!({}), "avoid");
        let never = with(json!({}), "never");
        // One that avoids it hands it to any that allows it, never back.
        let rows = [("a", avoid.clone()), ("b", row(gpu.clone()))];
        assert_eq!(next("a", &rows).as_deref(), Some("b"));
        assert_eq!(next("b", &rows), None);
        let rows = [("a", row(gpu)), ("b", never)];
        assert_eq!(next("a", &rows), None);
        assert_eq!(next("a", &[("a", avoid.clone()), ("b", avoid)]), None);
        // A value this build doesn't know allows it.
        assert_eq!(role_of(&json!({"assigner": "later"})), AssignerRole::Allow);
    }
}
