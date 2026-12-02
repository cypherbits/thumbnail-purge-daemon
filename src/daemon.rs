use crate::cache;
use crate::sweep;
use crate::uri;
use crate::watch::WatchSet;
use crate::{Config, is_thumbnail_filename};
use log::{debug, info, warn};
use notify::event::{AccessKind, AccessMode, ModifyKind, RemoveKind};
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
    pub fn run(&mut self) -> anyhow::Result<()> {
        info!("Thumbnail purge daemon running (interval {}s)", self.interval);
        let (tx, rx) = channel();
        let watcher = match RecommendedWatcher::new(tx, watcher_config()) {
            Ok(w) => w,
            Err(e) => {
                warn!("failed to create watcher: {}", e);
                // Fall back to sweep-only loop.
                self.run_sweep_only();
                return Ok(());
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
                    return Err(anyhow::anyhow!("watcher channel disconnected"));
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
        if root.is_dir() {
            // watch the thumbnails root to detect size dir creation
            ws.add(&root);
            // cache_dirs includes the size dirs and every fail/* app dir
            for dir in cache::cache_dirs(&root) {
                ws.add(&dir);
            }
            // watch fail root for new app dirs
            let fail_root = root.join("fail");
            if fail_root.is_dir() {
                ws.add(&fail_root);
            }
        } else if let Some(parent) = root.parent() {
            // Watch the cache parent so the daemon notices the cache root
            // being recreated after a cleanup.
            if parent.is_dir() {
                ws.add(parent);
            }
        }
    }

    fn initial_scan(&mut self, ws: &mut WatchSet, purge: bool) {
        // Cache watches were added before this scan to close the race.
        let root = self.cache_root();
        for dir in cache::cache_dirs(&root) {
            if let Err(e) = self.scan_cache_dir(&dir, ws, purge) {
                warn!("initial scan: could not scan {}: {}", dir.display(), e);
            }
        }
        let desired = self.desired_watches();
        ws.sync(&desired);
    }

    fn scan_cache_dir(
        &mut self,
        dir: &Path,
        ws: &mut WatchSet,
        purge: bool,
    ) -> anyhow::Result<()> {
        let entries = cache::scan_single_dir(dir)?;
        for entry in entries {
            let Some(uri) = &entry.original_uri else {
                continue;
            };
            let orig = match uri::decode(uri) {
                Ok(p) => p,
                Err(_) => continue,
            };
            match sweep::is_path_gone_safely(&orig) {
                sweep::GoneStatus::Gone => {
                    if purge {
                        self.remove_orphan_thumbnail(&entry.path);
                    }
                    // Don't index or watch orphan originals.
                }
                sweep::GoneStatus::Exists | sweep::GoneStatus::Unknown => {
                    if let Some(parent) = orig.parent() {
                        ws.add(parent);
                    }
                    if let Some(old_parent) = self.index_insert(orig, entry.path) {
                        ws.remove(&old_parent);
                    }
                }
            }
        }
        Ok(())
    }

    fn index_insert(&mut self, original: PathBuf, thumb: PathBuf) -> Option<PathBuf> {
        let parent = original.parent().map(|p| p.to_path_buf());
        let is_new = !self.thumb_to_original.contains_key(&thumb);
        if is_new {
            self.index
                .entry(original.clone())
                .or_default()
                .push(thumb.clone());
            self.thumb_to_original.insert(thumb, original);
            if let Some(p) = parent {
                *self.dir_refcount.entry(p).or_insert(0) += 1;
            }
            return None;
        }

        let old_orig = match self.thumb_to_original.get(&thumb) {
            Some(orig) if orig != &original => orig.clone(),
            _ => return None,
        };

        if let Some(v) = self.index.get_mut(&old_orig) {
            v.retain(|t| t != &thumb);
            if v.is_empty() {
                self.index.remove(&old_orig);
            }
        }

        let mut unwatch = None;
        if let Some(p) = old_orig.parent().map(|p| p.to_path_buf()) {
            if let Some(c) = self.dir_refcount.get_mut(&p) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    self.dir_refcount.remove(&p);
                    unwatch = Some(p);
                }
            }
        }

        self.index
            .entry(original.clone())
            .or_default()
            .push(thumb.clone());
        self.thumb_to_original.insert(thumb, original);
        if let Some(p) = parent {
            *self.dir_refcount.entry(p.clone()).or_insert(0) += 1;
            // If the URI changed to a file in the same directory, the
            // refcount went 1 -> 0 -> 1 but the watch was never removed.
            if unwatch.as_deref() == Some(p.as_path()) {
                unwatch = None;
            }
        }
        unwatch
    }

    fn index_remove(&mut self, thumb: &Path) -> Option<PathBuf> {
        let orig = self.thumb_to_original.remove(thumb)?;
        if let Some(v) = self.index.get_mut(&orig) {
            v.retain(|t| t != thumb);
            if v.is_empty() {
                self.index.remove(&orig);
            }
        }
        if let Some(parent) = orig.parent().map(|p| p.to_path_buf()) {
            if let Some(c) = self.dir_refcount.get_mut(&parent) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    self.dir_refcount.remove(&parent);
                    return Some(parent);
                }
            }
        }
        None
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
        let fail_root = root.join("fail");

        // Cache root or fail root itself.
        if path == root || path == fail_root {
            if path.is_dir() {
                self.add_cache_watches(ws);
                for dir in cache::cache_dirs(&root) {
                    if let Err(e) = self.scan_cache_dir(&dir, ws, true) {
                        warn!("cache scan: could not scan {}: {}", dir.display(), e);
                    }
                }
                let desired = self.desired_watches();
                ws.sync(&desired);
            } else {
                // The directory may be temporarily unavailable (unmount,
                // network home). Keep the index; the next successful sweep
                // rebuilds it. Only drop the watch.
                ws.remove(path);
                let desired = self.desired_watches();
                ws.sync(&desired);
            }
            return;
        }

        // A size dir or a fail/<app> dir.
        let is_size_dir = path.parent() == Some(root.as_path())
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| cache::THUMBNAIL_SIZES.contains(&n));
        let is_app_dir = path.parent() == Some(fail_root.as_path());
        if is_size_dir || is_app_dir {
            if path.is_dir() {
                ws.add(path);
                if let Err(e) = self.scan_cache_dir(path, ws, true) {
                    warn!("cache scan: could not scan {}: {}", path.display(), e);
                }
                let desired = self.desired_watches();
                ws.sync(&desired);
            } else {
                ws.remove(path);
                let desired = self.desired_watches();
                ws.sync(&desired);
            }
            return;
        }

        // A thumbnail file event.
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => return,
        };
        if !is_thumbnail_filename(name) {
            return;
        }
        self.handle_thumbnail_event(ws, path, kind);
    }

    fn desired_watches(&self) -> HashSet<PathBuf> {
        let root = self.cache_root();
        let mut desired: HashSet<PathBuf> = self.dir_refcount.keys().cloned().collect();
        if root.is_dir() {
            desired.insert(root.clone());
            for dir in cache::cache_dirs(&root) {
                desired.insert(dir);
            }
            let fail_root = root.join("fail");
            if fail_root.is_dir() {
                desired.insert(fail_root);
            }
        } else if let Some(parent) = root.parent() {
            // Keep watching the parent while the cache root is missing so a
            // recreated cache is noticed immediately.
            if parent.is_dir() {
                desired.insert(parent.to_path_buf());
            }
        }
        desired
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
            ThumbAction::Remove => {
                if let Some(parent) = self.index_remove(path) {
                    ws.remove(&parent);
                }
            }
            ThumbAction::Ignore => {}
        }
    }

    fn upsert_thumbnail(&mut self, thumb: &Path, ws: &mut WatchSet) {
        // The scanner skips symlinks; keep the event path consistent.
        let meta = match fs::symlink_metadata(thumb) {
            Ok(meta) => meta,
            Err(_) => return,
        };
        if !meta.is_file() {
            // A thumbnail replaced by a symlink or directory is no longer a
            // valid cache entry.
            if let Some(parent) = self.index_remove(thumb) {
                ws.remove(&parent);
            }
            return;
        }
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
            self.remove_orphan_thumbnail(thumb);
            return;
        }
        let parent = orig.parent().map(|p| p.to_path_buf());
        if let Some(p) = &parent {
            ws.add(p);
        }
        // Re-check after installing the watch: the original could have been
        // deleted in the window between the first check and ws.add().
        if sweep::is_path_gone_safely(&orig) == sweep::GoneStatus::Gone {
            self.remove_orphan_thumbnail(thumb);
            if let Some(p) = &parent {
                if !self.dir_refcount.contains_key(p) {
                    ws.remove(p);
                }
            }
            return;
        }
        if let Some(old_parent) = self.index_insert(orig, thumb.to_path_buf()) {
            ws.remove(&old_parent);
        }
    }

    fn remove_orphan_thumbnail(&mut self, thumb: &Path) {
        if self.dry_run {
            info!("Would remove thumbnail: {}", thumb.display());
            return;
        }
        match sweep::remove_thumbnail(thumb, &self.cache_root()) {
            Ok(true) => {}
            Ok(false) => debug!("thumbnail removal skipped: {}", thumb.display()),
            Err(e) => warn!("thumbnail removal failed for {}: {}", thumb.display(), e),
        }
    }

    fn handle_original_event(&mut self, ws: &mut WatchSet, path: &Path, kind: &EventKind) {
        match kind {
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => {
                self.purge_original(path, ws);
                // A rename or a folder removal can take nested original
                // parents with it. File removals only need the exact purge
                // above, which keeps bulk file deletes cheap.
                let may_be_dir = !matches!(kind, EventKind::Remove(RemoveKind::File));
                if may_be_dir && self.dir_refcount.keys().any(|p| p.starts_with(path)) {
                    self.purge_original_tree(path, ws);
                }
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
            self.remove_orphan_thumbnail(t);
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

    fn purge_original_tree(&mut self, prefix: &Path, ws: &mut WatchSet) {
        let originals: Vec<PathBuf> = self
            .index
            .keys()
            .filter(|p| p.starts_with(prefix))
            .cloned()
            .collect();
        for orig in originals {
            self.purge_original(&orig, ws);
        }
    }

    fn run_sweep(&mut self, ws: &mut WatchSet) {
        let root = self.cache_root();
        if !root.is_dir() {
            // The cache can be temporarily unavailable (network home,
            // removable media, permissions). Keep the old index and watches
            // instead of dropping all inotify coverage, but watch the parent
            // so a recreated cache root is noticed.
            debug!(
                "cache root unavailable; keeping index and watches: {}",
                root.display()
            );
            let desired = self.desired_watches();
            ws.sync(&desired);
            return;
        }

        // Build the new index transactionally: restore the old one if any
        // directory could not be read.
        let old_index = std::mem::take(&mut self.index);
        let old_thumb_to_original = std::mem::take(&mut self.thumb_to_original);
        let old_refcount = std::mem::take(&mut self.dir_refcount);

        let mut failed = false;
        for dir in cache::cache_dirs(&root) {
            if let Err(e) = self.scan_cache_dir(&dir, ws, true) {
                warn!("sweep: could not scan {}: {}", dir.display(), e);
                failed = true;
                break;
            }
        }
        if failed {
            self.index = old_index;
            self.thumb_to_original = old_thumb_to_original;
            self.dir_refcount = old_refcount;
            return;
        }

        drop(old_index);
        drop(old_thumb_to_original);
        drop(old_refcount);

        let desired = self.desired_watches();
        ws.sync(&desired);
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
    use std::fs;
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

    #[test]
    fn refcounts_are_cleaned_when_thumbnail_moves_or_is_removed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = Config {
            cache_dir: tmp.path().join("cache"),
            dry_run: false,
        };
        let mut daemon = Daemon::new(cfg, false, false, 60);

        let thumb = tmp.path().join("thumb.png");
        let a = tmp.path().join("a").join("file");
        let a2 = tmp.path().join("a").join("file2");
        let b = tmp.path().join("b").join("file");
        let a_parent = a.parent().unwrap().to_path_buf();
        let b_parent = b.parent().unwrap().to_path_buf();

        assert_eq!(daemon.index_insert(a.clone(), thumb.clone()), None);
        assert_eq!(daemon.dir_refcount.get(&a_parent), Some(&1));

        // Same parent: the refcount goes 1 -> 0 -> 1, but the watch must
        // not be removed.
        assert_eq!(daemon.index_insert(a2, thumb.clone()), None);
        assert_eq!(daemon.dir_refcount.get(&a_parent), Some(&1));

        assert_eq!(
            daemon.index_insert(b.clone(), thumb.clone()),
            Some(a_parent.clone())
        );
        assert!(!daemon.dir_refcount.contains_key(&a_parent));
        assert_eq!(daemon.dir_refcount.get(&b_parent), Some(&1));

        assert_eq!(daemon.index_remove(&thumb), Some(b_parent.clone()));
        assert!(daemon.dir_refcount.is_empty());
        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
    }

    #[test]
    fn upsert_skips_symlink_thumbnails() {
        use png::Encoder;

        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();

        let target = tmp.path().join("target.png");
        let file = fs::File::create(&target).unwrap();
        let writer = std::io::BufWriter::new(file);
        let mut encoder = Encoder::new(writer, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .add_text_chunk(
                "Thumb::URI".to_string(),
                format!("file://{}", original.display()),
            )
            .unwrap();
        let mut png_writer = encoder.write_header().unwrap();
        png_writer.write_image_data(&[0, 0, 0, 0]).unwrap();
        png_writer.finish().unwrap();

        let link = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let (tx, _rx) = channel();
        let watcher = RecommendedWatcher::new(tx, watcher_config()).unwrap();
        let mut ws = WatchSet::new(watcher);
        let cfg = Config {
            cache_dir: cache,
            dry_run: false,
        };
        let mut daemon = Daemon::new(cfg, false, false, 60);

        daemon.upsert_thumbnail(&link, &mut ws);

        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
        assert!(link.exists());
    }

    #[test]
    fn purge_original_tree_removes_nested_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache");
        let cfg = Config {
            cache_dir: cache,
            dry_run: true,
        };
        let mut daemon = Daemon::new(cfg, false, true, 60);

        let top = tmp.path().join("origdir");
        let nested = top.join("sub");
        let a = nested.join("a.txt");
        let b = nested.join("b.txt");
        daemon.index_insert(a, tmp.path().join("a.png"));
        daemon.index_insert(b, tmp.path().join("b.png"));
        assert_eq!(daemon.dir_refcount.get(&nested), Some(&2));

        let (tx, _rx) = channel();
        let watcher = RecommendedWatcher::new(tx, watcher_config()).unwrap();
        let mut ws = WatchSet::new(watcher);
        daemon.purge_original_tree(&top, &mut ws);

        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
        assert!(!daemon.dir_refcount.contains_key(&nested));
    }
}
