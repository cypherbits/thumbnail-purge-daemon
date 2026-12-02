use anyhow::Result;
use log::{debug, info, warn};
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

/// Check if a path is gone safely.
pub fn is_path_gone_safely(path: &Path) -> GoneStatus {
    match fs::metadata(path) {
        Ok(_) => GoneStatus::Exists,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Check mount guard for removable paths
            if is_removable_prefix(path) && !is_mounted(path) {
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

fn is_mounted(path: &Path) -> bool {
    is_mounted_with(path, &read_mount_points())
}

/// Returns true when the nearest mount point containing `path` is a mount
/// inside a removable-media root (for example `/run/media/user/USB`).
///
/// Ancestor mounts such as `/run` (tmpfs) or the removable root itself
/// (`/media`, `/mnt`, `/run/media`) are not enough: if a USB device is
/// unmounted, the path is still under `/run` but the device is not mounted.
fn is_mounted_with(path: &Path, mount_points: &[PathBuf]) -> bool {
    let mut best: Option<&Path> = None;
    for mp in mount_points {
        if mp == Path::new("/") {
            continue;
        }
        if path.starts_with(mp) && best.is_none_or(|b| mp.as_os_str().len() > b.as_os_str().len()) {
            best = Some(mp);
        }
    }
    best.is_some_and(is_removable_mount_point)
}

fn is_removable_mount_point(mp: &Path) -> bool {
    ["/media", "/mnt", "/run/media"].iter().any(|root| {
        let root = Path::new(root);
        mp.starts_with(root) && mp != root
    })
}

fn read_mount_points() -> Vec<PathBuf> {
    let mut points = Vec::new();
    let content = match fs::read_to_string("/proc/self/mountinfo") {
        Ok(c) => c,
        Err(_) => return points,
    };
    for line in content.lines() {
        // mount point is field 5 (1-indexed), after optional fields.
        // Format: mount_id parent_id major:minor root mount_point options optional... - fstype source super_options
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 {
            continue;
        }
        let mp = decode_mount_point(fields[4]);
        points.push(mp);
    }
    points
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
                Ok(path) => match is_path_gone_safely(&path) {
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
        let mounts = vec![
            PathBuf::from("/"),
            PathBuf::from("/run"),
            PathBuf::from("/run/media"),
        ];
        assert!(!is_mounted_with(
            Path::new("/run/media/user/USB/file"),
            &mounts
        ));
    }

    #[test]
    fn mount_guard_accepts_device_mount() {
        let mounts = vec![
            PathBuf::from("/"),
            PathBuf::from("/run"),
            PathBuf::from("/run/media/user/USB"),
        ];
        assert!(is_mounted_with(
            Path::new("/run/media/user/USB/file"),
            &mounts
        ));
    }

    #[test]
    fn mount_guard_ignores_removable_root_mount() {
        let mounts = vec![PathBuf::from("/"), PathBuf::from("/mnt")];
        assert!(!is_mounted_with(Path::new("/mnt/usb/file"), &mounts));
    }

    #[test]
    fn mount_guard_accepts_mnt_device() {
        let mounts = vec![
            PathBuf::from("/"),
            PathBuf::from("/mnt"),
            PathBuf::from("/mnt/usb"),
        ];
        assert!(is_mounted_with(Path::new("/mnt/usb/file"), &mounts));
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
