//! Autoscaling cool scenes' nodes (`replicas.max` above `min`): the
//! assigner's choice of each node's replica count, by its backlog (the
//! events waiting in its shared queue, as the instances running it report)
//! against its target per replica. Up at once by what the backlog needs (up
//! to `max`); down by one only after the backlog has stayed low enough for
//! `scale_down_after` (and again before each next one).
//!
//! Pure but for the time it's given; the assigner keeps a [`Scaler`] across
//! rounds (a new assigner starts its waits over).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// What one node is scaled by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bounds {
    pub min: u32,
    pub max: u32,
    /// Events waiting per replica it aims at (at least 1).
    pub target: u64,
    /// How long its backlog stays low before it loses a replica.
    pub down_after: Duration,
}

impl Bounds {
    /// The replicas a backlog needs, within the bounds.
    pub(crate) fn needed(&self, backlog: u64) -> u32 {
        let n = backlog.div_ceil(self.target.max(1));
        (n.min(u32::MAX as u64) as u32).clamp(self.min, self.max)
    }
}

/// The assigner's memory between rounds: since when each node's backlog
/// has been low enough to lose a replica.
#[derive(Debug, Default)]
pub(crate) struct Scaler {
    low_since: BTreeMap<(String, String), Instant>,
}

impl Scaler {
    /// The count `scene`'s `node` should run: `current` (what runs now, as
    /// placed) moved by `backlog` (`None`: not reported, kept as it is).
    pub(crate) fn decide(
        &mut self,
        scene: &str,
        node: &str,
        current: u32,
        backlog: Option<u64>,
        bounds: Bounds,
        now: Instant,
    ) -> u32 {
        let key = (scene.to_string(), node.to_string());
        let current = current.clamp(bounds.min, bounds.max);
        let Some(backlog) = backlog else {
            self.low_since.remove(&key);
            return current;
        };
        let needed = bounds.needed(backlog);
        if needed >= current {
            self.low_since.remove(&key);
            return needed;
        }
        let since = *self.low_since.entry(key.clone()).or_insert(now);
        if now.duration_since(since) >= bounds.down_after {
            // Another wait before the next one.
            self.low_since.insert(key, now);
            current - 1
        } else {
            current
        }
    }

    /// Forgets nodes no longer scaled.
    pub(crate) fn retain(&mut self, keep: impl Fn(&str, &str) -> bool) {
        self.low_since.retain(|(s, n), _| keep(s, n));
    }
}

/// A cool node's backlog from the instances' status reports (their
/// directors' overviews, as JSON): the largest any fresh report gives (they
/// count one shared queue, each at its own moment).
pub(crate) fn backlogs(reports: &[serde_json::Value]) -> BTreeMap<(String, String), u64> {
    let mut out: BTreeMap<(String, String), u64> = BTreeMap::new();
    for report in reports {
        let Some(scenes) = report["scenes"].as_array() else {
            continue;
        };
        for scene in scenes {
            let (Some(id), Some(nodes)) =
                (scene["scene_id"].as_str(), scene["backlogs"].as_object())
            else {
                continue;
            };
            for (node, n) in nodes {
                if let Some(n) = n.as_u64() {
                    let e = out.entry((id.to_string(), node.clone())).or_default();
                    *e = (*e).max(n);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: Bounds = Bounds {
        min: 1,
        max: 5,
        target: 100,
        down_after: Duration::from_secs(300),
    };

    #[test]
    fn up_at_once_down_one_at_a_time() {
        let mut s = Scaler::default();
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        // 350 waiting: four replicas at once.
        assert_eq!(s.decide("s", "n", 1, Some(350), B, at(0)), 4);
        // Past max: capped.
        assert_eq!(s.decide("s", "n", 4, Some(10_000), B, at(5)), 5);
        // Drained: nothing until the wait is over, then one.
        assert_eq!(s.decide("s", "n", 5, Some(0), B, at(10)), 5);
        assert_eq!(s.decide("s", "n", 5, Some(0), B, at(200)), 5);
        assert_eq!(s.decide("s", "n", 5, Some(0), B, at(310)), 4);
        // The next one waits again.
        assert_eq!(s.decide("s", "n", 4, Some(0), B, at(320)), 4);
        assert_eq!(s.decide("s", "n", 4, Some(0), B, at(611)), 3);
        // A burst in between starts the wait over.
        assert_eq!(s.decide("s", "n", 3, Some(250), B, at(620)), 3);
        assert_eq!(s.decide("s", "n", 3, Some(0), B, at(630)), 3);
        assert_eq!(s.decide("s", "n", 3, Some(0), B, at(900)), 3);
        assert_eq!(s.decide("s", "n", 3, Some(0), B, at(931)), 2);
    }

    #[test]
    fn bounds_and_unknown_backlogs() {
        let mut s = Scaler::default();
        let now = Instant::now();
        // Unreported: kept, but within the bounds (settings may have changed).
        assert_eq!(s.decide("s", "n", 9, None, B, now), 5);
        assert_eq!(s.decide("s", "n", 0, None, B, now), 1);
        assert_eq!(B.needed(0), 1);
        assert_eq!(B.needed(100), 1);
        assert_eq!(B.needed(101), 2);
    }

    #[test]
    fn backlogs_are_read_from_reports() {
        let reports = [
            serde_json::json!({"scenes": [{"scene_id": "a", "backlogs": {"n": 40}}]}),
            serde_json::json!({"scenes": [{"scene_id": "a", "backlogs": {"n": 70, "m": 1}}, {"scene_id": "b"}]}),
            serde_json::json!({"other": true}),
        ];
        let b = backlogs(&reports);
        assert_eq!(b[&("a".into(), "n".into())], 70);
        assert_eq!(b[&("a".into(), "m".into())], 1);
        assert_eq!(b.len(), 2);
    }
}
