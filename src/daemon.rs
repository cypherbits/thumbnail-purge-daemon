use crate::cache;
use crate::sweep;
use crate::uri;
use crate::watch::WatchSet;
use crate::{Config, is_thumbnail_filename};
use log::{info, warn};
use notify::event::{AccessKind, AccessMode, ModifyKind};
use notify::{
    Config as NotifyConfig, Event, EventKind, EventKindMask, RecommendedWatcher, Watcher,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

pub struct Daemon {
    cfg: Config,
    dry_run: bool,
    purge_on_start: bool,
    interval: u64,
    // original path -> thumbnail paths
    index: HashMap<PathBuf, Vec<PathBuf>>,
    // thumbnail path -> original path
    thumb_to_original: HashMap<PathBuf, PathBuf>,
    // refcount of original parent dirs
    dir_refcount: HashMap<PathBuf, usize>,
}

impl Daemon {
    pub fn new(cfg: Config, purge_on_start: bool, dry_run: bool, interval: u64) -> Self {
        Self {
            cfg,
            dry_run,
            purge_on_start,
            interval,
            index: HashMap::new(),
            thumb_to_original: HashMap::new(),
            dir_refcount: HashMap::new(),
        }
    }

    /// Run the daemon event loop.
    pub fn run(&mut self) {
        info!("Thumbnail purge daemon running (interval {}s)", self.interval);
        let (tx, rx) = channel();
        let watcher = match RecommendedWatcher::new(tx, watcher_config()) {
            Ok(w) => w,
            Err(e) => {
                warn!("failed to create watcher: {}", e);
                // Fall back to sweep-only loop
                self.run_sweep_only();
                return;
            }
        };
        let mut watch_set = WatchSet::new(watcher);

        // 1. Add cache dir watches first
        self.add_cache_watches(&mut watch_set);

        // 2. Initial scan (builds index, adds parent dir watches, optionally purges)
        self.initial_scan(&mut watch_set, self.purge_on_start);

        // 3. Event loop
        let interval = if self.interval == 0 {
            Duration::from_secs(3600)
        } else {
            Duration::from_secs(self.interval)
        };
        let mut next_sweep = Instant::now() + interval;

        loop {
            let now = Instant::now();
            if now >= next_sweep {
                self.run_sweep(&mut watch_set);
                next_sweep = Instant::now() + interval;
            }
            let remaining = next_sweep.saturating_duration_since(Instant::now());
            let timeout = remaining.max(Duration::from_millis(100));
            match rx.recv_timeout(timeout) {
                Ok(Ok(event)) => {
                    self.handle_event(&mut watch_set, &event);
                }
                Ok(Err(e)) => {
                    warn!("watcher error: {:?}", e);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    warn!("watcher channel disconnected");
                    break;
                }
            }
        }
    }

    fn run_sweep_only(&mut self) {
        let interval = if self.interval == 0 {
            3600
        } else {
            self.interval
        };
        loop {
            if let Err(e) = sweep::run(&self.cfg, self.dry_run) {
                warn!("sweep error: {}", e);
            }
            std::thread::sleep(Duration::from_secs(interval));
        }
    }

    fn cache_root(&self) -> PathBuf {
        self.cfg.cache_dir.clone()
    }

    fn add_cache_watches(&mut self, ws: &mut WatchSet) {
        let root = self.cache_root();
        // watch the thumbnails root to detect size dir creation
        if root.is_dir() {
            ws.add(&root);
        }
        for dir in cache::cache_dirs(&root) {
            ws.add(&dir);
        }
        // watch fail root for app dirs
        let fail_root = root.join("fail");
        if fail_root.is_dir() {
            ws.add(&fail_root);
            if let Ok(entries) = fs::read_dir(&fail_root) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        ws.add(&p);
                    }
                }
            }
        }
    }

    fn initial_scan(&mut self, ws: &mut WatchSet, purge: bool) {
        // Add cache watches already done. Now scan.
        for dir in cache::cache_dirs(&self.cache_root()) {
            self.scan_cache_dir(&dir, ws, purge);
        }
        // Also scan fail root subdirs
        let fail_root = self.cache_root().join("fail");
        if let Ok(entries) = fs::read_dir(&fail_root) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    self.scan_cache_dir(&p, ws, purge);
                }
            }
        }
    }

    fn scan_cache_dir(&mut self, dir: &Path, ws: &mut WatchSet, purge: bool) {
        let entries = match cache::scan_single_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries {
            // Add watch to parent dir first (to close race)
            if let Some(uri) = &entry.original_uri {
                if let Ok(orig) = uri::decode(uri) {
                    let parent = orig.parent().map(|p| p.to_path_buf());
                    if let Some(p) = parent {
                        ws.add(&p);
                    }
                    // Now check existence
                    match sweep::is_path_gone_safely(&orig) {
                        sweep::GoneStatus::Gone => {
                            if purge && !self.dry_run {
                                let _ = sweep::remove_thumbnail(&entry.path, &self.cache_root());
                            } else if purge && self.dry_run {
                                info!("Would remove thumbnail: {}", entry.path.display());
                            }
                            // don't index orphans
                        }
                        sweep::GoneStatus::Exists => {
                            self.index_insert(orig, entry.path.clone());
                        }
                        sweep::GoneStatus::Unknown => {
                            // keep but don't watch parent? keep index
                            self.index_insert(orig, entry.path.clone());
                        }
                    }
                }
            }
        }
    }

    fn index_insert(&mut self, original: PathBuf, thumb: PathBuf) {
        let parent = original.parent().map(|p| p.to_path_buf());
        let is_new = !self.thumb_to_original.contains_key(&thumb);
        if is_new {
            self.index.entry(original.clone()).or_default().push(thumb.clone());
            self.thumb_to_original.insert(thumb.clone(), original.clone());
            if let Some(p) = parent {
                *self.dir_refcount.entry(p).or_insert(0) += 1;
            }
        } else {
            // update uri maybe
            if let Some(old_orig) = self.thumb_to_original.get(&thumb).cloned() {
                if old_orig != original {
                    // remove old
                    if let Some(v) = self.index.get_mut(&old_orig) {
                        v.retain(|t| t != &thumb);
                        if v.is_empty() {
                            self.index.remove(&old_orig);
                        }
                    }
                    if let Some(p) = old_orig.parent() {
                        if let Some(c) = self.dir_refcount.get_mut(p) {
                            *c = c.saturating_sub(1);
                        }
                    }
                    self.index.entry(original.clone()).or_default().push(thumb.clone());
                    self.thumb_to_original.insert(thumb.clone(), original.clone());
                    if let Some(p) = original.parent() {
                        *self.dir_refcount.entry(p.to_path_buf()).or_insert(0) += 1;
                    }
                }
            }
        }
    }

    fn index_remove(&mut self, thumb: &Path) {
        if let Some(orig) = self.thumb_to_original.remove(thumb) {
            if let Some(v) = self.index.get_mut(&orig) {
                v.retain(|t| t != thumb);
                if v.is_empty() {
                    self.index.remove(&orig);
                }
            }
            if let Some(parent) = orig.parent() {
                if let Some(c) = self.dir_refcount.get_mut(parent) {
                    *c = c.saturating_sub(1);
                    if *c == 0 {
                        self.dir_refcount.remove(parent);
                    }
                }
            }
        }
    }

    fn handle_event(&mut self, ws: &mut WatchSet, event: &Event) {
        // Overflow / rescan
        if event.need_rescan() {
            self.run_sweep(ws);
            return;
        }

        for path in &event.paths {
            // Cache directory events
            if self.is_cache_path(path) {
                self.handle_cache_event(ws, path, &event.kind);
                continue;
            }
            // Original directory events
            self.handle_original_event(ws, path, &event.kind);
        }
    }

    fn is_cache_path(&self, path: &Path) -> bool {
        path.starts_with(self.cache_root())
    }

    fn handle_cache_event(&mut self, ws: &mut WatchSet, path: &Path, kind: &EventKind) {
        let root = self.cache_root();
        // Cache root or fail root: directory creation -> add watch
        if path == root || path == root.join("fail") {
            if path.is_dir() {
                ws.add(path);
            }
            self.scan_cache_dir_into_index(path, ws, true);
            return;
        }
        // A size/app dir itself
        let is_size_dir = cache::cache_dirs(&root).iter().any(|d| d == path);
        let is_app_dir = path.parent() == Some(&root.join("fail")) && path.is_dir();
        if is_size_dir || is_app_dir {
            if path.is_dir() {
                ws.add(path);
                self.scan_cache_dir_into_index(path, ws, true);
            } else if !path.exists() {
                ws.remove(path);
            }
            return;
        }
        // A thumbnail file event
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => return,
        };
        if !is_thumbnail_filename(name) {
            return;
        }
        self.handle_thumbnail_event(ws, path, kind);
    }

    fn handle_thumbnail_event(&mut self, ws: &mut WatchSet, path: &Path, kind: &EventKind) {
        let action = match kind {
            // A rename reports both the old and the new path. Only stat for
            // that case; the other event kinds do not need an extra syscall.
            EventKind::Modify(ModifyKind::Name(_)) => thumbnail_action(kind, path.exists()),
            _ => thumbnail_action(kind, true),
        };
        match action {
            ThumbAction::Upsert => self.upsert_thumbnail(path, ws),
            ThumbAction::Remove => self.index_remove(path),
            ThumbAction::Ignore => {}
        }
    }

    fn scan_cache_dir_into_index(&mut self, dir: &Path, ws: &mut WatchSet, purge: bool) {
        // reuse initial scan logic for a single dir
        let entries = match cache::scan_single_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries {
            if let Some(uri) = &entry.original_uri {
                if let Ok(orig) = uri::decode(uri) {
                    let parent = orig.parent().map(|p| p.to_path_buf());
                    if let Some(p) = &parent {
                        ws.add(p);
                    }
                    match sweep::is_path_gone_safely(&orig) {
                        sweep::GoneStatus::Gone => {
                            if purge && !self.dry_run {
                                let _ = sweep::remove_thumbnail(&entry.path, &self.cache_root());
                            } else if purge && self.dry_run {
                                info!("Would remove thumbnail: {}", entry.path.display());
                            }
                        }
                        sweep::GoneStatus::Exists | sweep::GoneStatus::Unknown => {
                            self.index_insert(orig, entry.path.clone());
                        }
                    }
                }
            }
        }
    }

    fn upsert_thumbnail(&mut self, thumb: &Path, ws: &mut WatchSet) {
        // read uri
        let uri = match cache::read_thumb_uri(thumb) {
            Ok(Some(u)) => u,
            Ok(None) => return,
            Err(_) => return,
        };
        let orig = match uri::decode(&uri) {
            Ok(p) => p,
            Err(_) => return,
        };
        // check gone
        if sweep::is_path_gone_safely(&orig) == sweep::GoneStatus::Gone {
            if self.dry_run {
                info!("Would remove thumbnail: {}", thumb.display());
            } else {
                let _ = sweep::remove_thumbnail(thumb, &self.cache_root());
            }
            return;
        }
        let parent = orig.parent().map(|p| p.to_path_buf());
        if let Some(p) = parent {
            ws.add(&p);
        }
        self.index_insert(orig, thumb.to_path_buf());
    }

    fn handle_original_event(&mut self, ws: &mut WatchSet, path: &Path, kind: &EventKind) {
        match kind {
            EventKind::Remove(_) => {
                self.purge_original(path, ws);
            }
            EventKind::Modify(notify::event::ModifyKind::Name(_)) => {
                // From or Both or To
                // Purge the path itself (old name)
                self.purge_original(path, ws);
            }
            _ => {}
        }
    }

    fn purge_original(&mut self, path: &Path, ws: &mut WatchSet) {
        if sweep::is_path_gone_safely(path) != sweep::GoneStatus::Gone {
            return;
        }
        let thumbs = self.index.remove(path).unwrap_or_default();
        for t in &thumbs {
            self.thumb_to_original.remove(t);
            if self.dry_run {
                info!("Would remove thumbnail: {}", t.display());
            } else {
                let _ = sweep::remove_thumbnail(t, &self.cache_root());
            }
        }
        if let Some(parent) = path.parent() {
            if let Some(c) = self.dir_refcount.get_mut(parent) {
                *c = c.saturating_sub(thumbs.len());
                if *c == 0 {
                    self.dir_refcount.remove(parent);
                    ws.remove(parent);
                }
            }
        }
    }

    fn run_sweep(&mut self, ws: &mut WatchSet) {
        // Reconcile: scan cache, update index, purge orphans
        // For simplicity, rebuild index from scratch
        let old_index = std::mem::take(&mut self.index);
        let old_thumb_to_original = std::mem::take(&mut self.thumb_to_original);
        let _ = old_index;
        let _ = old_thumb_to_original;
        self.dir_refcount.clear();

        // Re-add cache watches
        self.add_cache_watches(ws);

        // Scan
        for dir in cache::cache_dirs(&self.cache_root()) {
            self.scan_cache_dir_into_index(&dir, ws, true);
        }
        let fail_root = self.cache_root().join("fail");
        if let Ok(entries) = fs::read_dir(&fail_root) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    self.scan_cache_dir_into_index(&p, ws, true);
                }
            }
        }

        // Reconcile watches: remove watches not in desired set
        let desired: HashSet<PathBuf> = self.dir_refcount.keys().cloned().collect();
        let current: Vec<PathBuf> = ws.watched_paths().clone().into_iter().collect();
        for p in current {
            // only remove original parent dirs, not cache dirs
            if !self.is_cache_path(&p) && !desired.contains(&p) {
                ws.remove(&p);
            }
        }
        // Add missing (if not degraded)
        if !ws.is_degraded() {
            for p in &desired {
                if !ws.contains(p) && !ws.add(p) {
                    // hit limit
                    break;
                }
            }
        }
    }
}

/// Event kinds the daemon needs.
///
/// Access events are deliberately excluded: the daemon itself opens watched
/// directories and thumbnail files while scanning them, and handling those
/// `Access(Open)` events would re-trigger the scan in an endless loop.
/// Metadata events are also excluded because reading files can update atime.
fn watcher_config() -> NotifyConfig {
    NotifyConfig::default().with_event_kinds(
        EventKindMask::CREATE
            | EventKindMask::REMOVE
            | EventKindMask::MODIFY_DATA
            | EventKindMask::MODIFY_NAME
            | EventKindMask::ACCESS_CLOSE,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThumbAction {
    Upsert,
    Remove,
    Ignore,
}

fn thumbnail_action(kind: &EventKind, path_exists: bool) -> ThumbAction {
    match kind {
        EventKind::Modify(ModifyKind::Name(_)) => {
            if path_exists {
                ThumbAction::Upsert
            } else {
                ThumbAction::Remove
            }
        }
        EventKind::Create(_)
        | EventKind::Modify(ModifyKind::Data(_))
        | EventKind::Access(AccessKind::Close(AccessMode::Write)) => ThumbAction::Upsert,
        EventKind::Remove(_) => ThumbAction::Remove,
        _ => ThumbAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, MetadataKind, ModifyKind, RenameMode,
        RemoveKind,
    };
    use notify::RecursiveMode;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn watcher_config_excludes_self_triggering_events() {
        let mask = watcher_config().event_kinds();
        assert!(!mask.intersects(EventKindMask::ACCESS_OPEN));
        assert!(!mask.intersects(EventKindMask::ACCESS_CLOSE_NOWRITE));
        assert!(!mask.intersects(EventKindMask::MODIFY_META));
        assert!(mask.intersects(EventKindMask::CREATE));
        assert!(mask.intersects(EventKindMask::REMOVE));
        assert!(mask.intersects(EventKindMask::MODIFY_DATA));
        assert!(mask.intersects(EventKindMask::MODIFY_NAME));
        assert!(mask.intersects(EventKindMask::ACCESS_CLOSE));
    }

    #[test]
    fn thumbnail_action_ignores_access_and_metadata_events() {
        assert_eq!(
            thumbnail_action(&EventKind::Access(AccessKind::Open(AccessMode::Any)), true),
            ThumbAction::Ignore
        );
        assert_eq!(
            thumbnail_action(&EventKind::Access(AccessKind::Read), true),
            ThumbAction::Ignore
        );
        assert_eq!(
            thumbnail_action(&EventKind::Access(AccessKind::Close(AccessMode::Read)), true),
            ThumbAction::Ignore
        );
        assert_eq!(
            thumbnail_action(
                &EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                true,
            ),
            ThumbAction::Ignore
        );
    }

    #[test]
    fn thumbnail_action_handles_relevant_events() {
        assert_eq!(
            thumbnail_action(&EventKind::Create(CreateKind::File), true),
            ThumbAction::Upsert
        );
        assert_eq!(
            thumbnail_action(&EventKind::Modify(ModifyKind::Data(DataChange::Any)), true),
            ThumbAction::Upsert
        );
        assert_eq!(
            thumbnail_action(
                &EventKind::Access(AccessKind::Close(AccessMode::Write)),
                true,
            ),
            ThumbAction::Upsert
        );
        assert_eq!(
            thumbnail_action(&EventKind::Modify(ModifyKind::Name(RenameMode::Any)), true),
            ThumbAction::Upsert
        );
        assert_eq!(
            thumbnail_action(&EventKind::Modify(ModifyKind::Name(RenameMode::Any)), false),
            ThumbAction::Remove
        );
        assert_eq!(
            thumbnail_action(&EventKind::Remove(RemoveKind::File), false),
            ThumbAction::Remove
        );
    }

    #[test]
    fn watcher_mask_does_not_report_directory_reads() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (tx, rx) = channel();
        let mut watcher = RecommendedWatcher::new(tx, watcher_config()).unwrap();
        watcher
            .watch(tmp.path(), RecursiveMode::NonRecursive)
            .unwrap();

        // Give the watcher time to install the watch, then read the directory.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);

        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "reading a watched directory must not produce an inotify event"
        );
    }
}
