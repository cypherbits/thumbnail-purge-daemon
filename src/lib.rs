//! Core logic for the thumbnail purge daemon.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub mod cache;
pub mod daemon;
pub mod lock;
pub mod sweep;
pub mod uri;
pub mod watch;

pub use daemon::Daemon;

/// Configuration for the daemon.
#[derive(Debug, Clone)]
pub struct Config {
    pub cache_dir: PathBuf,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let cache_dir = dirs::cache_dir()
            .context("could not determine cache directory")?
            .join("thumbnails");
        Ok(Self { cache_dir })
    }
}

/// Effective periodic sweep interval: `0` uses a one-hour fallback.
pub fn effective_interval(seconds: u64) -> u64 {
    if seconds == 0 {
        3600
    } else {
        seconds
    }
}

/// Run a single sweep, returning the number of thumbnails removed.
pub fn sweep_once(cfg: &Config, dry_run: bool) -> Result<usize> {
    sweep::run(cfg, dry_run)
}

/// Stateful sweep runner for long-running no-watch loops.
///
/// Keeps track of mounts observed during the session so a temporarily
/// unavailable mount is not mistaken for deleted originals.
pub struct SweepSession {
    mounts: sweep::MountTable,
    tracker: sweep::MountTracker,
}

impl SweepSession {
    pub fn new() -> Self {
        let mut session = Self {
            mounts: sweep::MountTable::default(),
            tracker: sweep::MountTracker::default(),
        };
        session.refresh();
        session
    }

    fn refresh(&mut self) {
        self.mounts = sweep::MountTable::read();
        self.tracker.refresh(&self.mounts);
    }

    /// Run one sweep with the session's mount history.
    pub fn run(&mut self, cfg: &Config, dry_run: bool) -> Result<usize> {
        self.refresh();
        sweep::run_with_mounts(cfg, dry_run, &self.mounts, Some(&self.tracker))
    }
}

impl Default for SweepSession {
    fn default() -> Self {
        Self::new()
    }
}

/// Read the Thumb::URI from a PNG thumbnail file.
pub fn read_thumb_uri(path: &Path) -> Result<Option<String>> {
    cache::read_thumb_uri(path)
}

/// Decode a file:// URI to a path.
pub fn uri_to_path(uri: &str) -> Result<PathBuf> {
    uri::decode(uri)
}

/// Check if a path is gone safely (NotFound, not permission error, not unmounted).
pub fn is_path_gone_safely(path: &Path) -> sweep::GoneStatus {
    sweep::is_path_gone_safely(path)
}

/// Remove a thumbnail file safely. Returns true when it was removed or was
/// already gone.
pub fn remove_thumbnail(path: &Path, cache_root: &Path) -> Result<bool> {
    sweep::remove_thumbnail(path, cache_root)
}

/// Get the list of thumbnail cache directories.
pub fn cache_dirs(cache_root: &Path) -> Vec<PathBuf> {
    cache::cache_dirs(cache_root)
}

/// Build an index of thumbnails.
pub fn scan_cache(cache_root: &Path) -> Result<Vec<cache::ThumbEntry>> {
    cache::scan(cache_root)
}

/// Check if a filename looks like a GNOME thumbnail (32 hex chars + .png).
pub fn is_thumbnail_filename(name: &str) -> bool {
    cache::is_thumbnail_filename(name)
}
