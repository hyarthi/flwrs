//! For tests: what a test creates on a database server goes again when the
//! test ends ([`Cleanup`]), and what tests killed before their end left
//! behind goes with the next clean-up ([`stale`]).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// How long a clean-up may take before it's given up.
const LIMIT: Duration = Duration::from_secs(20);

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

/// A job, made when it runs (so a clean-up can be shared between threads).
type Job = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Runs its jobs when dropped (the end of a test, a panic included): on a
/// thread and runtime of their own, so it works from any test runtime (and
/// outside one), waited for up to [`LIMIT`] each.
#[must_use = "dropping it at once runs the clean-up at once"]
#[derive(Default)]
pub struct Cleanup {
    jobs: Vec<Job>,
}

impl Cleanup {
    /// `job()` run when this is dropped.
    pub fn new<F, Fut>(job: F) -> Self
    where
        F: FnOnce() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self {
            jobs: vec![Box::new(move || Box::pin(job()))],
        }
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
                    let _ = tokio::time::timeout(LIMIT, job()).await;
                }
            });
        });
        let _ = thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_go_stale_with_age() {
        assert!(!stale(&test_name()));
        let old =
            ulid::Ulid::from_datetime(std::time::SystemTime::now() - Duration::from_secs(3600));
        assert!(stale(&format!("test_{}", old.to_string().to_lowercase())));
        assert!(!stale("cdc_1"));
    }
}
