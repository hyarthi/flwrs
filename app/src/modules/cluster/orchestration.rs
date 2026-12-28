//! What being the assigner costs its instance: the time its work keeps a
//! thread busy (placement rounds, checks, measuring loads), counted as load
//! there, so placement and rebalancing leave room for it. `[cluster]
//! assigner_reserve` sets a least share on top.

use super::balance::{Load, TAU};
use super::capacity::Capacity;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::pin;
use std::time::{Duration, Instant};

/// The assigner's own load, as it writes it with the rebalancer's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub(crate) struct Orchestration {
    /// The assigner.
    pub instance_id: String,
    /// What its instance carries for the role, beside its scenes.
    pub load: Load,
}

impl Orchestration {
    /// From the rebalancer's state as stored.
    pub(crate) fn read(state: &serde_json::Value) -> Option<Self> {
        let it: Self = serde_json::from_value(state.get("orchestration")?.clone()).ok()?;
        it.load.sane().then_some(it)
    }

    /// The load `instance` carries for the role.
    pub(crate) fn on(this: Option<&Self>, instance: &str) -> Load {
        this.filter(|o| o.instance_id == instance)
            .map(|o| o.load)
            .unwrap_or_default()
    }
}

/// The load of `cores` spent on the role, at least `reserve` of `capacity`
/// in every respect (so a share kept free is free of any kind of load).
pub(crate) fn load(cores: f64, reserve: f64, capacity: &Capacity) -> Load {
    // Rounded: it's written when it changes.
    let cores = (cores * 100.0).round() / 100.0;
    Load {
        nodes: 0.0,
        events_per_second: capacity.events_per_second * reserve,
        bytes_per_second: capacity.bytes_per_second * reserve,
        cpu_cores: cores.max(capacity.cores * reserve),
        memory_bytes: capacity.memory_bytes as f64 * reserve,
    }
}

/// Busy time, smoothed into cores.
#[derive(Default)]
pub(crate) struct Meter {
    busy: Duration,
    cores: f64,
    sampled: Option<Instant>,
}

impl Meter {
    pub(crate) fn add(&mut self, busy: Duration) {
        self.busy += busy;
    }

    /// The cores used lately (an exponentially weighted mean over [`TAU`]).
    pub(crate) fn sample(&mut self, now: Instant) -> f64 {
        let Some(last) = self.sampled else {
            self.sampled = Some(now);
            return self.cores;
        };
        let passed = now.saturating_duration_since(last).as_secs_f64();
        // Rounds can follow each other closely; a sample takes a while.
        if passed < 1.0 {
            return self.cores;
        }
        let used = std::mem::take(&mut self.busy).as_secs_f64() / passed;
        let new = 1.0 - (-passed / TAU.as_secs_f64()).exp();
        self.cores += (used - self.cores) * new;
        self.sampled = Some(now);
        self.cores
    }
}

/// This instance's, while it's the assigner.
static METER: parking_lot::Mutex<Option<Meter>> = parking_lot::Mutex::new(None);

/// Adds time a thread was busy for the role.
pub(crate) fn spent(busy: Duration) {
    METER.lock().get_or_insert_default().add(busy);
}

pub(crate) fn cores() -> f64 {
    METER.lock().get_or_insert_default().sample(Instant::now())
}

/// Another instance has the role: measured afresh if it comes back.
pub(crate) fn reset() {
    *METER.lock() = None;
}

/// Runs `work`, counting the time it keeps its thread busy (not the time it
/// waits, e.g. for the database).
pub(crate) async fn measured<T>(work: impl Future<Output = T>) -> T {
    let mut work = pin!(work);
    std::future::poll_fn(|cx| {
        let start = Instant::now();
        let polled = work.as_mut().poll(cx);
        spent(start.elapsed());
        polled
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_time_becomes_cores() {
        let mut m = Meter::default();
        let start = Instant::now();
        assert_eq!(m.sample(start), 0.0);
        // Half a core for five minutes.
        for i in 1..=30 {
            m.add(Duration::from_secs(5));
            m.sample(start + Duration::from_secs(10 * i));
        }
        let cores = m.sample(start + Duration::from_secs(300));
        assert!((cores - 0.5).abs() < 0.01, "{cores}");
        // Idle again.
        let later = m.sample(start + Duration::from_secs(900));
        assert!(later < 0.01, "{later}");
    }

    #[test]
    fn the_reserve_is_a_least_share() {
        let capacity = Capacity {
            cores: 4.0,
            memory_bytes: 1000,
            events_per_second: 100.0,
            bytes_per_second: 10.0,
            ..Capacity::default()
        };
        assert_eq!(load(0.0, 0.0, &capacity), Load::default());
        assert_eq!(load(0.256, 0.0, &capacity).cpu_cores, 0.26);
        let l = load(0.25, 0.5, &capacity);
        assert_eq!((l.cpu_cores, l.memory_bytes), (2.0, 500.0));
        assert_eq!((l.events_per_second, l.bytes_per_second), (50.0, 5.0));
        assert_eq!(load(3.0, 0.5, &capacity).cpu_cores, 3.0);
    }

    #[test]
    fn it_reads_back_from_the_stored_state() {
        let it = Orchestration {
            instance_id: "a".into(),
            load: load(0.5, 0.0, &Capacity::default()),
        };
        let state = serde_json::json!({"mode": "auto", "orchestration": it});
        let read = Orchestration::read(&state).unwrap();
        assert_eq!(read, it);
        assert_eq!(Orchestration::on(Some(&read), "a"), it.load);
        assert_eq!(Orchestration::on(Some(&read), "b"), Load::default());
        assert_eq!(Orchestration::read(&serde_json::json!({})), None);
    }
}
