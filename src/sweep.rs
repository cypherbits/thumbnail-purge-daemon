use anyhow::Result;
use log::{debug, info, warn};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::cache;
use crate::uri;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoneStatus {
    Gone,
    Exists,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountEntry {
    id: u64,
    point: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MountTable {
    entries: Vec<MountEntry>,
}

impl MountTable {
    pub(crate) fn read() -> Self {
        let content = match fs::read_to_string("/proc/self/mountinfo") {
            Ok(content) => content,
            Err(e) => {
                debug!("could not read /proc/self/mountinfo: {}", e);
                return Self::default();
            }
        };
        Self::parse(&content)
    }

    fn parse(content: &str) -> Self {
        let mut entries = Vec::new();
        for line in content.lines() {
            let mut fields = line.split_whitespace();
            let Some(id) = fields.next().and_then(|value| value.parse().ok()) else {
                continue;
            };
            // Skip parent id, major:minor and root. The next field is the
            // mount point.
            if fields.next().is_none() || fields.next().is_none() || fields.next().is_none() {
                continue;
            }
            let Some(point) = fields.next() else {
                continue;
            };
            entries.push(MountEntry {
                id,
                point: decode_mount_point(point),
            });
        }
        Self { entries }
    }

    fn nearest(&self, path: &Path) -> Option<&MountEntry> {
        self.entries
            .iter()
            .filter(|entry| path.starts_with(&entry.point))
            .max_by_key(|entry| entry.point.as_os_str().len())
    }

    fn entry_at(&self, point: &Path) -> Option<&MountEntry> {
        self.entries.iter().find(|entry| entry.point == point)
    }

    /// Returns true when the nearest mount point containing `path` is a mount
    /// inside a removable-media root (for example `/run/media/user/USB`).
    ///
    /// Ancestor mounts such as `/run` (tmpfs) or the removable root itself
    /// (`/media`, `/mnt`, `/run/media`) are not enough: if a USB device is
    /// unmounted, the path is still under `/run` but the device is not mounted.
    fn is_removable_mounted(&self, path: &Path) -> bool {
        self.nearest(path)
            .is_some_and(|entry| is_removable_mount_point(&entry.point))
    }

    #[cfg(test)]
    fn from_points(points: &[&str]) -> Self {
        Self {
            entries: points
                .iter()
                .enumerate()
                .map(|(index, point)| MountEntry {
                    id: index as u64 + 1,
                    point: PathBuf::from(point),
                })
                .collect(),
        }
    }

    #[cfg(test)]
    fn from_entries(entries: &[(u64, &str)]) -> Self {
        Self {
            entries: entries
                .iter()
                .map(|(id, point)| MountEntry {
                    id: *id,
                    point: PathBuf::from(point),
                })
                .collect(),
        }
    }
}

/// Remembers the mounts seen by this daemon. A mount that was present when
/// the daemon started and later disappeared must not make its original files
/// look deleted.
#[derive(Debug, Clone, Default)]
pub(crate) struct MountTracker {
    known: HashMap<PathBuf, u64>,
}

impl MountTracker {
    pub(crate) fn refresh(&mut self, mounts: &MountTable) {
        for entry in &mounts.entries {
            self.known.insert(entry.point.clone(), entry.id);
        }
    }

    fn has_missing_known_mount(&self, path: &Path, mounts: &MountTable) -> bool {
        self.known.iter().any(|(point, id)| {
            path.starts_with(point)
                && mounts
                    .entry_at(point)
                    .is_none_or(|current| current.id != *id)
        })
    }
}

/// Check if a path is gone safely.
pub fn is_path_gone_safely(path: &Path) -> GoneStatus {
    let mounts = MountTable::read();
    is_path_gone_safely_with_mounts(path, &mounts, None)
}

pub(crate) fn is_path_gone_safely_with_mounts(
    path: &Path,
    mounts: &MountTable,
    tracker: Option<&MountTracker>,
) -> GoneStatus {
    match fs::metadata(path) {
        Ok(_) => GoneStatus::Exists,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if tracker.is_some_and(|tracker| tracker.has_missing_known_mount(path, mounts)) {
                return GoneStatus::Unknown;
            }
            // Keep the existing removable-media guard as a fallback for
            // callers without a mount history (for example --once).
            if is_removable_prefix(path) && !mounts.is_removable_mounted(path) {
                return GoneStatus::Unknown;
            }
            GoneStatus::Gone
        }
        Err(_) => GoneStatus::Unknown,
    }
}

fn is_removable_prefix(path: &Path) -> bool {
    path.starts_with("/media") || path.starts_with("/mnt") || path.starts_with("/run/media")
}

fn is_removable_mount_point(mp: &Path) -> bool {
    ["/media", "/mnt", "/run/media"].iter().any(|root| {
        let root = Path::new(root);
        mp.starts_with(root) && mp != root
    })
}

fn decode_mount_point(s: &str) -> PathBuf {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    // Decode \040 (space), \011 (tab), \012 (newline), \134 (backslash) and
    // any other octal escape as raw bytes, preserving non-UTF-8 paths.
    let mut bytes = Vec::with_capacity(s.len());
    let mut iter = s.bytes();
    while let Some(b) = iter.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        let mut oct = [0u8; 3];
        let mut count = 0;
        while count < oct.len() {
            match iter.next() {
                Some(d) => {
                    oct[count] = d;
                    count += 1;
                }
                None => break,
            }
        }
        if count == 3 {
            if let Ok(value) = u8::from_str_radix(std::str::from_utf8(&oct).unwrap_or(""), 8) {
                bytes.push(value);
                continue;
            }
        }
        bytes.push(b'\\');
        bytes.extend_from_slice(&oct[..count]);
    }
    PathBuf::from(OsString::from_vec(bytes))
}

/// Remove a thumbnail file safely: only if it's directly under cache_root,
/// a regular file (not symlink), and the path is valid.
///
/// Returns `true` when the file was removed (or was already gone) and
/// `false` when it was skipped or could not be removed.
pub fn remove_thumbnail(thumb_path: &Path, cache_root: &Path) -> Result<bool> {
    let canonical_root = match cache_root.canonicalize() {
        Ok(r) => r,
        Err(_) => return Ok(false), // can't canonicalize, skip
    };
    let parent = match thumb_path.parent() {
        Some(p) => p,
        None => return Ok(false),
    };
    let canonical_parent = match parent.canonicalize() {
        Ok(r) => r,
        Err(_) => return Ok(false),
    };
    if !canonical_parent.starts_with(&canonical_root) {
        warn!(
            "thumbnail not under cache root, skipping: {}",
            thumb_path.display()
        );
        return Ok(false);
    }
    // Check it's a regular file, not a symlink.
    let meta = match fs::symlink_metadata(thumb_path) {
        Ok(m) => m,
        Err(_) => return Ok(false),
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Ok(false);
    }

    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_parent = match std::ffi::CString::new(canonical_parent.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };
    let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: c_parent is a valid NUL-terminated path.
    let raw_fd = unsafe { libc::open(c_parent.as_ptr(), flags) };
    if raw_fd < 0 {
        debug!(
            "could not open thumbnail parent {}: {}",
            canonical_parent.display(),
            std::io::Error::last_os_error()
        );
        return Ok(false);
    }
    // SAFETY: raw_fd is a valid descriptor returned by open(); OwnedFd owns it.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let file_name = match thumb_path.file_name() {
        Some(n) => n,
        None => return Ok(false),
    };
    let c_name = match std::ffi::CString::new(file_name.as_bytes()) {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };
    // SAFETY: dir_fd is an open directory descriptor and c_name is a valid
    // NUL-terminated file name. unlinkat does not follow symlinks.
    let ret = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
    if ret == 0 {
        info!("Removed thumbnail: {}", thumb_path.display());
        return Ok(true);
    }

    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::NotFound {
        // Someone else removed it; the cache is clean either way.
        return Ok(true);
    }
    warn!(
        "Failed to remove thumbnail {}: {}",
        thumb_path.display(),
        err
    );
    Ok(false)
}

/// Run a full sweep, returning the number of thumbnails removed.
pub fn run(cfg: &crate::Config, dry_run: bool) -> Result<usize> {
    let mounts = MountTable::read();
    run_with_mounts(cfg, dry_run, &mounts, None)
}

pub(crate) fn run_with_mounts(
    cfg: &crate::Config,
    dry_run: bool,
    mounts: &MountTable,
    tracker: Option<&MountTracker>,
) -> Result<usize> {
    let cache_root = &cfg.cache_dir;
    if !cache_root.is_dir() {
        debug!("cache dir does not exist: {}", cache_root.display());
        return Ok(0);
    }
    let entries = cache::scan(cache_root)?;
    let mut removed = 0;
    for entry in entries {
        if let Some(uri) = &entry.original_uri {
            match uri::decode(uri) {
                Ok(path) => match is_path_gone_safely_with_mounts(&path, mounts, tracker) {
                    GoneStatus::Gone => {
                        if dry_run {
                            info!("Would remove thumbnail: {}", entry.path.display());
                            removed += 1;
                        } else if remove_thumbnail(&entry.path, cache_root)? {
                            removed += 1;
                        }
                    }
                    GoneStatus::Exists => {}
                    GoneStatus::Unknown => {
                        debug!("Skipping (unknown status): {}", entry.path.display());
                    }
                },
                Err(e) => {
                    debug!("Failed to decode URI '{}': {}", uri, e);
                }
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removable_prefix_is_component_aware() {
        assert!(is_removable_prefix(Path::new("/media/user/USB/file")));
        assert!(is_removable_prefix(Path::new("/mnt/disk/file")));
        assert!(is_removable_prefix(Path::new("/run/media/user/USB/file")));
        assert!(!is_removable_prefix(Path::new("/media2/file")));
        assert!(!is_removable_prefix(Path::new("/home/user/file")));
    }

    #[test]
    fn mount_guard_ignores_parent_tmpfs() {
        let mounts = MountTable::from_points(&["/", "/run", "/run/media"]);
        assert!(!mounts.is_removable_mounted(Path::new("/run/media/user/USB/file")));
    }

    #[test]
    fn mount_guard_accepts_device_mount() {
        let mounts = MountTable::from_points(&["/", "/run", "/run/media/user/USB"]);
        assert!(mounts.is_removable_mounted(Path::new("/run/media/user/USB/file")));
    }

    #[test]
    fn mount_guard_ignores_removable_root_mount() {
        let mounts = MountTable::from_points(&["/", "/mnt"]);
        assert!(!mounts.is_removable_mounted(Path::new("/mnt/usb/file")));
    }

    #[test]
    fn mount_guard_accepts_mnt_device() {
        let mounts = MountTable::from_points(&["/", "/mnt", "/mnt/usb"]);
        assert!(mounts.is_removable_mounted(Path::new("/mnt/usb/file")));
    }

    #[test]
    fn mount_table_parses_ids_and_escaped_points() {
        let content = "\
1 0 8:1 / / rw - ext4 /dev/sda1 rw
2 1 8:2 / /home\\040user rw - ext4 /dev/sda2 rw
";
        let mounts = MountTable::parse(content);
        assert_eq!(
            mounts
                .entry_at(Path::new("/home user"))
                .map(|entry| entry.id),
            Some(2)
        );
    }

    #[test]
    fn tracker_detects_disappeared_and_remounted_mounts() {
        let mut tracker = MountTracker::default();
        let initial = MountTable::from_entries(&[(1, "/"), (2, "/home")]);
        tracker.refresh(&initial);

        assert!(!tracker.has_missing_known_mount(Path::new("/home/user/file"), &initial));

        let unmounted = MountTable::from_points(&["/"]);
        assert!(tracker.has_missing_known_mount(Path::new("/home/user/file"), &unmounted));
        assert!(!tracker.has_missing_known_mount(Path::new("/tmp/file"), &unmounted));

        let remounted = MountTable::from_entries(&[(1, "/"), (3, "/home")]);
        assert!(tracker.has_missing_known_mount(Path::new("/home/user/file"), &remounted));
        tracker.refresh(&remounted);
        assert!(!tracker.has_missing_known_mount(Path::new("/home/user/file"), &remounted));
    }

    #[test]
    fn path_guard_returns_unknown_when_a_known_mount_disappears() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let temp_root = std::env::temp_dir();
        let temp_point = temp_root.to_str().expect("temporary directory is UTF-8");
        let missing = temp_root.join(format!(
            "tpd-mount-guard-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mounted = MountTable::from_entries(&[(1, "/"), (2, temp_point)]);
        let mut tracker = MountTracker::default();
        tracker.refresh(&mounted);
        assert_eq!(
            is_path_gone_safely_with_mounts(&missing, &mounted, Some(&tracker)),
            GoneStatus::Gone
        );

        let unmounted = MountTable::from_points(&["/"]);
        assert_eq!(
            is_path_gone_safely_with_mounts(&missing, &unmounted, Some(&tracker)),
            GoneStatus::Unknown
        );
    }

    #[test]
    fn decode_mount_point_handles_escapes_and_non_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        assert_eq!(
            decode_mount_point("/run/media/My\\040Disk"),
            PathBuf::from("/run/media/My Disk")
        );
        let expected = PathBuf::from(OsString::from_vec(b"/tmp/\xff".to_vec()));
        assert_eq!(decode_mount_point("/tmp/\\377"), expected);
    }
}
