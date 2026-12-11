//! Watching a local folder for changes (`notify`: inotify on Linux, FSEvents
//! on macOS, ReadDirectoryChangesW on Windows, kqueue on the BSDs, polling
//! elsewhere). Notifications only say that something changed, coalesced:
//! the plugin then lists the folder. They can be lost (an overflowing
//! queue, a network file system), so a watcher always goes with periodic
//! rescans.

use notify::{RecursiveMode, Watcher as _};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Notify;

pub struct Watch {
    _watcher: notify::RecommendedWatcher,
    changed: Arc<Notify>,
}

impl Watch {
    /// Watches `dir` (and the folders below it, with `recursive`).
    pub fn new(dir: &Path, recursive: bool) -> Result<Watch, String> {
        let changed = Arc::new(Notify::new());
        let signal = changed.clone();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                // An error (a lost event, an overflow) is a change too: list again.
                let relevant = match &event {
                    Ok(e) => !matches!(e.kind, notify::EventKind::Access(_)),
                    Err(_) => true,
                };
                if relevant {
                    signal.notify_one();
                }
            })
            .map_err(|e| format!("watching {}: {e}", dir.display()))?;
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        watcher
            .watch(dir, mode)
            .map_err(|e| format!("watching {}: {e}", dir.display()))?;
        Ok(Watch {
            _watcher: watcher,
            changed,
        })
    }

    /// Waits for the next change (changes since the last call count).
    pub async fn changed(&self) {
        self.changed.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_new_file_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let watch = Watch::new(dir.path(), true).unwrap();
        // Some backends start watching a moment after `watch` returns.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut n = 0;
        loop {
            std::fs::write(dir.path().join(format!("f{n}")), "x").unwrap();
            n += 1;
            if tokio::time::timeout(Duration::from_millis(500), watch.changed())
                .await
                .is_ok()
            {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "no change noticed");
        }
        assert!(Watch::new(&dir.path().join("missing"), false).is_err());
    }
}
