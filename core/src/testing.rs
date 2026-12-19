//! For tests: what a test creates on a database server goes again when the
//! test ends ([`Cleanup`]), and what tests killed before their end left
//! behind goes with the next clean-up ([`stale`]).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// How long a clean-up may take before it's given up.
const LIMIT: Duration = Duration::from_secs(15);

/// A test's own name for what it creates: `test_<ulid>` (lower case).
pub fn test_name() -> String {
    format!("test_{}", ulid::Ulid::generate().to_string().to_lowercase())
}

/// Whether a `test_<ulid>` name was made long enough ago that no test still
/// uses it (tests are killed after minutes; a killed one can't clean up).
pub fn stale(name: &str) -> bool {
    let Some(id) = name.strip_prefix("test_") else {
        return false;
    };
    // `test_<ulid>`, or a name made from one (`test_<ulid>_<plugin>`).
    let id = id.get(..26).unwrap_or(id);
    let Ok(id) = ulid::Ulid::from_string(&id.to_uppercase()) else {
        return false;
    };
    id.datetime()
        .elapsed()
        .is_ok_and(|age| age > Duration::from_secs(30 * 60))
}

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Runs its job when dropped (the end of a test, a panic included): on a
/// thread and runtime of its own, so it works from any test runtime (and
/// outside one), waited for up to [`LIMIT`].
#[must_use = "dropping it at once runs the clean-up at once"]
pub struct Cleanup {
    jobs: Vec<Job>,
}

impl Cleanup {
    pub fn new(job: impl Future<Output = ()> + Send + 'static) -> Self {
        Self {
            jobs: vec![Box::pin(job)],
        }
    }

    /// Nothing to do.
    pub fn none() -> Self {
        Self { jobs: vec![] }
    }

    /// This one's job and then `other`'s.
    pub fn and(mut self, mut other: Cleanup) -> Self {
        self.jobs.append(&mut other.jobs);
        self
    }
}

impl std::fmt::Debug for Cleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cleanup({} jobs)", self.jobs.len())
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.jobs.is_empty() {
            return;
        }
        let jobs = std::mem::take(&mut self.jobs);
        let thread = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async {
                for job in jobs {
                    let _ = tokio::time::timeout(LIMIT, job).await;
                }
            });
        });
        let _ = thread.join();
    }
}

/// A name and the clean-up of what it names: reads as the name (`&str`),
/// cleans up when dropped.
#[derive(Debug)]
pub struct Named {
    name: String,
    _cleanup: Cleanup,
}

impl Named {
    pub fn new((name, cleanup): (String, Cleanup)) -> Self {
        Self {
            name,
            _cleanup: cleanup,
        }
    }

    /// A name with nothing to clean up.
    pub fn plain(name: String) -> Self {
        Self::new((name, Cleanup::none()))
    }
}

impl std::fmt::Display for Named {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

impl std::ops::Deref for Named {
    type Target = str;
    fn deref(&self) -> &str {
        &self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn names_go_stale_with_age() {
        assert!(!stale(&test_name()));
        let old =
            ulid::Ulid::from_datetime(std::time::SystemTime::now() - Duration::from_secs(3600));
        assert!(stale(&format!("test_{}", old.to_string().to_lowercase())));
        assert!(!stale("demo_main"));
        assert!(!stale("test_nonsense"));
    }

    #[tokio::test]
    async fn jobs_run_when_dropped_inside_a_runtime() {
        let ran = Arc::new(AtomicUsize::new(0));
        let job = |ran: Arc<AtomicUsize>| async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            ran.fetch_add(1, Ordering::SeqCst);
        };
        let cleanup = Cleanup::new(job(ran.clone())).and(Cleanup::new(job(ran.clone())));
        drop(cleanup);
        assert_eq!(ran.load(Ordering::SeqCst), 2);
    }
}
