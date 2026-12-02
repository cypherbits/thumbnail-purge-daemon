use log::{debug, warn};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub struct WatchSet {
    watcher: RecommendedWatcher,
    watched: HashSet<PathBuf>,
    degraded: bool,
    limit_warned: bool,
}

impl WatchSet {
    pub fn new(watcher: RecommendedWatcher) -> Self {
        Self {
            watcher,
            watched: HashSet::new(),
            degraded: false,
            limit_warned: false,
        }
    }

    pub fn add(&mut self, path: &Path) -> bool {
        if self.watched.contains(path) {
            return true;
        }
        if self.degraded {
            return false;
        }
        match self.watcher.watch(path, RecursiveMode::NonRecursive) {
            Ok(()) => {
                self.watched.insert(path.to_path_buf());
                true
            }
            Err(e) => {
                if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
                    if !self.limit_warned {
                        warn!("inotify watch limit reached; falling back to periodic sweep");
                        self.limit_warned = true;
                    }
                    self.degraded = true;
                } else {
                    debug!("could not watch {}: {}", path.display(), e);
                }
                false
            }
        }
    }

    pub fn remove(&mut self, path: &Path) {
        if !self.watched.contains(path) {
            return;
        }
        let _ = self.watcher.unwatch(path);
        self.watched.remove(path);
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.watched.contains(path)
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    pub fn clear_degraded(&mut self) {
        self.degraded = false;
    }

    pub fn watcher_mut(&mut self) -> &mut RecommendedWatcher {
        &mut self.watcher
    }

    /// Reconcile the inotify watches with `desired`.
    ///
    /// This uses notify's actual watch list when available, so watches that
    /// the kernel dropped (deleted directory, unmount, ...) are not kept in
    /// `watched` as false positives.
    pub fn sync(&mut self, desired: &HashSet<PathBuf>) {
        let mut current: HashSet<PathBuf> = match self.watcher.watched_paths() {
            Ok(paths) => paths.into_iter().map(|p| p.path).collect(),
            Err(e) => {
                debug!("could not list watched paths: {}", e);
                self.watched.clone()
            }
        };

        let stale: Vec<PathBuf> = current.difference(desired).cloned().collect();
        for path in stale {
            let _ = self.watcher.unwatch(&path);
            current.remove(&path);
        }
        self.watched = current;

        // Removing stale watches may have freed inotify slots; retry once.
        self.clear_degraded();
        for path in desired {
            if self.degraded {
                break;
            }
            if !self.watched.contains(path) {
                let _ = self.add(path);
            }
        }
    }

    pub fn watched_paths(&self) -> &HashSet<PathBuf> {
        &self.watched
    }
}

// Placeholder removed: Config is used by callers.

#[cfg(test)]
mod tests {
    use super::*;
    use notify::Config as NotifyConfig;
    use std::fs;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn sync_recovers_a_recreated_watch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("watched");
        fs::create_dir(&dir).unwrap();

        let (tx, rx) = channel();
        let watcher = RecommendedWatcher::new(tx, NotifyConfig::default()).unwrap();
        let mut ws = WatchSet::new(watcher);
        let mut desired = HashSet::new();
        desired.insert(dir.clone());

        ws.sync(&desired);
        assert!(ws.contains(&dir));

        fs::remove_dir(&dir).unwrap();
        ws.sync(&HashSet::new());
        assert!(!ws.contains(&dir));

        fs::create_dir(&dir).unwrap();
        ws.sync(&desired);
        assert!(ws.contains(&dir));

        // Drain events from the watch/unwatch/recreate sequence so the
        // assertion below can only see the new file.
        std::thread::sleep(Duration::from_millis(100));
        while rx.recv_timeout(Duration::from_millis(50)).is_ok() {}

        fs::write(dir.join("new.png"), b"x").unwrap();
        let event = rx
            .recv_timeout(Duration::from_millis(1000))
            .expect("event from recreated watched directory")
            .expect("watcher error");
        assert!(
            event.paths.iter().any(|p| p.ends_with("new.png")),
            "unexpected event: {event:?}"
        );
    }
}
