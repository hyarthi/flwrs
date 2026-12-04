//! The crop and filter nodes: which objects they take, and a crop's region
//! of the frame per object.

use super::config::{ClassRef, CropConfig, FilterConfig, KeypointCondition, KeypointRef};
use crate::frame::Rect;
use crate::results::Object;
use std::f32::consts::PI;

/// A region a crop node cut: where, and the index of its object in the
/// crop's input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub rect: Rect,
    pub parent: usize,
}

fn class_matches(classes: &[ClassRef], o: &Object) -> bool {
    classes.is_empty()
        || classes.iter().any(|c| match c {
            ClassRef::Id(id) => o.class_id == *id,
            ClassRef::Label(l) => o.class_name.as_deref() == Some(l.as_str()),
        })
}

/// Whether the object's keypoints meet the condition.
fn meets(o: &Object, c: &KeypointCondition) -> bool {
    let seen = |r: &KeypointRef| {
        r.index()
            .and_then(|i| o.keypoints.get(i))
            .filter(|k| k.confidence >= c.min_confidence)
    };
    let Some(k) = seen(&c.keypoint) else {
        return false;
    };
    let (w, h) = (o.bbox[2] - o.bbox[0], o.bbox[3] - o.bbox[1]);
    let (dy, dx) = (c.margin * h, c.margin * w);
    // Each keypoint named must be seen, and `k` on the right side of it.
    let holds = |other: &Option<KeypointRef>, side: &dyn Fn(f32, f32) -> bool| {
        other
            .as_ref()
            .is_none_or(|r| seen(r).is_some_and(|p| side(p.x, p.y)))
    };
    holds(&c.above, &|_, y| k.y < y - dy)
        && holds(&c.below, &|_, y| k.y > y + dy)
        && holds(&c.left_of, &|x, _| k.x < x - dx)
        && holds(&c.right_of, &|x, _| k.x > x + dx)
}

/// What a crop or filter node takes: objects of these classes, at least this
/// confident, whose keypoints meet every condition.
struct Selection<'a> {
    classes: &'a [ClassRef],
    min_confidence: f32,
    keypoints: &'a [KeypointCondition],
    max: usize,
}

/// Indices of the objects selected, the highest confidence first (ties in
/// input order), at most `max`.
fn select(objects: &[Object], s: &Selection) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..objects.len())
        .filter(|&i| {
            let o = &objects[i];
            class_matches(s.classes, o)
                && o.confidence >= s.min_confidence
                && s.keypoints.iter().all(|c| meets(o, c))
        })
        .collect();
    idx.sort_by(|a, b| objects[*b].confidence.total_cmp(&objects[*a].confidence));
    idx.truncate(s.max);
    idx
}

/// A filter node: the objects it keeps (in its order: highest confidence
/// first).
pub fn filter(f: &FilterConfig, objects: &[Object]) -> Vec<Object> {
    let s = Selection {
        classes: &f.classes,
        min_confidence: f.min_confidence.unwrap_or(0.0),
        keypoints: &f.keypoints,
        max: f.max.unwrap_or(usize::MAX),
    };
    select(objects, &s)
        .into_iter()
        .map(|i| objects[i].clone())
        .collect()
}

/// A crop node: a region per object it takes. Objects without the keypoints
/// its settings name, or whose region has no area or is under `min_size`,
/// get none.
pub fn regions(c: &CropConfig, objects: &[Object]) -> Vec<Region> {
    let s = Selection {
        classes: &c.classes,
        min_confidence: 0.0,
        keypoints: &c.keypoints,
        max: c.max,
    };
    select(objects, &s)
        .into_iter()
        .filter_map(|i| {
            let rect = rect(c, &objects[i])?;
            if c.min_size.is_some_and(|m| rect.w.min(rect.h) < m) {
                return None;
            }
            Some(Region { rect, parent: i })
        })
        .collect()
}

/// The region for one object (MediaPipe-style regions of interest from
/// keypoints included).
pub fn rect(c: &CropConfig, o: &Object) -> Option<Rect> {
    let kp = |r: &KeypointRef| {
        r.index()
            .and_then(|i| o.keypoints.get(i))
            .map(|k| (k.x, k.y))
    };
    let (mut cx, mut cy) = ((o.bbox[0] + o.bbox[2]) / 2.0, (o.bbox[1] + o.bbox[3]) / 2.0);
    let (mut w, mut h) = (o.bbox[2] - o.bbox[0], o.bbox[3] - o.bbox[1]);
    if let Some(k) = &c.center_keypoint {
        (cx, cy) = kp(k)?;
    }
    if let Some([a, b]) = &c.size_keypoints {
        let ((ax, ay), (bx, by)) = (kp(a)?, kp(b)?);
        let d = ((ax - bx).powi(2) + (ay - by).powi(2)).sqrt() * 2.0;
        (w, h) = (d, d);
    }
    let mut rotation = 0.0;
    if let Some(r) = &c.rotate {
        let ((x0, y0), (x1, y1)) = (kp(&r.from)?, kp(&r.to)?);
        rotation = r.angle.to_radians() - (-(y1 - y0)).atan2(x1 - x0);
        rotation -= 2.0 * PI * ((rotation + PI) / (2.0 * PI)).floor();
    }
    if c.square {
        let m = w.max(h);
        (w, h) = (m, m);
    }
    if let Some(aspect) = c.aspect {
        if w / h > aspect {
            h = w / aspect;
        } else {
            w = h * aspect;
        }
    }
    // Shift along the region's own y axis, then scale.
    let (sin, cos) = rotation.sin_cos();
    cx += -sin * c.shift_y * h;
    cy += cos * c.shift_y * h;
    let rect = Rect {
        cx,
        cy,
        w: w * c.scale,
        h: h * c.scale,
        rotation,
    };
    rect.is_usable().then_some(rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::config::Rotate;
    use crate::results::Keypoint;

    fn obj(class_id: u32, confidence: f32, bbox: [f32; 4], kps: &[(f32, f32)]) -> Object {
        Object {
            tracker_id: None,
            class_id,
            class_name: Some(["person", "dog"][class_id as usize % 2].into()),
            confidence,
            bbox,
            keypoints: kps
                .iter()
                .map(|&(x, y)| Keypoint {
                    x,
                    y,
                    confidence: 1.0,
                })
                .collect(),
            children: vec![],
        }
    }

    fn crop(v: serde_json::Value) -> CropConfig {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn objects_are_chosen_by_class_and_confidence() {
        let objects = [
            obj(0, 0.5, [0.0, 0.0, 10.0, 10.0], &[]),
            obj(1, 0.9, [0.0, 0.0, 10.0, 10.0], &[]),
            obj(0, 0.7, [0.0, 0.0, 10.0, 10.0], &[]),
        ];
        let parents = |c: CropConfig| {
            regions(&c, &objects)
                .iter()
                .map(|r| r.parent)
                .collect::<Vec<_>>()
        };
        assert_eq!(parents(crop(serde_json::json!({}))), [1, 2, 0]);
        assert_eq!(
            parents(crop(serde_json::json!({"classes": ["person"]}))),
            [2, 0]
        );
        assert_eq!(
            parents(crop(serde_json::json!({"classes": [1, 0], "max": 2}))),
            [1, 2]
        );
        let f: FilterConfig =
            serde_json::from_value(serde_json::json!({"min_confidence": 0.6})).unwrap();
        assert_eq!(
            filter(&f, &objects)
                .iter()
                .map(|o| o.confidence)
                .collect::<Vec<_>>(),
            [0.9, 0.7]
        );
    }

    /// A person 100 px tall: keypoints 0 a wrist, 1 an elbow, 2 a hip.
    fn arm(wrist_y: f32, wrist_confidence: f32) -> Object {
        let mut o = obj(
            0,
            0.9,
            [0.0, 0.0, 50.0, 100.0],
            &[(20.0, wrist_y), (30.0, 50.0), (25.0, 80.0)],
        );
        o.keypoints[0].confidence = wrist_confidence;
        o
    }

    #[test]
    fn objects_are_chosen_by_their_keypoints() {
        // Raised (wrist above the elbow), lowered, raised but barely seen.
        let objects = [arm(20.0, 0.9), arm(70.0, 0.9), arm(20.0, 0.1)];
        let kept = |conditions: serde_json::Value| {
            let c = crop(serde_json::json!({"keypoints": conditions}));
            let mut p: Vec<usize> = regions(&c, &objects).iter().map(|r| r.parent).collect();
            p.sort();
            p
        };
        assert_eq!(kept(serde_json::json!([])), [0, 1, 2]);
        // Seen at all (default 0.3), then a stricter confidence.
        assert_eq!(kept(serde_json::json!([{"keypoint": 0}])), [0, 1]);
        assert_eq!(
            kept(serde_json::json!([{"keypoint": 0, "min_confidence": 0.95}])),
            [0usize; 0]
        );
        assert_eq!(kept(serde_json::json!([{"keypoint": 0, "above": 1}])), [0]);
        assert_eq!(kept(serde_json::json!([{"keypoint": 0, "below": 1}])), [1]);
        // A margin of a share of the box height: 30 px above the elbow is
        // more than 0.2 (20 px), not more than 0.4 (40 px).
        assert_eq!(
            kept(serde_json::json!([{"keypoint": 0, "above": 1, "margin": 0.2}])),
            [0]
        );
        assert_eq!(
            kept(serde_json::json!([{"keypoint": 0, "above": 1, "margin": 0.4}])),
            [0usize; 0]
        );
        // Left and right as the frame shows them (x 20 vs 30).
        assert_eq!(
            kept(serde_json::json!([{"keypoint": 0, "left_of": 1}])),
            [0, 1]
        );
        assert_eq!(
            kept(serde_json::json!([{"keypoint": 0, "right_of": 1}])),
            [0usize; 0]
        );
        // All conditions must hold; one naming a keypoint it hasn't, none.
        assert_eq!(
            kept(serde_json::json!([{"keypoint": 0, "above": 2}, {"keypoint": 0, "above": 1}])),
            [0]
        );
        assert_eq!(
            kept(serde_json::json!([{"keypoint": 0, "above": 9}])),
            [0usize; 0]
        );
        // The filter node takes the same conditions.
        let f: FilterConfig =
            serde_json::from_value(serde_json::json!({"keypoints": [{"keypoint": 0, "above": 1}]}))
                .unwrap();
        assert_eq!(filter(&f, &objects), [objects[0].clone()]);
    }

    #[test]
    fn regions_under_min_size_are_left_out() {
        let objects = [
            obj(0, 0.9, [0.0, 0.0, 20.0, 40.0], &[]),
            obj(0, 0.8, [0.0, 0.0, 60.0, 80.0], &[]),
        ];
        let parents = |c: CropConfig| {
            regions(&c, &objects)
                .iter()
                .map(|r| r.parent)
                .collect::<Vec<_>>()
        };
        assert_eq!(parents(crop(serde_json::json!({"min_size": 30}))), [1]);
        // The shorter side, after scaling.
        assert_eq!(
            parents(crop(serde_json::json!({"min_size": 30, "scale": 2.0}))),
            [0, 1]
        );
        assert_eq!(
            parents(crop(serde_json::json!({"min_size": 61}))),
            [0usize; 0]
        );
    }

    #[test]
    fn regions_from_boxes() {
        let o = obj(0, 1.0, [10.0, 20.0, 30.0, 60.0], &[]);
        let r = rect(&crop(serde_json::json!({})), &o).unwrap();
        assert_eq!(
            (r.cx, r.cy, r.w, r.h, r.rotation),
            (20.0, 40.0, 20.0, 40.0, 0.0)
        );
        let r = rect(&crop(serde_json::json!({"square": true, "scale": 1.5})), &o).unwrap();
        assert_eq!((r.w, r.h), (60.0, 60.0));
        // Top-down pose: w / h = 0.75, the short side grown.
        let r = rect(&crop(serde_json::json!({"aspect": 0.75})), &o).unwrap();
        assert_eq!((r.w, r.h), (30.0, 40.0));
        let r = rect(&crop(serde_json::json!({"shift_y": -0.5})), &o).unwrap();
        assert_eq!(r.cy, 20.0);
        assert!(
            rect(
                &crop(serde_json::json!({})),
                &obj(0, 1.0, [5.0, 5.0, 5.0, 9.0], &[])
            )
            .is_none()
        );
    }

    #[test]
    fn regions_from_keypoints_rotate() {
        // A wrist at (50, 50) and a middle-finger base straight right of it
        // at (60, 50): turned to point up (90 degrees), a quarter turn.
        let o = obj(
            0,
            1.0,
            [40.0, 40.0, 60.0, 60.0],
            &[(50.0, 50.0), (55.0, 45.0), (60.0, 50.0)],
        );
        let c = CropConfig {
            rotate: Some(Rotate {
                from: KeypointRef::Index(0),
                to: KeypointRef::Index(2),
                angle: 90.0,
            }),
            center_keypoint: Some(KeypointRef::Index(0)),
            size_keypoints: Some([KeypointRef::Index(0), KeypointRef::Index(2)]),
            ..crop(serde_json::json!({}))
        };
        let r = rect(&c, &o).unwrap();
        assert!(
            (r.rotation - std::f32::consts::FRAC_PI_2).abs() < 1e-5,
            "{}",
            r.rotation
        );
        assert_eq!((r.cx, r.cy, r.w, r.h), (50.0, 50.0, 20.0, 20.0));
        // Without the keypoints it names: no region.
        assert!(rect(&c, &obj(0, 1.0, [0.0, 0.0, 9.0, 9.0], &[(1.0, 1.0)])).is_none());
    }
}
