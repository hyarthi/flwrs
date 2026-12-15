//! The assigner's decision: which live instance runs each enabled scene.
//!
//! - **Filter:** an instance can run a scene when it meets every one of the
//!   scene's needs (`scene/placement.rs`): its local nodes' plugins' targets,
//!   the devices they claim (declared by the instance), its required label
//!   selectors.
//! - **Together:** scenes joined by tunnels (a broadcast id in common) run on
//!   one instance, so they're placed as one, needing what all of them need.
//! - **Sticky:** a scene stays where it is while that instance is live and
//!   still fits; it moves only when it doesn't.
//! - **Spread:** a scene to place goes to the fitting instance that matches
//!   most of its preferred selectors, then runs the fewest scenes, then the
//!   fewest nodes (larger scenes placed first).
//! - **Unschedulable** scenes get a row without an instance, and the reason.

use super::backbone::Assignment;
use crate::modules::scene::placement::{Needs, nowhere};
use flwrs_plugin::package::Capabilities;
use std::collections::{BTreeMap, BTreeSet};

/// A live, active instance as the assigner sees it.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub id: String,
    pub caps: Capabilities,
}

/// What to write.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Decision {
    /// New or changed rows.
    pub set: Vec<Assignment>,
    /// Rows of scenes no longer enabled.
    pub remove: Vec<String>,
}

impl Decision {
    pub(crate) fn is_empty(&self) -> bool {
        self.set.is_empty() && self.remove.is_empty()
    }
}

/// Scenes that run together (tunnels), as indexes into `scenes`.
fn components(scenes: &[Needs]) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..scenes.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut by_tunnel: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, scene) in scenes.iter().enumerate() {
        for t in &scene.tunnels {
            match by_tunnel.get(t.as_str()) {
                Some(&j) => {
                    let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                    parent[a.max(b)] = a.min(b);
                }
                None => {
                    by_tunnel.insert(t, i);
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..scenes.len() {
        let r = root(&mut parent, i);
        groups.entry(r).or_default().push(i);
    }
    groups.into_values().collect()
}

pub(crate) fn plan(current: &[Assignment], members: &[Candidate], scenes: &[Needs]) -> Decision {
    let now: BTreeMap<&str, &Assignment> =
        current.iter().map(|a| (a.scene_id.as_str(), a)).collect();
    let mut load: BTreeMap<&str, (usize, usize)> =
        members.iter().map(|m| (m.id.as_str(), (0, 0))).collect();
    let mut want: BTreeMap<&str, (Option<String>, Option<String>)> = BTreeMap::new();

    struct Unit<'a> {
        scenes: Vec<&'a Needs>,
        needs: Needs,
    }
    let units: Vec<Unit> = components(scenes)
        .into_iter()
        .map(|ix| {
            let mut needs = scenes[ix[0]].clone();
            for &i in &ix[1..] {
                needs.merge(&scenes[i]);
            }
            Unit {
                scenes: ix.iter().map(|&i| &scenes[i]).collect(),
                needs,
            }
        })
        .collect();
    let fits = |unit: &Unit, m: &Candidate| unit.needs.unmet(&m.caps, true).is_empty();

    // Sticky: kept where most of the unit's nodes run now, if that still fits.
    let mut pending = vec![];
    for unit in &units {
        let mut on: BTreeMap<&str, usize> = BTreeMap::new();
        for s in &unit.scenes {
            if let Some(id) = now
                .get(s.scene_id.as_str())
                .and_then(|a| a.instance_id.as_deref())
            {
                *on.entry(id).or_default() += s.nodes.max(1);
            }
        }
        let keep = members
            .iter()
            .filter(|m| on.contains_key(m.id.as_str()) && fits(unit, m))
            .max_by(|a, b| {
                on[a.id.as_str()]
                    .cmp(&on[b.id.as_str()])
                    .then(b.id.cmp(&a.id))
            });
        match keep {
            Some(m) => place(unit.scenes.iter().copied(), &m.id, &mut load, &mut want),
            None => pending.push(unit),
        }
    }

    // The rest: larger first, each where it's preferred, then least loaded.
    pending.sort_by(|a, b| {
        b.needs
            .nodes
            .cmp(&a.needs.nodes)
            .then(a.scenes[0].scene_id.cmp(&b.scenes[0].scene_id))
    });
    for unit in pending {
        let best = members.iter().filter(|m| fits(unit, m)).min_by_key(|m| {
            let (scenes, nodes) = load[m.id.as_str()];
            (
                std::cmp::Reverse(unit.needs.preference(&m.caps)),
                scenes,
                nodes,
                m.id.clone(),
            )
        });
        match best {
            Some(m) => place(unit.scenes.iter().copied(), &m.id, &mut load, &mut want),
            None => {
                let caps: Vec<(String, Capabilities)> = members
                    .iter()
                    .map(|m| (m.id.clone(), m.caps.clone()))
                    .collect();
                let problem = nowhere(&unit.needs, &caps)
                    .unwrap_or_else(|| "no live instance of the cluster can run it".into());
                for s in &unit.scenes {
                    let mut why = problem.clone();
                    if unit.scenes.len() > 1 {
                        let others: Vec<&str> = unit
                            .scenes
                            .iter()
                            .filter(|o| o.scene_id != s.scene_id)
                            .map(|o| o.scene_id.as_str())
                            .collect();
                        why.push_str(&format!(
                            "; it runs together with the scenes it shares tunnels with: {}",
                            others.join(", ")
                        ));
                    }
                    want.insert(&s.scene_id, (None, Some(why)));
                }
            }
        }
    }

    let mut decision = Decision::default();
    for (scene_id, (instance_id, problem)) in want {
        let unchanged = now
            .get(scene_id)
            .is_some_and(|a| a.instance_id == instance_id && a.problem == problem);
        if !unchanged {
            decision.set.push(Assignment {
                scene_id: scene_id.to_string(),
                instance_id,
                problem,
                assign_time: None,
            });
        }
    }
    let enabled: BTreeSet<&str> = scenes.iter().map(|s| s.scene_id.as_str()).collect();
    decision.remove = current
        .iter()
        .filter(|a| !enabled.contains(a.scene_id.as_str()))
        .map(|a| a.scene_id.clone())
        .collect();
    decision
}

fn place<'a>(
    scenes: impl Iterator<Item = &'a Needs>,
    instance: &str,
    load: &mut BTreeMap<&str, (usize, usize)>,
    want: &mut BTreeMap<&'a str, (Option<String>, Option<String>)>,
) {
    for s in scenes {
        if let Some(l) = load.get_mut(instance) {
            l.0 += 1;
            l.1 += s.nodes;
        }
        want.insert(&s.scene_id, (Some(instance.to_string()), None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::scene::placement::Selector;
    use flwrs_plugin::package::Device;

    fn member(id: &str, labels: &[(&str, &str)], devices: &[&str]) -> Candidate {
        let mut caps = Capabilities::of_platform("linux", "x86_64");
        caps.labels = labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        caps.devices = devices
            .iter()
            .map(|d| Device {
                class: "camera".into(),
                name: d.to_string(),
                label: None,
            })
            .collect();
        Candidate {
            id: id.into(),
            caps,
        }
    }

    fn scene(id: &str, nodes: usize) -> Needs {
        Needs {
            scene_id: id.into(),
            nodes,
            ..Needs::default()
        }
    }

    fn row(scene: &str, instance: Option<&str>) -> Assignment {
        Assignment {
            scene_id: scene.into(),
            instance_id: instance.map(str::to_string),
            problem: None,
            assign_time: None,
        }
    }

    /// The rows after applying a decision to `current`.
    fn after(current: &[Assignment], d: &Decision) -> BTreeMap<String, Option<String>> {
        let mut rows: BTreeMap<String, Option<String>> = current
            .iter()
            .map(|a| (a.scene_id.clone(), a.instance_id.clone()))
            .collect();
        for a in &d.set {
            rows.insert(a.scene_id.clone(), a.instance_id.clone());
        }
        for r in &d.remove {
            rows.remove(r);
        }
        rows
    }

    #[test]
    fn scenes_spread_and_stay() {
        let members = [
            member("a", &[], &[]),
            member("b", &[], &[]),
            member("c", &[], &[]),
        ];
        let scenes: Vec<Needs> = (0..6).map(|i| scene(&format!("s{i}"), 1 + i % 2)).collect();
        let d = plan(&[], &members, &scenes);
        let rows = after(&[], &d);
        let mut per: BTreeMap<String, usize> = BTreeMap::new();
        for i in rows.values() {
            *per.entry(i.clone().unwrap()).or_default() += 1;
        }
        assert_eq!(
            per.values().copied().collect::<Vec<_>>(),
            vec![2, 2, 2],
            "{rows:?}"
        );
        // Applied: nothing more to do.
        let current: Vec<Assignment> = rows.iter().map(|(s, i)| row(s, i.as_deref())).collect();
        assert!(plan(&current, &members, &scenes).is_empty());
        // A member leaves: only its scenes move, to the others.
        let gone = rows["s0"].clone().unwrap();
        let left: Vec<Candidate> = members.iter().filter(|m| m.id != gone).cloned().collect();
        let d = plan(&current, &left, &scenes);
        assert_eq!(d.set.len(), 2, "{d:?}");
        assert!(
            d.set
                .iter()
                .all(|a| a.instance_id.as_deref() != Some(gone.as_str()))
        );
        // A new member takes nothing over (sticky), but gets new scenes.
        let rows2 = after(&current, &d);
        let current2: Vec<Assignment> = rows2.iter().map(|(s, i)| row(s, i.as_deref())).collect();
        let mut more = scenes.clone();
        more.push(scene("s9", 1));
        let d = plan(&current2, &members, &more);
        assert_eq!(d.set, vec![row("s9", Some(&gone))]);
        // A disabled scene's row goes.
        let d = plan(&current2, &left, &scenes[1..]);
        assert_eq!(d.remove, vec!["s0".to_string()]);
    }

    #[test]
    fn needs_filter_and_tunnels_pack() {
        let members = [
            member("a", &[("site", "plant-1")], &["/dev/video0"]),
            member("b", &[("site", "plant-2")], &[]),
        ];
        let mut cam = scene("cam", 3);
        cam.devices.insert(("camera".into(), "/dev/video0".into()));
        cam.tunnels.insert("t1".into());
        let mut far = scene("far", 1);
        far.tunnels.insert("t1".into());
        let mut site2 = scene("site2", 1);
        site2.selectors.push(Selector {
            group: "g".into(),
            labels: BTreeMap::from([("site".into(), "plant-2".into())]),
            required: true,
        });
        let mut prefer = scene("prefer", 1);
        prefer.selectors.push(Selector {
            group: "g".into(),
            labels: BTreeMap::from([("site".into(), "plant-1".into())]),
            required: false,
        });
        let mut nowhere = scene("nowhere", 1);
        nowhere
            .devices
            .insert(("camera".into(), "/dev/video7".into()));
        let rows = after(
            &[],
            &plan(&[], &members, &[cam, far, site2, prefer, nowhere.clone()]),
        );
        assert_eq!(rows["cam"].as_deref(), Some("a"));
        assert_eq!(
            rows["far"].as_deref(),
            Some("a"),
            "tunnels keep it with cam"
        );
        assert_eq!(rows["site2"].as_deref(), Some("b"));
        assert_eq!(
            rows["prefer"].as_deref(),
            Some("a"),
            "preferred over less load"
        );
        assert_eq!(rows["nowhere"], None);
        let d = plan(&[], &members, &[nowhere]);
        let problem = d.set[0].problem.clone().unwrap();
        assert!(problem.contains("/dev/video7 not declared"), "{problem}");
        // Its owner no longer fits (the device went): it moves, or nowhere.
        let mut cam = scene("cam", 1);
        cam.devices.insert(("camera".into(), "/dev/video0".into()));
        let d = plan(
            &[row("cam", Some("a"))],
            &[member("a", &[], &[]), member("b", &[], &["/dev/video0"])],
            &[cam],
        );
        assert_eq!(d.set, vec![row("cam", Some("b"))]);
    }
}
