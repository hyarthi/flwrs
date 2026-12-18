//! The assigner's decision: which live instance runs each enabled scene.
//!
//! - **Filter:** an instance can run a scene when it meets every one of the
//!   scene's needs (`scene/placement.rs`): its local nodes' plugins' targets,
//!   the devices they claim (declared by the instance), its required label
//!   selectors, the server build features it uses (advertised by the
//!   instance: a cluster may mix builds during an upgrade).
//! - **Apart:** devices and local paths are held per instance, so a scene
//!   doesn't go where a scene placed already holds an overlapping one.
//! - **Together:** scenes joined by tunnels (a broadcast id in common) run on
//!   one instance, so they're placed as one, needing what all of them need.
//! - **Sticky:** a scene stays where it is while that instance is live and
//!   still fits; it moves only when it doesn't.
//! - **Spread:** a scene to place goes to the fitting instance that matches
//!   most of its preferred selectors, then runs the fewest scenes, then the
//!   fewest nodes (larger scenes placed first).
//! - **Unschedulable** scenes get a row without an instance, and the reason.

use super::backbone::Assignment;
use crate::modules::reservations::Resource;
use crate::modules::scene::placement::{Needs, exclusive_clash, nowhere};
use flwrs_plugin::package::Capabilities;
use std::collections::{BTreeMap, BTreeSet};

/// A live, active instance as the assigner sees it.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub id: String,
    pub caps: Capabilities,
    /// The build features it advertises.
    pub features: BTreeSet<String>,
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
    // What the scenes placed so far hold exclusively, per member: a unit
    // holding an overlapping device or local path goes elsewhere.
    let mut held: BTreeMap<&str, Vec<(String, Resource)>> = BTreeMap::new();
    let clash = |unit: &Unit, m: &Candidate, held: &BTreeMap<&str, Vec<(String, Resource)>>| {
        held.get(m.id.as_str())
            .and_then(|h| exclusive_clash(&unit.needs.exclusive, h))
    };
    let fits = |unit: &Unit, m: &Candidate, held: &BTreeMap<&str, Vec<(String, Resource)>>| {
        unit.needs.unmet(&m.caps, true).is_empty()
            && unit.needs.missing_features(Some(&m.features)).is_empty()
            && clash(unit, m, held).is_none()
    };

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
            .filter(|m| on.contains_key(m.id.as_str()) && fits(unit, m, &held))
            .max_by(|a, b| {
                on[a.id.as_str()]
                    .cmp(&on[b.id.as_str()])
                    .then(b.id.cmp(&a.id))
            });
        match keep {
            Some(m) => {
                held.entry(m.id.as_str())
                    .or_default()
                    .extend(unit.needs.exclusive.iter().cloned());
                place(unit.scenes.iter().copied(), &m.id, &mut load, &mut want)
            }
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
        // Scenes that must share an instance but hold the same thing.
        let inner = exclusive_clash(&unit.needs.exclusive, &unit.needs.exclusive);
        let best = members
            .iter()
            .filter(|m| inner.is_none() && fits(unit, m, &held))
            .min_by_key(|m| {
                let (scenes, nodes) = load[m.id.as_str()];
                (
                    std::cmp::Reverse(unit.needs.preference(&m.caps)),
                    scenes,
                    nodes,
                    m.id.clone(),
                )
            });
        match best {
            Some(m) => {
                held.entry(m.id.as_str())
                    .or_default()
                    .extend(unit.needs.exclusive.iter().cloned());
                place(unit.scenes.iter().copied(), &m.id, &mut load, &mut want)
            }
            None => {
                let caps: Vec<(String, Capabilities)> = members
                    .iter()
                    .map(|m| (m.id.clone(), m.caps.clone()))
                    .collect();
                let features: crate::modules::scene::placement::Features = members
                    .iter()
                    .map(|m| (m.id.clone(), m.features.clone()))
                    .collect();
                let problem = if let Some(inner) = &inner {
                    format!(
                        "its tunnels need it on one instance with a scene that holds what it holds ({inner})"
                    )
                } else if nowhere(&unit.needs, &caps, Some(&features)).is_none() {
                    // Every fitting member runs a scene holding what it holds.
                    let why: Vec<String> = members
                        .iter()
                        .filter_map(|m| clash(unit, m, &held).map(|c| format!("{}: {c}", m.id)))
                        .collect();
                    format!(
                        "every live instance that could run it runs a scene holding what it holds exclusively: {}",
                        why.join("; ")
                    )
                } else {
                    nowhere(&unit.needs, &caps, Some(&features))
                        .unwrap_or_else(|| "no live instance of the cluster can run it".into())
                };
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
            features: ["mapping-lua".to_string()].into(),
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

    fn camera(scene: &str, name: &str) -> (String, Resource) {
        (
            scene.to_string(),
            Resource {
                resource_type: crate::modules::reservations::ResourceType::Device,
                class: Some("camera".into()),
                key: name.into(),
            },
        )
    }

    #[test]
    fn scenes_holding_the_same_device_go_apart() {
        let members = [
            member("a", &[], &["/dev/video0"]),
            member("b", &[], &["/dev/video0"]),
        ];
        let with_cam = |id: &str| {
            let mut s = scene(id, 1);
            s.devices.insert(("camera".into(), "/dev/video0".into()));
            s.exclusive.push(camera(id, "/dev/video0"));
            s
        };
        // Both on a now: the first stays, the second moves.
        let current = [row("c1", Some("a")), row("c2", Some("a"))];
        let d = plan(&current, &members, &[with_cam("c1"), with_cam("c2")]);
        let rows = after(&current, &d);
        assert_eq!(rows["c1"].as_deref(), Some("a"));
        assert_eq!(rows["c2"].as_deref(), Some("b"));
        // A third has nowhere to go, and says why.
        let d = plan(
            &[],
            &members,
            &[with_cam("c1"), with_cam("c2"), with_cam("c3")],
        );
        let third = d.set.iter().find(|a| a.instance_id.is_none()).unwrap();
        let problem = third.problem.clone().unwrap();
        assert!(
            problem.contains("runs a scene holding what it holds exclusively")
                && problem.contains("camera device \"/dev/video0\""),
            "{problem}"
        );
        // Tunnel partners holding the same device: neither can run.
        let (mut t1, mut t2) = (with_cam("t1"), with_cam("t2"));
        t1.tunnels.insert("x".into());
        t2.tunnels.insert("x".into());
        let d = plan(&[], &members, &[t1, t2]);
        assert!(d.set.iter().all(|a| a.instance_id.is_none()), "{d:?}");
        assert!(
            d.set[0]
                .problem
                .as_deref()
                .unwrap()
                .contains("its tunnels need it on one instance"),
            "{d:?}"
        );
    }

    #[test]
    fn settings_needs_place_scenes_or_are_preferred() {
        let mut gpu = member("gpu", &[], &[]);
        gpu.caps.accelerators.insert("ort-gpu".into(), "1".into());
        let members = [member("a", &[], &[]), gpu];
        let with = |id: &str, falls_back: bool| {
            let mut s = scene(id, 1);
            s.settings.push((
                "node n".into(),
                flwrs_plugin::package::Needed {
                    pointer: "/device".into(),
                    value: "gpu".into(),
                    any_of: vec![
                        serde_json::from_value(serde_json::json!(
                            {"accelerators": {"ort-gpu": "*"}}
                        ))
                        .unwrap(),
                    ],
                    falls_back,
                },
            ));
            s
        };
        // Loaded so that spreading alone would pick a.
        let current = [row("x1", Some("gpu")), row("x2", Some("gpu"))];
        let scenes = [
            scene("x1", 1),
            scene("x2", 1),
            with("needs", false),
            with("prefers", true),
        ];
        let rows = after(&current, &plan(&current, &members, &scenes));
        assert_eq!(rows["needs"].as_deref(), Some("gpu"));
        assert_eq!(rows["prefers"].as_deref(), Some("gpu"));
        // Nowhere to meet it: a need is unschedulable, a preference isn't.
        let rows = after(
            &[],
            &plan(
                &[],
                &members[..1],
                &[with("needs", false), with("prefers", true)],
            ),
        );
        assert_eq!(rows["needs"], None);
        assert_eq!(rows["prefers"].as_deref(), Some("a"));
        let d = plan(&[], &members[..1], &[with("needs", false)]);
        let problem = d.set[0].problem.clone().unwrap();
        assert!(
            problem.contains("node n: device gpu needs accelerator ort-gpu"),
            "{problem}"
        );
    }

    /// A cluster of mixed builds (an upgrade, or flavours): a scene using a
    /// build feature goes only where it's advertised, and stays put there;
    /// with nowhere advertising it, it's unschedulable and says why.
    #[test]
    fn build_features_are_needs() {
        let mut old = member("old", &[], &[]);
        old.features.clear();
        let members = [old, member("new", &[], &[])];
        let mut lua = scene("lua", 1);
        lua.features.insert("mapping-lua".into());
        // Sticky on an instance that lacks it: moved.
        let current = [row("lua", Some("old"))];
        let rows = after(&current, &plan(&current, &members, &[lua.clone()]));
        assert_eq!(rows["lua"].as_deref(), Some("new"));
        let d = plan(&[], &members[..1], &[lua]);
        assert_eq!(d.set[0].instance_id, None);
        let problem = d.set[0].problem.clone().unwrap();
        assert!(
            problem.contains("old: a build with feature mapping-lua"),
            "{problem}"
        );
    }
}
