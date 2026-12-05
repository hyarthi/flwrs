//! Which events are on their way, and what a phase measured: every time is
//! nanoseconds on this process's monotonic clock (`Clock`).

use hdrhistogram::Histogram;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;

/// The one clock events are timed on.
#[derive(Clone, Copy)]
pub struct Clock {
    start: Instant,
    /// Wall-clock time at `start` (ns since the epoch), for remote timestamps.
    wall_start_ns: i128,
}

impl Clock {
    pub fn new() -> Self {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        Self {
            start: Instant::now(),
            wall_start_ns: wall.as_nanos() as i128,
        }
    }
    pub fn now(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }
    /// A wall-clock time (ns since the epoch) on this clock.
    pub fn wall_to_clock(&self, wall_ns: i128) -> i128 {
        wall_ns - self.wall_start_ns
    }
}

struct Pending {
    sent: u64,
    seen: u32,
    measured: bool,
}

#[derive(Default)]
struct Counts {
    sent: u64,
    failed: u64,
    refused: u64,
    completed: u64,
    copies: u64,
    duplicates: u64,
    late: u64,
    timed_out: u64,
    arrivals: u64,
    skipped: u64,
}

struct Inner {
    pending: HashMap<u64, Pending>,
    measuring: bool,
    window: (u64, u64),
    counts: Counts,
    latency: Histogram<u64>,
    /// How late the open loop's pacer handed events over (µs).
    pacing: Histogram<u64>,
    errors: HashMap<String, u64>,
}

pub struct Tracker {
    pub clock: Clock,
    copies: u32,
    pub correlate: bool,
    inner: Mutex<Inner>,
    /// Closed loop: one permit per event that may be on its way.
    pub permits: Arc<Semaphore>,
    closed: Mutex<bool>,
}

/// What a phase measured.
#[derive(Serialize)]
pub struct PhaseResult {
    pub name: String,
    pub duration_s: f64,
    /// Events sent while measuring.
    pub sent: u64,
    /// Sends that failed (connection errors, unexpected answers).
    pub failed: u64,
    /// Sends the target refused for load (HTTP 503 / 429, WebSocket 1013).
    pub refused: u64,
    /// The schedule ran ahead of what could be sent (open loop).
    pub skipped: u64,
    /// Events that arrived every time they should.
    pub completed: u64,
    /// Sent but not (all copies) arrived by the end of the drain.
    pub lost: u64,
    pub copies: u64,
    pub duplicates: u64,
    /// Given up while waiting (closed loop's time-out).
    pub timed_out: u64,
    /// Uncorrelated arrivals while measuring.
    pub arrivals: u64,
    /// Completed (or uncorrelated arrivals) per second.
    pub throughput: f64,
    pub offered_rate: Option<f64>,
    pub latency_ms: Option<Latency>,
    /// Open loop: how late the pacer handed events over (the load
    /// generator's own lateness, not in `latency_ms`).
    pub pacing_us: Option<Pacing>,
    pub errors: HashMap<String, u64>,
}

#[derive(Serialize)]
pub struct Latency {
    pub count: u64,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub p99: f64,
    pub p999: f64,
    pub max: f64,
    pub mean: f64,
}

#[derive(Serialize)]
pub struct Pacing {
    pub p50: u64,
    pub p99: u64,
    pub max: u64,
}

fn histogram() -> Histogram<u64> {
    // Microseconds, 1 µs to 10 min, 3 significant digits.
    Histogram::new_with_bounds(1, 600_000_000, 3).unwrap()
}

impl Tracker {
    pub fn new(copies: u32, correlate: bool) -> Self {
        Self {
            clock: Clock::new(),
            copies: copies.max(1),
            correlate,
            inner: Mutex::new(Inner {
                pending: HashMap::new(),
                measuring: false,
                window: (0, 0),
                counts: Counts::default(),
                latency: histogram(),
                pacing: histogram(),
                errors: HashMap::new(),
            }),
            permits: Arc::new(Semaphore::new(0)),
            closed: Mutex::new(false),
        }
    }

    /// Closed loop on or off: permits are given back only while it's on.
    pub fn set_closed(&self, closed: bool, concurrency: u32) {
        *self.closed.lock().unwrap() = closed;
        let have = self.permits.available_permits();
        if have > 0 {
            let _ = self
                .permits
                .try_acquire_many(have as u32)
                .map(|p| p.forget());
        }
        if closed {
            let on_the_way = self.inner.lock().unwrap().pending.len() as u32;
            self.permits
                .add_permits(concurrency.saturating_sub(on_the_way) as usize);
        }
    }

    fn release(&self) {
        if *self.closed.lock().unwrap() {
            self.permits.add_permits(1);
        }
    }

    pub fn start_measuring(&self) {
        let mut i = self.inner.lock().unwrap();
        i.measuring = true;
        i.counts = Counts::default();
        i.latency = histogram();
        i.pacing = histogram();
        i.errors.clear();
        i.window = (self.clock.now(), u64::MAX);
    }

    pub fn stop_measuring(&self) {
        let mut i = self.inner.lock().unwrap();
        i.measuring = false;
        i.window.1 = self.clock.now();
    }

    pub fn sent(&self, bid: u64, at: u64) {
        let mut i = self.inner.lock().unwrap();
        let measured = i.measuring;
        if measured {
            i.counts.sent += 1;
        }
        if self.correlate {
            i.pending.insert(
                bid,
                Pending {
                    sent: at,
                    seen: 0,
                    measured,
                },
            );
        }
    }

    /// The open loop handed an event over `late_ns` after its time.
    pub fn paced(&self, late_ns: u64) {
        let mut i = self.inner.lock().unwrap();
        if i.measuring {
            let _ = i.pacing.record((late_ns / 1000).clamp(1, 600_000_000));
        }
    }

    pub fn skipped(&self) {
        let mut i = self.inner.lock().unwrap();
        if i.measuring {
            i.counts.skipped += 1;
        }
    }

    /// A send that won't arrive: `refused` for load shedding.
    pub fn failed(&self, bid: u64, refused: bool, why: &str) {
        let mut i = self.inner.lock().unwrap();
        let was = i.pending.remove(&bid);
        if was.as_ref().is_some_and(|p| p.measured) || (!self.correlate && i.measuring) {
            if refused {
                i.counts.refused += 1;
            } else {
                i.counts.failed += 1;
            }
            *i.errors.entry(why.to_string()).or_default() += 1;
        }
        drop(i);
        if was.is_some() || !self.correlate {
            self.release();
        }
    }

    /// An error not tied to one event (a receiver's).
    pub fn error(&self, why: &str) {
        let mut i = self.inner.lock().unwrap();
        *i.errors.entry(why.to_string()).or_default() += 1;
    }

    /// An event arrived: its id and the time it was sent (this clock).
    pub fn arrived(&self, bid: u64, sent: Option<i128>) {
        let now = self.clock.now();
        let mut i = self.inner.lock().unwrap();
        if !self.correlate {
            let window = i.window;
            if i.measuring || (now >= window.0 && now < window.1) {
                i.counts.arrivals += 1;
                if let Some(s) = sent {
                    let us = ((now as i128 - s) / 1000).max(1) as u64;
                    let _ = i.latency.record(us.min(600_000_000));
                }
            }
            return;
        }
        let copies = self.copies;
        let Some(p) = i.pending.get_mut(&bid) else {
            // Already complete or given up: a duplicate or a late one.
            i.counts.late += 1;
            return;
        };
        p.seen += 1;
        let (sent, measured, done) = (p.sent, p.measured, p.seen >= copies);
        if done {
            i.pending.remove(&bid);
        }
        if measured {
            i.counts.copies += 1;
            let us = (now.saturating_sub(sent) / 1000).max(1);
            let _ = i.latency.record(us.min(600_000_000));
            if done {
                i.counts.completed += 1;
            }
        }
        drop(i);
        if done {
            self.release();
        }
    }

    /// Gives up on events older than `timeout`; their permits come back.
    pub fn sweep(&self, timeout: Duration) {
        let now = self.clock.now();
        let limit = timeout.as_nanos() as u64;
        let mut released = 0;
        {
            let mut i = self.inner.lock().unwrap();
            let old: Vec<u64> = i
                .pending
                .iter()
                .filter(|(_, p)| now.saturating_sub(p.sent) > limit)
                .map(|(b, _)| *b)
                .collect();
            for b in old {
                let p = i.pending.remove(&b).unwrap();
                if p.measured {
                    i.counts.timed_out += 1;
                }
                released += 1;
            }
        }
        for _ in 0..released {
            self.release();
        }
    }

    /// Measured events still on their way.
    pub fn measured_pending(&self) -> usize {
        let i = self.inner.lock().unwrap();
        i.pending.values().filter(|p| p.measured).count()
    }

    /// The phase's results; everything still pending is dropped.
    pub fn finish(&self, name: &str, offered_rate: Option<f64>) -> PhaseResult {
        let mut i = self.inner.lock().unwrap();
        let lost = i.pending.values().filter(|p| p.measured).count() as u64;
        i.pending.clear();
        let (start, end) = i.window;
        let duration_s = end.saturating_sub(start) as f64 / 1e9;
        let c = &i.counts;
        let done = if self.correlate {
            c.completed
        } else {
            c.arrivals
        };
        let h = &i.latency;
        let latency_ms = (!h.is_empty()).then(|| Latency {
            count: h.len(),
            min: h.min() as f64 / 1000.0,
            p50: h.value_at_quantile(0.5) as f64 / 1000.0,
            p90: h.value_at_quantile(0.9) as f64 / 1000.0,
            p99: h.value_at_quantile(0.99) as f64 / 1000.0,
            p999: h.value_at_quantile(0.999) as f64 / 1000.0,
            max: h.max() as f64 / 1000.0,
            mean: h.mean() / 1000.0,
        });
        let p = &i.pacing;
        let pacing_us = (!p.is_empty()).then(|| Pacing {
            p50: p.value_at_quantile(0.5),
            p99: p.value_at_quantile(0.99),
            max: p.max(),
        });
        PhaseResult {
            name: name.to_string(),
            duration_s,
            sent: c.sent,
            failed: c.failed,
            refused: c.refused,
            skipped: c.skipped,
            completed: c.completed,
            lost: lost + c.timed_out,
            copies: c.copies,
            duplicates: c.duplicates + c.late,
            timed_out: c.timed_out,
            arrivals: c.arrivals,
            throughput: if duration_s > 0.0 {
                done as f64 / duration_s
            } else {
                0.0
            },
            offered_rate,
            latency_ms,
            pacing_us,
            errors: std::mem::take(&mut i.errors),
        }
    }
}
