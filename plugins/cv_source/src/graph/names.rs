//! Keypoint names: what the objects leaving a node call their keypoints (the
//! layout of the model they come from, through trackers and filters), and
//! the crop and filter settings that name keypoints turned into numbers.

use super::config::{GraphConfig, KeypointRef, NodeConfig};
use crate::keypoints;
use std::collections::BTreeMap;

/// What's known about the keypoints of the objects a node puts out.
#[derive(Clone, Debug, PartialEq)]
pub struct Known {
    /// The model node they come from.
    pub model: String,
    /// Their names, if the model has a `keypoint_layout`.
    pub names: Option<Vec<String>>,
    /// How many there are, if known (the layout's or the decoder's).
    pub count: Option<usize>,
}

/// The node linked to `id`'s `objects` input.
fn feeder<'a>(graph: &'a GraphConfig, id: &str) -> Option<&'a str> {
    let to = format!("{id}.objects");
    graph
        .links
        .iter()
        .find(|l| l.to == to)
        .and_then(|l| l.from.split_once('.'))
        .map(|(n, _)| n)
}

/// What the objects leaving `id` are known to carry: a model's own, or what
/// a tracker or filter passes on. `None` for other nodes, or a model with
/// no keypoints at all.
pub fn of(graph: &GraphConfig, id: &str) -> Option<Known> {
    let mut at = id;
    // At most one step per node, so a link that points back can't loop.
    for _ in 0..=graph.nodes.len() {
        match graph.nodes.get(at)? {
            NodeConfig::Model(m) => {
                let names = m
                    .keypoint_layout
                    .as_deref()
                    .and_then(keypoints::layout)
                    .map(|l| l.points);
                let count = names
                    .as_ref()
                    .map(Vec::len)
                    .or_else(|| m.decode.keypoint_count());
                return (names.is_some() || count.is_some_and(|n| n > 0)).then(|| Known {
                    model: at.to_string(),
                    names,
                    count,
                });
            }
            NodeConfig::Tracker(_) | NodeConfig::Filter(_) => at = feeder(graph, at)?,
            _ => return None,
        }
    }
    None
}

/// Every node whose objects carry named keypoints, with the names: what an
/// editor offers for a crop's or filter's keypoint settings.
pub fn all(graph: &GraphConfig) -> BTreeMap<String, Vec<String>> {
    graph
        .nodes
        .keys()
        .filter_map(|id| Some((id.clone(), of(graph, id)?.names?)))
        .collect()
}

/// Turns the keypoint names in crop and filter settings into numbers, by
/// the layout of the model their objects come from, and checks numbers
/// against how many keypoints there are. Every problem is returned.
pub fn resolve(graph: &mut GraphConfig) -> Vec<String> {
    let known: BTreeMap<String, Option<Known>> = graph
        .nodes
        .keys()
        .map(|id| (id.clone(), feeder(graph, id).and_then(|f| of(graph, f))))
        .collect();
    let mut problems = vec![];
    for (id, node) in graph.nodes.iter_mut() {
        let refs = match node {
            NodeConfig::Crop(c) => c.keypoint_refs_mut(),
            NodeConfig::Filter(f) => f.keypoint_refs_mut(),
            _ => continue,
        };
        let known = known.get(id).cloned().flatten();
        for (place, r) in refs {
            if let Some(problem) = resolve_one(r, known.as_ref()) {
                problems.push(format!("nodes.{id}: {place}: {problem}"));
            }
        }
    }
    problems
}

fn resolve_one(r: &mut KeypointRef, known: Option<&Known>) -> Option<String> {
    match (&*r, known) {
        (
            KeypointRef::Index(i),
            Some(Known {
                model,
                count: Some(n),
                ..
            }),
        ) if i >= n => Some(format!(
            "keypoint {i} is past the {n} keypoints of nodes.{model}"
        )),
        (KeypointRef::Index(_), _) => None,
        (KeypointRef::Name(name), None) => Some(format!(
            "keypoint {name:?}: names need objects with keypoints from a model with a keypoint_layout"
        )),
        (
            KeypointRef::Name(name),
            Some(Known {
                model, names: None, ..
            }),
        ) => Some(format!(
            "keypoint {name:?}: nodes.{model} has no keypoint_layout, so its keypoints have numbers only"
        )),
        (
            KeypointRef::Name(name),
            Some(Known {
                model,
                names: Some(names),
                ..
            }),
        ) => match names.iter().position(|n| n == name) {
            Some(i) => {
                *r = KeypointRef::Index(i);
                None
            }
            None => Some(format!(
                "keypoint {name:?} isn't in the keypoint_layout of nodes.{model}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::config::NodeConfig;
    use serde_json::{Value, json};

    fn graph(crop: Value, layout: Option<&str>) -> GraphConfig {
        let mut pose = json!({"type": "model", "model": "p.onnx",
            "pre": {"width": 8, "height": 8, "resize": "stretch", "color": "rgb", "dtype": "i32", "layout": "nhwc"},
            "decode": {"type": "movenet", "output": "o", "multi": true}});
        if let Some(l) = layout {
            pose["keypoint_layout"] = json!(l);
        }
        serde_json::from_value(json!({
            "nodes": {"camera": {"type": "source"}, "pose": pose,
                "people": {"type": "tracker"}, "raised": {"type": "filter"}, "roi": crop},
            "links": [{"from": "camera.frame", "to": "pose.frame"},
                {"from": "pose.objects", "to": "people.objects"},
                {"from": "people.objects", "to": "raised.objects"},
                {"from": "raised.objects", "to": "roi.objects"},
                {"from": "camera.frame", "to": "roi.frame"}]
        }))
        .unwrap()
    }

    fn crop_of(g: &GraphConfig) -> &crate::graph::config::CropConfig {
        match &g.nodes["roi"] {
            NodeConfig::Crop(c) => c,
            _ => unreachable!(),
        }
    }

    #[test]
    fn names_come_from_the_model_through_trackers_and_filters() {
        let g = graph(json!({"type": "crop"}), Some("coco17"));
        let names = all(&g);
        assert_eq!(names["pose"][9], "left_wrist");
        assert_eq!(names["people"], names["pose"]);
        assert_eq!(names["raised"], names["pose"]);
        assert!(!names.contains_key("roi") && !names.contains_key("camera"));
        // Without a layout: a count (the decoder's), no names.
        let g = graph(json!({"type": "crop"}), None);
        assert!(all(&g).is_empty());
        assert_eq!(of(&g, "people").unwrap().count, Some(17));
    }

    #[test]
    fn names_become_numbers() {
        let mut g = graph(
            json!({"type": "crop", "center_keypoint": "left_wrist",
                "size_keypoints": ["left_elbow", 9],
                "rotate": {"from": "left_elbow", "to": "left_wrist", "angle": 90},
                "keypoints": [{"keypoint": "left_wrist", "above": "left_elbow"}]}),
            Some("coco17"),
        );
        assert_eq!(resolve(&mut g), Vec::<String>::new());
        let c = crop_of(&g);
        assert_eq!(c.center_keypoint, Some(KeypointRef::Index(9)));
        assert_eq!(
            c.size_keypoints,
            Some([KeypointRef::Index(7), KeypointRef::Index(9)])
        );
        let r = c.rotate.as_ref().unwrap();
        assert_eq!(
            (&r.from, &r.to),
            (&KeypointRef::Index(7), &KeypointRef::Index(9))
        );
        assert_eq!(c.keypoints[0].keypoint, KeypointRef::Index(9));
        assert_eq!(c.keypoints[0].above, Some(KeypointRef::Index(7)));
    }

    #[test]
    fn unknown_names_and_numbers_past_the_layout_are_refused() {
        let crop = json!({"type": "crop", "center_keypoint": "left_paw",
            "keypoints": [{"keypoint": 17}]});
        let p = resolve(&mut graph(crop.clone(), Some("coco17")));
        assert_eq!(
            p,
            [
                "nodes.roi: center_keypoint: keypoint \"left_paw\" isn't in the keypoint_layout of nodes.pose",
                "nodes.roi: keypoints[0]: keypoint 17 is past the 17 keypoints of nodes.pose",
            ]
        );
        let p = resolve(&mut graph(crop, None));
        assert!(p[0].contains("nodes.pose has no keypoint_layout"), "{p:?}");
        // A crop whose objects have no keypoints at all.
        let mut g = graph(json!({"type": "crop", "center_keypoint": "nose"}), None);
        g.links.retain(|l| l.to != "roi.objects");
        assert!(resolve(&mut g)[0].contains("names need objects with keypoints"));
    }
}
