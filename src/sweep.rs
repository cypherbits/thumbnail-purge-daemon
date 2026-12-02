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
        if path.starts_with(mp)
            && best.is_none_or(|b| mp.as_os_str().len() > b.as_os_str().len())
        {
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
    // Decode \040 (space), \011 (tab), \012 (newline), \134 (backslash)
    let mut result = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            // read 3 octal digits
            let mut oct = String::new();
            for _ in 0..3 {
                if let Some(d) = chars.next() {
                    oct.push(d);
                }
            }
            if let Ok(b) = u8::from_str_radix(&oct, 8) {
                result.push(b as char);
            } else {
                result.push('\\');
                result.push_str(&oct);
            }
        } else {
            result.push(c);
        }
    }
    PathBuf::from(result)
}

/// Remove a thumbnail file safely: only if it's directly under cache_root,
/// a regular file (not symlink), and the path is valid.
pub fn remove_thumbnail(thumb_path: &Path, cache_root: &Path) -> Result<()> {
    let canonical_root = match cache_root.canonicalize() {
        Ok(r) => r,
        Err(_) => return Ok(()), // can't canonicalize, skip
    };
    let parent = match thumb_path.parent() {
        Some(p) => p,
        None => return Ok(()),
    };
    let canonical_parent = match parent.canonicalize() {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    if !canonical_parent.starts_with(&canonical_root) {
        warn!("thumbnail not under cache root, skipping: {}", thumb_path.display());
        return Ok(());
    }
    // Check it's a regular file, not a symlink
    let meta = match fs::symlink_metadata(thumb_path) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Ok(());
    }
    // Use unlinkat via the parent dir fd for extra safety
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let dir_fd = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent)
    {
        Ok(f) => f,
        Err(_) => {
            // Fall back to remove_file
            match fs::remove_file(thumb_path) {
                Ok(_) => {
                    info!("Removed thumbnail: {}", thumb_path.display());
                }
                Err(e) => warn!("Failed to remove thumbnail {}: {}", thumb_path.display(), e),
            }
            return Ok(());
        }
    };
    let file_name = match thumb_path.file_name() {
        Some(n) => n,
        None => return Ok(()),
    };
    // Use libc::unlinkat
    let c_name = match std::ffi::CString::new(file_name.as_bytes()) {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    let ret = unsafe {
        libc::unlinkat(
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd),
            c_name.as_ptr(),
            0,
        )
    };
    if ret == 0 {
        info!("Removed thumbnail: {}", thumb_path.display());
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            warn!("Failed to remove thumbnail {}: {}", thumb_path.display(), err);
        }
    }
    Ok(())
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
                Ok(path) => {
                    match is_path_gone_safely(&path) {
                        GoneStatus::Gone => {
                            if dry_run {
                                info!("Would remove thumbnail: {}", entry.path.display());
                            } else {
                                remove_thumbnail(&entry.path, cache_root)?;
                            }
                            removed += 1;
                        }
                        GoneStatus::Exists => {}
                        GoneStatus::Unknown => {
                            debug!("Skipping (unknown status): {}", entry.path.display());
                        }
                    }
                }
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
}
