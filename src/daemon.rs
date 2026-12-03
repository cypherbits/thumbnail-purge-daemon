use crate::cache;
use crate::sweep;
use crate::uri;
use crate::watch::WatchSet;
use crate::{is_thumbnail_filename, Config};
use log::{debug, info, warn};
use notify::event::{AccessKind, AccessMode, ModifyKind, RemoveKind};
use notify::{
    Config as NotifyConfig, Event, EventKind, EventKindMask, RecommendedWatcher, Watcher,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

/// A newly created thumbnail is usually followed by `Close(Write)` a few
/// milliseconds later. Waiting briefly lets the daemon read the finished file
/// once instead of parsing an incomplete PNG on `Create` and again on close.
const UPSERT_DEBOUNCE: Duration = Duration::from_millis(200);
const TREE_PURGE_DEBOUNCE: Duration = Duration::from_millis(100);
const MOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
struct ThumbRecord {
    original: PathBuf,
    fingerprint: cache::FileFingerprint,
}

pub struct Daemon {
    cfg: Config,
    dry_run: bool,
    purge_on_start: bool,
    interval: u64,
    // original path -> thumbnail paths
    index: HashMap<PathBuf, Vec<PathBuf>>,
    // thumbnail path -> original path and last-seen metadata
    thumb_to_original: HashMap<PathBuf, ThumbRecord>,
    // refcount of original parent dirs; ordered so prefix queries are cheap
    dir_refcount: BTreeMap<PathBuf, usize>,
    // thumbnail path -> deadline for a deferred Create upsert
    pending_upserts: HashMap<PathBuf, Instant>,
    // directory prefixes waiting for one batched tree purge
    pending_tree_purges: HashSet<PathBuf>,
    tree_purge_deadline: Option<Instant>,
    // Mount state used to avoid treating an unavailable mount as a deletion.
    mount_table: sweep::MountTable,
    mount_tracker: sweep::MountTracker,
    last_mount_refresh: Instant,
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
            dir_refcount: BTreeMap::new(),
            pending_upserts: HashMap::new(),
            pending_tree_purges: HashSet::new(),
            tree_purge_deadline: None,
            mount_table: sweep::MountTable::default(),
            mount_tracker: sweep::MountTracker::default(),
            last_mount_refresh: Instant::now(),
        }
    }

    fn refresh_mounts(&mut self) {
        self.mount_table = sweep::MountTable::read();
        self.mount_tracker.refresh(&self.mount_table);
        self.last_mount_refresh = Instant::now();
    }

    fn path_gone_safely(&self, path: &Path) -> sweep::GoneStatus {
        sweep::is_path_gone_safely_with_mounts(path, &self.mount_table, Some(&self.mount_tracker))
    }

    /// Run the daemon event loop.
    pub fn run(&mut self) -> anyhow::Result<()> {
        let interval = Duration::from_secs(crate::effective_interval(self.interval));
        info!(
            "Thumbnail purge daemon running (interval {}s)",
            interval.as_secs()
        );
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

        // 2. Record current mounts before building the index, then scan.
        self.refresh_mounts();
        self.initial_scan(&mut watch_set, self.purge_on_start);

        // 3. Event loop
        let mut next_sweep = Instant::now() + interval;

        loop {
            let now = Instant::now();
            self.flush_pending_tree_purges(&mut watch_set, now);
            self.flush_pending_upserts(&mut watch_set, now);
            if now >= next_sweep {
                self.run_sweep(&mut watch_set);
                next_sweep = Instant::now() + interval;
            }

            let mut deadline = next_sweep;
            if let Some(pending) = self.pending_upserts.values().min().copied() {
                deadline = deadline.min(pending);
            }
            if let Some(pending) = self.tree_purge_deadline {
                deadline = deadline.min(pending);
            }
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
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

    fn flush_pending_upserts(&mut self, ws: &mut WatchSet, now: Instant) {
        let due: Vec<PathBuf> = self
            .pending_upserts
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(path, _)| path.clone())
            .collect();
        for path in due {
            self.pending_upserts.remove(&path);
            self.upsert_thumbnail(&path, ws);
        }
    }

    fn flush_pending_tree_purges(&mut self, ws: &mut WatchSet, now: Instant) {
        let Some(deadline) = self.tree_purge_deadline else {
            return;
        };
        if now < deadline {
            return;
        }
        self.tree_purge_deadline = None;

        let pending = std::mem::take(&mut self.pending_tree_purges);
        let mut prefixes: Vec<PathBuf> = pending.into_iter().collect();
        prefixes.sort_by_key(|path| path.as_os_str().len());

        // Keep only the outermost prefixes so the index is scanned once.
        let mut roots: Vec<PathBuf> = Vec::new();
        for prefix in prefixes {
            if !roots.iter().any(|root| prefix.starts_with(root)) {
                roots.push(prefix);
            }
        }

        // A directory may have been recreated during the debounce window.
        roots.retain(|prefix| self.path_gone_safely(prefix) == sweep::GoneStatus::Gone);
        if roots.is_empty() {
            return;
        }
        self.purge_original_prefixes(&roots, ws);
    }

    fn run_sweep_only(&mut self) {
        let interval = crate::effective_interval(self.interval);
        self.refresh_mounts();
        if self.purge_on_start {
            self.run_full_sweep_once();
        }
        loop {
            std::thread::sleep(Duration::from_secs(interval));
            self.run_full_sweep_once();
        }
    }

    fn run_full_sweep_once(&mut self) {
        self.refresh_mounts();
        if let Err(e) = sweep::run_with_mounts(
            &self.cfg,
            self.dry_run,
            &self.mount_table,
            Some(&self.mount_tracker),
        ) {
            warn!("sweep error: {}", e);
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

    fn scan_cache_dir(&mut self, dir: &Path, ws: &mut WatchSet, purge: bool) -> anyhow::Result<()> {
        // Store only the fixed-size names seen in this directory. This keeps
        // the sweep memory proportional to the filenames rather than holding
        // a second copy of every full thumbnail path.
        let mut seen: HashSet<[u8; 36]> = HashSet::new();

        cache::visit_single_dir(dir, |file| {
            let path = file.path;
            if let Some(key) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(thumbnail_name_key)
            {
                seen.insert(key);
            }

            // The sweep sees the current state; a pending Create for this
            // path is no longer needed.
            self.pending_upserts.remove(&path);
            let known = self
                .thumb_to_original
                .get(&path)
                .map(|record| record.fingerprint);

            // Unchanged thumbnails are already indexed. Avoid opening and
            // decoding them again on every periodic sweep.
            if known == Some(file.fingerprint) {
                return;
            }

            let uri = match cache::read_thumb_uri(&path) {
                Ok(Some(uri)) => uri,
                _ => {
                    // A previously indexed thumbnail that can no longer be
                    // read (or lost its URI) is no longer a valid entry.
                    self.remove_indexed_thumb(&path, ws);
                    return;
                }
            };
            let orig = match uri::decode(&uri) {
                Ok(orig) => orig,
                Err(_) => {
                    self.remove_indexed_thumb(&path, ws);
                    return;
                }
            };
            match self.path_gone_safely(&orig) {
                sweep::GoneStatus::Gone => {
                    self.remove_indexed_thumb(&path, ws);
                    if purge {
                        self.remove_orphan_thumbnail(&path);
                    }
                    // Don't index or watch orphan originals.
                }
                sweep::GoneStatus::Exists | sweep::GoneStatus::Unknown => {
                    if let Some(parent) = orig.parent() {
                        ws.add(parent);
                    }
                    if let Some(old_parent) = self.index_insert(orig, path, file.fingerprint) {
                        ws.remove(&old_parent);
                    }
                }
            }
        })?;

        // Files removed from this directory disappear from the index.
        let stale: Vec<PathBuf> = self
            .thumb_to_original
            .keys()
            .filter(|thumb| {
                if thumb.parent() != Some(dir) {
                    return false;
                }
                thumb
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(thumbnail_name_key)
                    .is_none_or(|key| !seen.contains(&key))
            })
            .cloned()
            .collect();
        for thumb in stale {
            self.remove_indexed_thumb(&thumb, ws);
        }
        Ok(())
    }

    fn remove_indexed_thumb(&mut self, thumb: &Path, ws: &mut WatchSet) {
        if let Some(parent) = self.index_remove(thumb) {
            ws.remove(&parent);
        }
    }

    fn index_insert(
        &mut self,
        original: PathBuf,
        thumb: PathBuf,
        fingerprint: cache::FileFingerprint,
    ) -> Option<PathBuf> {
        let parent = original.parent().map(|p| p.to_path_buf());
        if !self.thumb_to_original.contains_key(&thumb) {
            self.index
                .entry(original.clone())
                .or_default()
                .push(thumb.clone());
            self.thumb_to_original.insert(
                thumb,
                ThumbRecord {
                    original,
                    fingerprint,
                },
            );
            if let Some(p) = parent {
                *self.dir_refcount.entry(p).or_insert(0) += 1;
            }
            return None;
        }

        let old_orig = self
            .thumb_to_original
            .get(&thumb)
            .map(|record| record.original.clone());
        let old_orig = old_orig?;
        if old_orig == original {
            // The URI did not change; only refresh the metadata stamp so the
            // next sweep can skip reading this file.
            self.thumb_to_original.insert(
                thumb,
                ThumbRecord {
                    original,
                    fingerprint,
                },
            );
            return None;
        }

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
        self.thumb_to_original.insert(
            thumb,
            ThumbRecord {
                original,
                fingerprint,
            },
        );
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
        let orig = self.thumb_to_original.remove(thumb)?.original;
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
        if self.last_mount_refresh.elapsed() >= MOUNT_REFRESH_INTERVAL {
            self.refresh_mounts();
        }

        // Overflow / rescan. The sweep below scans every cache directory, so
        // pending Create events are already covered.
        if event.need_rescan() {
            self.pending_upserts.clear();
            self.pending_tree_purges.clear();
            self.tree_purge_deadline = None;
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
        path.starts_with(&self.cfg.cache_dir)
    }

    fn handle_cache_event(&mut self, ws: &mut WatchSet, path: &Path, kind: &EventKind) {
        let root = self.cache_root();
        let fail_root = root.join("fail");

        // Cache root, fail root, size dir or fail/<app> dir. Reconcile the
        // whole tree so stale index entries are cleaned up as well.
        let is_size_dir = path.parent() == Some(root.as_path())
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| cache::THUMBNAIL_SIZES.contains(&n));
        let is_app_dir = path.parent() == Some(fail_root.as_path());
        if path == root || path == fail_root || is_size_dir || is_app_dir {
            self.run_sweep(ws);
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
            ThumbAction::Upsert => {
                if matches!(kind, EventKind::Create(_)) {
                    // Defer Create briefly: a following Close(Write) is the
                    // point where the file is complete.
                    self.pending_upserts
                        .insert(path.to_path_buf(), Instant::now() + UPSERT_DEBOUNCE);
                } else {
                    self.pending_upserts.remove(path);
                    self.upsert_thumbnail(path, ws);
                }
            }
            ThumbAction::Remove => {
                self.pending_upserts.remove(path);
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
            Err(_) => {
                // If the file disappeared or became inaccessible, do not keep
                // an old mapping that could later delete an unrelated file.
                self.remove_indexed_thumb(thumb, ws);
                return;
            }
        };
        if !meta.is_file() || meta.len() > cache::MAX_THUMBNAIL_BYTES {
            // A thumbnail replaced by a symlink, directory or oversized file
            // is no longer a valid cache entry.
            self.remove_indexed_thumb(thumb, ws);
            return;
        }
        let fingerprint = cache::FileFingerprint::from_metadata(&meta);
        let uri = match cache::read_thumb_uri(thumb) {
            Ok(Some(u)) => u,
            Ok(None) | Err(_) => {
                self.remove_indexed_thumb(thumb, ws);
                return;
            }
        };
        let orig = match uri::decode(&uri) {
            Ok(p) => p,
            Err(_) => {
                self.remove_indexed_thumb(thumb, ws);
                return;
            }
        };
        // check gone
        if self.path_gone_safely(&orig) == sweep::GoneStatus::Gone {
            self.remove_indexed_thumb(thumb, ws);
            self.remove_orphan_thumbnail(thumb);
            return;
        }
        let parent = orig.parent().map(|p| p.to_path_buf());
        if let Some(p) = &parent {
            ws.add(p);
        }
        // Re-check after installing the watch: the original could have been
        // deleted in the window between the first check and ws.add().
        if self.path_gone_safely(&orig) == sweep::GoneStatus::Gone {
            self.remove_indexed_thumb(thumb, ws);
            self.remove_orphan_thumbnail(thumb);
            if let Some(p) = &parent {
                if !self.dir_refcount.contains_key(p) {
                    ws.remove(p);
                }
            }
            return;
        }
        if let Some(old_parent) = self.index_insert(orig, thumb.to_path_buf(), fingerprint) {
            ws.remove(&old_parent);
        }
    }

    fn remove_orphan_thumbnail(&self, thumb: &Path) {
        if self.dry_run {
            info!("Would remove thumbnail: {}", thumb.display());
            return;
        }
        match sweep::remove_thumbnail(thumb, &self.cfg.cache_dir) {
            Ok(true) => {}
            Ok(false) => debug!("thumbnail removal skipped: {}", thumb.display()),
            Err(e) => warn!("thumbnail removal failed for {}: {}", thumb.display(), e),
        }
    }

    fn handle_original_event(&mut self, ws: &mut WatchSet, path: &Path, kind: &EventKind) {
        match kind {
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_)) => {
                let gone = self.purge_original(path, ws);
                // A rename or a folder removal can take nested original
                // parents with it. File removals only need the exact purge
                // above, which keeps bulk file deletes cheap.
                let may_be_dir = !matches!(kind, EventKind::Remove(RemoveKind::File));
                if gone && may_be_dir && self.has_watched_under(path) {
                    self.pending_tree_purges.insert(path.to_path_buf());
                    self.tree_purge_deadline = Some(Instant::now() + TREE_PURGE_DEBOUNCE);
                }
            }
            _ => {}
        }
    }

    fn has_watched_under(&self, prefix: &Path) -> bool {
        let prefix_bytes = prefix.as_os_str().as_bytes();
        self.dir_refcount
            .range(prefix.to_path_buf()..)
            .take_while(|(path, _)| path.as_os_str().as_bytes().starts_with(prefix_bytes))
            .any(|(path, _)| path.starts_with(prefix))
    }

    fn purge_original(&mut self, path: &Path, ws: &mut WatchSet) -> bool {
        if self.path_gone_safely(path) != sweep::GoneStatus::Gone {
            return false;
        }
        self.purge_original_known_gone(path, ws);
        true
    }

    fn purge_original_known_gone(&mut self, path: &Path, ws: &mut WatchSet) {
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

    fn purge_original_prefixes(&mut self, prefixes: &[PathBuf], ws: &mut WatchSet) {
        // The caller has already established that every prefix is gone, so
        // every indexed path below one of them is stale. Avoid one stat per
        // original.
        let originals: Vec<PathBuf> = self
            .index
            .keys()
            .filter(|path| {
                prefixes
                    .iter()
                    .any(|prefix| path.starts_with(prefix.as_path()))
            })
            .cloned()
            .collect();
        for orig in originals {
            self.purge_original_known_gone(&orig, ws);
        }
    }

    fn run_sweep(&mut self, ws: &mut WatchSet) {
        self.refresh_mounts();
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

        // The sweep verifies every indexed original, so deferred tree purges
        // are redundant now.
        self.pending_tree_purges.clear();
        self.tree_purge_deadline = None;

        // Reconcile directory by directory. A directory that cannot be read
        // keeps its existing entries; this is safer than dropping the whole
        // index and avoids keeping a second copy of it in memory.
        for dir in cache::cache_dirs(&root) {
            if let Err(e) = self.scan_cache_dir(&dir, ws, true) {
                warn!("sweep: could not scan {}: {}", dir.display(), e);
            }
        }

        // Drop entries whose cache directory is gone. Directories that exist
        // but could not be scanned are kept above.
        let known_dirs: HashSet<PathBuf> = self
            .thumb_to_original
            .keys()
            .filter_map(|thumb| thumb.parent().map(Path::to_path_buf))
            .collect();
        for dir in known_dirs {
            let gone = match fs::metadata(&dir) {
                Ok(meta) => !meta.is_dir(),
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            };
            if !gone {
                continue;
            }
            let stale: Vec<PathBuf> = self
                .thumb_to_original
                .keys()
                .filter(|thumb| thumb.parent() == Some(dir.as_path()))
                .cloned()
                .collect();
            for thumb in stale {
                self.remove_indexed_thumb(&thumb, ws);
            }
        }

        // Verify each original once, regardless of how many thumbnail sizes
        // point to it.
        let originals: Vec<PathBuf> = self.index.keys().cloned().collect();
        for orig in originals {
            if self.path_gone_safely(&orig) == sweep::GoneStatus::Gone {
                self.purge_original_known_gone(&orig, ws);
            }
        }

        let desired = self.desired_watches();
        ws.sync(&desired);
    }
}

fn thumbnail_name_key(name: &str) -> Option<[u8; 36]> {
    let bytes = name.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    let mut key = [0u8; 36];
    key.copy_from_slice(bytes);
    Some(key)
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
        EventKind::Create(_) | EventKind::Access(AccessKind::Close(AccessMode::Write)) => {
            ThumbAction::Upsert
        }
        EventKind::Remove(_) => ThumbAction::Remove,
        _ => ThumbAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind,
        RenameMode,
    };
    use notify::RecursiveMode;
    use std::fs;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn test_watch_set() -> WatchSet {
        let (tx, _rx) = channel();
        WatchSet::new(RecommendedWatcher::new(tx, watcher_config()).unwrap())
    }

    fn write_png_contents(path: &Path, uri: Option<&str>) {
        use png::Encoder;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let file = fs::File::create(path).unwrap();
        let writer = std::io::BufWriter::new(file);
        let mut encoder = Encoder::new(writer, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        if let Some(uri) = uri {
            encoder
                .add_text_chunk("Thumb::URI".to_string(), uri.to_string())
                .unwrap();
        }
        let mut png_writer = encoder.write_header().unwrap();
        png_writer.write_image_data(&[0, 0, 0, 0]).unwrap();
        png_writer.finish().unwrap();
    }

    fn write_png(path: &Path, uri: &str) {
        write_png_contents(path, Some(uri));
    }

    fn write_png_without_uri(path: &Path) {
        write_png_contents(path, None);
    }

    #[test]
    fn thumbnail_name_key_is_fixed_size() {
        assert_eq!(thumbnail_name_key(&"a".repeat(36)), Some([b'a'; 36]));
        assert_eq!(thumbnail_name_key("short"), None);
    }

    #[test]
    fn watcher_config_excludes_self_triggering_events() {
        let mask = watcher_config().event_kinds();
        assert!(!mask.intersects(EventKindMask::ACCESS_OPEN));
        assert!(!mask.intersects(EventKindMask::ACCESS_CLOSE_NOWRITE));
        assert!(!mask.intersects(EventKindMask::MODIFY_META));
        assert!(mask.intersects(EventKindMask::CREATE));
        assert!(mask.intersects(EventKindMask::REMOVE));
        assert!(!mask.intersects(EventKindMask::MODIFY_DATA));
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
            thumbnail_action(
                &EventKind::Access(AccessKind::Close(AccessMode::Read)),
                true
            ),
            ThumbAction::Ignore
        );
        assert_eq!(
            thumbnail_action(
                &EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                true,
            ),
            ThumbAction::Ignore
        );
        // Intermediate data writes are superseded by Close(Write).
        assert_eq!(
            thumbnail_action(&EventKind::Modify(ModifyKind::Data(DataChange::Any)), true),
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
        };
        let mut daemon = Daemon::new(cfg, false, false, 60);

        let thumb = tmp.path().join("thumb.png");
        let a = tmp.path().join("a").join("file");
        let a2 = tmp.path().join("a").join("file2");
        let b = tmp.path().join("b").join("file");
        let a_parent = a.parent().unwrap().to_path_buf();
        let b_parent = b.parent().unwrap().to_path_buf();

        let fp = cache::FileFingerprint::zero();
        assert_eq!(daemon.index_insert(a.clone(), thumb.clone(), fp), None);
        assert_eq!(daemon.dir_refcount.get(&a_parent), Some(&1));

        // Same parent: the refcount goes 1 -> 0 -> 1, but the watch must
        // not be removed.
        assert_eq!(daemon.index_insert(a2, thumb.clone(), fp), None);
        assert_eq!(daemon.dir_refcount.get(&a_parent), Some(&1));

        assert_eq!(
            daemon.index_insert(b.clone(), thumb.clone(), fp),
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
        let cfg = Config { cache_dir: cache };
        let mut daemon = Daemon::new(cfg, false, false, 60);

        daemon.upsert_thumbnail(&link, &mut ws);

        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
        assert!(link.exists());
    }

    #[test]
    fn upsert_removes_mapping_when_uri_disappears() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));

        write_png_without_uri(&thumb);
        daemon.upsert_thumbnail(&thumb, &mut ws);

        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
        assert!(thumb.exists());
    }

    #[test]
    fn upsert_removes_mapping_and_thumbnail_when_original_is_gone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);

        write_png(
            &thumb,
            &format!("file://{}", tmp.path().join("missing").display()),
        );
        daemon.upsert_thumbnail(&thumb, &mut ws);

        assert!(!thumb.exists());
        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
    }

    #[test]
    fn upsert_removes_mapping_for_unreadable_or_missing_thumbnail() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);

        // Invalid PNG: read_thumb_uri returns an error.
        fs::write(&thumb, b"not a png").unwrap();
        daemon.upsert_thumbnail(&thumb, &mut ws);
        assert!(daemon.index.is_empty());
        assert!(thumb.exists());

        // Re-index, then remove the file entirely: symlink_metadata fails.
        write_png(&thumb, &format!("file://{}", original.display()));
        daemon.upsert_thumbnail(&thumb, &mut ws);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));
        fs::remove_file(&thumb).unwrap();
        daemon.upsert_thumbnail(&thumb, &mut ws);
        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
    }

    #[test]
    fn upsert_removes_mapping_for_oversized_thumbnail() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));

        let file = fs::File::create(&thumb).unwrap();
        file.set_len(cache::MAX_THUMBNAIL_BYTES + 1).unwrap();
        drop(file);
        daemon.upsert_thumbnail(&thumb, &mut ws);

        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
        assert!(thumb.exists());
    }

    #[test]
    fn incremental_sweep_skips_unchanged_thumbnails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));

        let reads = cache::read_count();
        daemon.run_sweep(&mut ws);
        assert_eq!(
            cache::read_count(),
            reads,
            "unchanged thumbnails must not be opened again"
        );
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));
    }

    #[test]
    fn incremental_sweep_adds_and_removes_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);

        // New valid entry discovered by the sweep.
        let second = normal.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.png");
        write_png(&second, &format!("file://{}", original.display()));
        daemon.run_sweep(&mut ws);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(2));

        // New orphan removed by the sweep.
        let orphan = normal.join("cccccccccccccccccccccccccccccccc.png");
        write_png(
            &orphan,
            &format!("file://{}", tmp.path().join("missing").display()),
        );
        daemon.run_sweep(&mut ws);
        assert!(!orphan.exists());
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(2));

        // Removed thumbnail disappears from the index.
        fs::remove_file(&second).unwrap();
        daemon.run_sweep(&mut ws);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));
        assert!(daemon.thumb_to_original.contains_key(&thumb));
    }

    #[test]
    fn incremental_sweep_purges_when_original_is_deleted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);
        fs::remove_file(&original).unwrap();
        daemon.run_sweep(&mut ws);

        assert!(!thumb.exists());
        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
        assert!(daemon.dir_refcount.is_empty());
    }

    #[test]
    fn incremental_sweep_updates_changed_uri_and_refcounts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let first_dir = tmp.path().join("first");
        let second_dir = tmp.path().join("second");
        fs::create_dir_all(&first_dir).unwrap();
        fs::create_dir_all(&second_dir).unwrap();
        let first = first_dir.join("a.txt");
        let second = second_dir.join("b.txt");
        fs::write(&first, b"x").unwrap();
        fs::write(&second, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", first.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);
        write_png(&thumb, &format!("file://{}", second.display()));
        daemon.run_sweep(&mut ws);

        assert!(!daemon.index.contains_key(&first));
        assert_eq!(daemon.index.get(&second).map(Vec::len), Some(1));
        assert_eq!(
            daemon.thumb_to_original.get(&thumb).map(|r| &r.original),
            Some(&second)
        );
        assert!(!daemon.dir_refcount.contains_key(&first_dir));
        assert_eq!(daemon.dir_refcount.get(&second_dir), Some(&1));
    }

    #[test]
    fn incremental_sweep_keeps_index_when_cache_root_disappears() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.initial_scan(&mut ws, true);

        let moved = tmp.path().join("cache-away");
        fs::rename(&cache, &moved).unwrap();
        daemon.run_sweep(&mut ws);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));
        fs::rename(&moved, &cache).unwrap();
    }

    #[test]
    fn create_close_is_coalesced_into_one_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        let reads = cache::read_count();

        daemon.handle_cache_event(&mut ws, &thumb, &EventKind::Create(CreateKind::File));
        assert!(daemon.pending_upserts.contains_key(&thumb));
        assert!(daemon.index.is_empty());
        assert_eq!(cache::read_count(), reads);

        daemon.handle_cache_event(
            &mut ws,
            &thumb,
            &EventKind::Access(AccessKind::Close(AccessMode::Write)),
        );
        assert!(!daemon.pending_upserts.contains_key(&thumb));
        assert_eq!(cache::read_count(), reads + 1);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));
    }

    #[test]
    fn pending_create_is_flushed_after_the_debounce() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        let reads = cache::read_count();
        daemon.handle_cache_event(&mut ws, &thumb, &EventKind::Create(CreateKind::File));
        assert_eq!(cache::read_count(), reads);

        daemon.flush_pending_upserts(
            &mut ws,
            Instant::now() + UPSERT_DEBOUNCE + Duration::from_millis(1),
        );
        assert!(daemon.pending_upserts.is_empty());
        assert_eq!(cache::read_count(), reads + 1);
        assert_eq!(daemon.index.get(&original).map(Vec::len), Some(1));
    }

    #[test]
    fn remove_cancels_a_pending_create() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache").join("thumbnails");
        let normal = cache.join("normal");
        fs::create_dir_all(&normal).unwrap();
        let original = tmp.path().join("original.txt");
        fs::write(&original, b"x").unwrap();
        let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
        write_png(&thumb, &format!("file://{}", original.display()));

        let mut daemon = Daemon::new(
            Config {
                cache_dir: cache.clone(),
            },
            false,
            false,
            60,
        );
        let mut ws = test_watch_set();
        daemon.handle_cache_event(&mut ws, &thumb, &EventKind::Create(CreateKind::File));
        assert!(daemon.pending_upserts.contains_key(&thumb));

        fs::remove_file(&thumb).unwrap();
        daemon.handle_cache_event(&mut ws, &thumb, &EventKind::Remove(RemoveKind::File));
        assert!(daemon.pending_upserts.is_empty());
        assert!(daemon.index.is_empty());
    }

    #[test]
    fn has_watched_under_uses_component_boundaries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("root");
        let cfg = Config {
            cache_dir: tmp.path().join("cache"),
        };
        let mut daemon = Daemon::new(cfg, false, false, 60);
        let fp = cache::FileFingerprint::zero();

        daemon.index_insert(base.join("a/bc/file"), tmp.path().join("one.png"), fp);
        assert!(!daemon.has_watched_under(&base.join("a/b")));

        daemon.index_insert(base.join("a/b/c/file"), tmp.path().join("two.png"), fp);
        assert!(daemon.has_watched_under(&base.join("a/b")));
        assert!(daemon.has_watched_under(&base.join("a/b/c")));
        assert!(!daemon.has_watched_under(&base.join("a/bx")));
    }

    #[test]
    fn existing_rename_destination_does_not_purge_nested_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("root");
        fs::create_dir_all(&base).unwrap();
        let original = base.join("a/file");
        let cfg = Config {
            cache_dir: tmp.path().join("cache"),
        };
        let mut daemon = Daemon::new(cfg, false, false, 60);
        let fp = cache::FileFingerprint::zero();
        daemon.index_insert(original.clone(), tmp.path().join("thumb.png"), fp);
        let mut ws = test_watch_set();

        daemon.handle_original_event(
            &mut ws,
            &base,
            &EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        );

        assert!(daemon.index.contains_key(&original));
        assert!(daemon.dir_refcount.contains_key(&base.join("a")));
    }

    #[test]
    fn directory_removal_purges_nested_without_requiring_children_to_exist() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("root");
        fs::create_dir_all(&base).unwrap();
        let nested = base.join("a/file");
        let sibling = tmp.path().join("sibling/file");
        let cfg = Config {
            cache_dir: tmp.path().join("cache"),
        };
        let mut daemon = Daemon::new(cfg, false, false, 60);
        let fp = cache::FileFingerprint::zero();
        daemon.index_insert(nested.clone(), tmp.path().join("one.png"), fp);
        daemon.index_insert(sibling.clone(), tmp.path().join("two.png"), fp);
        let mut ws = test_watch_set();

        fs::remove_dir(&base).unwrap();
        daemon.handle_original_event(&mut ws, &base, &EventKind::Remove(RemoveKind::Folder));
        assert!(daemon.pending_tree_purges.contains(&base));

        daemon.flush_pending_tree_purges(
            &mut ws,
            Instant::now() + TREE_PURGE_DEBOUNCE + Duration::from_millis(1),
        );

        assert!(!daemon.index.contains_key(&nested));
        assert!(daemon.index.contains_key(&sibling));
        assert!(!daemon.dir_refcount.contains_key(&base.join("a")));
    }

    #[test]
    fn pending_tree_purge_skips_a_recreated_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("root");
        fs::create_dir_all(&base).unwrap();
        let nested = base.join("a/file");
        let cfg = Config {
            cache_dir: tmp.path().join("cache"),
        };
        let mut daemon = Daemon::new(cfg, false, false, 60);
        let fp = cache::FileFingerprint::zero();
        daemon.index_insert(nested.clone(), tmp.path().join("thumb.png"), fp);
        let mut ws = test_watch_set();

        fs::remove_dir(&base).unwrap();
        daemon.handle_original_event(&mut ws, &base, &EventKind::Remove(RemoveKind::Folder));
        fs::create_dir_all(&base).unwrap();

        daemon.flush_pending_tree_purges(
            &mut ws,
            Instant::now() + TREE_PURGE_DEBOUNCE + Duration::from_millis(1),
        );

        assert!(daemon.index.contains_key(&nested));
        assert!(daemon.dir_refcount.contains_key(&base.join("a")));
    }

    #[test]
    fn purge_original_prefixes_removes_nested_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cache = tmp.path().join("cache");
        let cfg = Config { cache_dir: cache };
        let mut daemon = Daemon::new(cfg, false, true, 60);

        let top = tmp.path().join("origdir");
        let nested = top.join("sub");
        let a = nested.join("a.txt");
        let b = nested.join("b.txt");
        let fp = cache::FileFingerprint::zero();
        daemon.index_insert(a, tmp.path().join("a.png"), fp);
        daemon.index_insert(b, tmp.path().join("b.png"), fp);
        assert_eq!(daemon.dir_refcount.get(&nested), Some(&2));

        let (tx, _rx) = channel();
        let watcher = RecommendedWatcher::new(tx, watcher_config()).unwrap();
        let mut ws = WatchSet::new(watcher);
        daemon.purge_original_prefixes(&[top], &mut ws);

        assert!(daemon.index.is_empty());
        assert!(daemon.thumb_to_original.is_empty());
        assert!(!daemon.dir_refcount.contains_key(&nested));
    }
}
