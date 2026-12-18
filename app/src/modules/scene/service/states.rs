//! Scenes' run states as the overview reads them (`scene_states`): each
//! instance's director reports its own scenes (`watch_states`), writing
//! only what changed, so the overview counts and pages them by queries
//! instead of asking every scene.

use super::{Service, ServiceError};
use crate::modules::director::handle::{SceneState, SceneSummary};
use crate::storage::{Alive, AttentionRow, PageQuery, StateCounts, StateRow};
use std::collections::HashMap;
use std::time::Duration;

/// Own rows written again this often, whatever changed: in a cluster, a
/// scene's row is its latest reporter's, so after a move the new owner's
/// must win over one the old owner wrote late.
const REFRESH: Duration = Duration::from_secs(30);

/// A scene's row as its instance's director sees it; `None`: stopped (no
/// row).
pub(crate) fn state_row(s: &SceneSummary, instance_id: &str) -> Option<StateRow> {
    let (state, level, reason) = match s.state {
        SceneState::Failed => (
            "FAILED",
            Some("danger"),
            Some(format!("failed to start ({})", plural(s.errors, "error"))),
        ),
        SceneState::Waiting => (
            "WAITING",
            Some("warn"),
            Some(if s.errors > 0 {
                format!(
                    "waiting: {}, retrying",
                    plural(s.errors, "pre-flight problem")
                )
            } else {
                "waiting for its pre-flight check".into()
            }),
        ),
        SceneState::Running if s.running_nodes < s.nodes => (
            "RUNNING",
            Some("warn"),
            Some(format!(
                "{} of {} nodes not connected",
                s.nodes - s.running_nodes,
                s.nodes
            )),
        ),
        SceneState::Running => ("RUNNING", None, None),
        _ => return None,
    };
    Some(StateRow {
        scene_id: s.scene_id.clone(),
        instance_id: instance_id.into(),
        state: state.into(),
        level: level.map(String::from),
        reason,
    })
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// This instance's id in the rows ("" on a single server).
fn me() -> &'static str {
    crate::modules::cluster::instance_id().unwrap_or_default()
}

/// Whose rows count: every row on a single server, the live instances' in
/// a cluster (a dead one's scenes are taken as not running).
fn alive() -> Alive {
    if !crate::modules::cluster::enabled() {
        return None;
    }
    let mut ids: Vec<String> = crate::modules::cluster::placement()
        .map(|p| p.members.into_iter().map(|(id, _)| id).collect())
        .unwrap_or_default();
    if !ids.iter().any(|id| id == me()) {
        ids.push(me().into());
    }
    Some(ids)
}

impl Service {
    /// The scenes counted by state.
    pub(crate) async fn state_counts(&self) -> Result<StateCounts, ServiceError> {
        Ok(self.conn().await?.state_counts(alive()).await?)
    }

    /// A page of what needs attention: errors first, then by scene name.
    pub(crate) async fn attention_page(
        &self,
        q: &PageQuery,
    ) -> Result<(Vec<AttentionRow>, i64), ServiceError> {
        Ok(self.conn().await?.attention_page(q, alive()).await?)
    }

    /// Writes the changes in `summaries` (this instance's director's) to
    /// the stored states; `last` holds what was written before.
    pub(crate) async fn report_states(
        &self,
        summaries: &[SceneSummary],
        last: &mut HashMap<String, StateRow>,
        refresh: bool,
    ) -> Result<(), ServiceError> {
        let me = me();
        let now: HashMap<String, StateRow> = summaries
            .iter()
            .filter_map(|s| state_row(s, me))
            .map(|r| (r.scene_id.clone(), r))
            .collect();
        let mut conn = self.conn().await?;
        for (id, row) in &now {
            if refresh || last.get(id) != Some(row) {
                conn.put_state(row).await?;
            }
        }
        for id in last.keys().filter(|id| !now.contains_key(*id)) {
            conn.delete_state(id, me).await?;
        }
        *last = now;
        Ok(())
    }

    /// Keeps this instance's stored states up to date (started once at
    /// start-up): its rows from before are dropped, then its director is
    /// asked every `interval`.
    pub(crate) fn watch_states(&'static self, interval: Duration) {
        tokio::spawn(async move {
            let me = crate::modules::cluster::instance_id();
            let cleared =
                async { Ok::<_, ServiceError>(self.conn().await?.clear_states(me).await?) };
            if let Err(e) = cleared.await {
                log::warn!("Scene states: couldn't clear the previous run's: {e}");
            }
            let mut last = HashMap::new();
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut refreshed = tokio::time::Instant::now();
            let mut failed = false;
            loop {
                ticker.tick().await;
                let Ok(Ok(overview)) =
                    tokio::time::timeout(interval, self.director.overview()).await
                else {
                    continue;
                };
                let refresh = failed || refreshed.elapsed() >= REFRESH;
                if refresh {
                    refreshed = tokio::time::Instant::now();
                }
                match self
                    .report_states(&overview.scenes, &mut last, refresh)
                    .await
                {
                    Ok(()) => failed = false,
                    Err(e) => {
                        if !failed {
                            log::warn!("Scene states: couldn't write them: {e}");
                        }
                        failed = true;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(state: SceneState, nodes: usize, running: usize, errors: usize) -> SceneSummary {
        SceneSummary {
            scene_id: "s".into(),
            state,
            nodes,
            running_nodes: running,
            errors,
            emitted: 0,
            received: 0,
            dropped: 0,
            instance_id: None,
            sample_time: None,
            stale: false,
        }
    }

    #[test]
    fn rows_say_what_needs_attention() {
        let row = |s| state_row(&s, "").map(|r| (r.state, r.level, r.reason));
        assert_eq!(row(summary(SceneState::Stopped, 2, 0, 0)), None);
        assert_eq!(
            row(summary(SceneState::Running, 2, 2, 0)),
            Some(("RUNNING".into(), None, None))
        );
        assert_eq!(
            row(summary(SceneState::Running, 3, 1, 0)),
            Some((
                "RUNNING".into(),
                Some("warn".into()),
                Some("2 of 3 nodes not connected".into())
            ))
        );
        assert_eq!(
            row(summary(SceneState::Failed, 2, 0, 1)),
            Some((
                "FAILED".into(),
                Some("danger".into()),
                Some("failed to start (1 error)".into())
            ))
        );
        assert_eq!(
            row(summary(SceneState::Waiting, 2, 0, 2))
                .unwrap()
                .2
                .as_deref(),
            Some("waiting: 2 pre-flight problems, retrying")
        );
    }
}
