use log::{debug, warn};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub struct WatchSet {
    watcher: RecommendedWatcher,
    watched: HashSet<PathBuf>,
    degraded: bool,
}

impl WatchSet {
    pub fn new(watcher: RecommendedWatcher) -> Self {
        Self {
            watcher,
            watched: HashSet::new(),
            degraded: false,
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
                    if !self.degraded {
                        warn!("inotify watch limit reached; falling back to periodic sweep");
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

    pub fn watched_paths(&self) -> &HashSet<PathBuf> {
        &self.watched
    }
}

// Suppress unused import warnings for Config (used by callers)
// placeholder removed