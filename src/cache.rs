use anyhow::{Context, Result};
use log::warn;
use png::Decoder;
use png::Limits;
use std::fs;
use std::io::BufReader;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A thumbnail entry found in the cache.
#[derive(Debug, Clone)]
pub struct ThumbEntry {
    pub path: PathBuf,
    pub original_uri: Option<String>,
}

/// Metadata used to detect whether a thumbnail changed since it was indexed.
///
/// `ctime` is included because it changes on every write, even if the writer
/// preserves `mtime`. It cannot be set directly by userspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileFingerprint {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    #[cfg(test)]
    pub(crate) fn zero() -> Self {
        Self {
            dev: 0,
            ino: 0,
            size: 0,
            mtime: 0,
            mtime_nsec: 0,
            ctime: 0,
            ctime_nsec: 0,
        }
    }
}

/// A thumbnail candidate found by listing a cache directory.
#[derive(Debug)]
pub struct ThumbFile {
    pub path: PathBuf,
    pub fingerprint: FileFingerprint,
}

/// The sizes GNOME uses for thumbnails.
pub const THUMBNAIL_SIZES: &[&str] = &["normal", "large", "x-large", "xx-large"];

/// Maximum size of a thumbnail file the daemon will read.
pub const MAX_THUMBNAIL_BYTES: u64 = 16 * 1024 * 1024;

/// Returns the list of cache directories to scan (size dirs + fail dir).
pub fn cache_dirs(cache_root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for size in THUMBNAIL_SIZES {
        let p = cache_root.join(size);
        if p.is_dir() {
            dirs.push(p);
        }
    }
    // fail/gnome-thumbnail-factory
    let fail = cache_root.join("fail").join("gnome-thumbnail-factory");
    if fail.is_dir() {
        dirs.push(fail.clone());
    }
    // Also scan any other fail/* app dirs
    let fail_root = cache_root.join("fail");
    if let Ok(entries) = fs::read_dir(&fail_root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p != fail.clone() {
                dirs.push(p);
            }
        }
    }
    dirs
}

/// Check if a filename looks like a GNOME thumbnail (32 hex chars + .png).
pub fn is_thumbnail_filename(name: &str) -> bool {
    if !name.ends_with(".png") || name.len() != 36 {
        return false;
    }
    name[..32].chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
thread_local! {
    static PNG_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn read_count() -> usize {
    PNG_READS.with(std::cell::Cell::get)
}

/// Read the Thumb::URI from a PNG thumbnail file.
pub fn read_thumb_uri(path: &Path) -> Result<Option<String>> {
    #[cfg(test)]
    PNG_READS.with(|count| count.set(count.get() + 1));

    let file = fs::File::open(path).context("open thumbnail")?;
    let reader = BufReader::new(file);
    let limits = Limits {
        bytes: MAX_THUMBNAIL_BYTES as usize,
    };
    let decoder = Decoder::new_with_limits(reader, limits);
    let reader = decoder.read_info().context("read png info")?;
    let info = reader.info();
    for chunk in &info.uncompressed_latin1_text {
        if chunk.keyword == "Thumb::URI" {
            return Ok(Some(chunk.text.clone()));
        }
    }
    for chunk in &info.utf8_text {
        if chunk.keyword == "Thumb::URI" {
            return chunk
                .get_text()
                .map(Some)
                .map_err(|e| anyhow::anyhow!("decode iTXt Thumb::URI: {e}"));
        }
    }
    for chunk in &info.compressed_latin1_text {
        if chunk.keyword == "Thumb::URI" {
            return chunk
                .get_text()
                .map(Some)
                .map_err(|e| anyhow::anyhow!("decode zTXt Thumb::URI: {e}"));
        }
    }
    Ok(None)
}

/// Visit thumbnail candidates in a single directory without opening them.
pub(crate) fn visit_single_dir<F>(dir: &Path, mut visit: F) -> Result<()>
where
    F: FnMut(ThumbFile),
{
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        // The directory disappeared between discovery and scanning. Its
        // thumbnails are gone too, so an empty directory is the right view.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(anyhow::anyhow!("read_dir {}: {}", dir.display(), e)),
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            continue;
        }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if !is_thumbnail_filename(name) {
            continue;
        }
        if meta.len() > MAX_THUMBNAIL_BYTES {
            continue;
        }
        visit(ThumbFile {
            path,
            fingerprint: FileFingerprint::from_metadata(&meta),
        });
    }
    Ok(())
}

/// List thumbnail candidates in a single directory without opening them.
pub fn list_single_dir(dir: &Path) -> Result<Vec<ThumbFile>> {
    let mut files = Vec::new();
    visit_single_dir(dir, |file| files.push(file))?;
    Ok(files)
}

/// Scan a single directory for thumbnail entries.
pub fn scan_single_dir(dir: &Path) -> Result<Vec<ThumbEntry>> {
    let mut entries = Vec::new();
    visit_single_dir(dir, |file| {
        if let Some(uri) = read_thumb_uri(&file.path).ok().flatten() {
            entries.push(ThumbEntry {
                path: file.path,
                original_uri: Some(uri),
            });
        }
    })?;
    Ok(entries)
}

/// Scan the cache directories for thumbnail entries.
///
/// A directory that cannot be read is skipped so the remaining directories
/// can still be processed. Missing directories are already treated as empty.
pub fn scan(cache_root: &Path) -> Result<Vec<ThumbEntry>> {
    let mut entries = Vec::new();
    for dir in cache_dirs(cache_root) {
        match scan_single_dir(&dir) {
            Ok(mut found) => entries.append(&mut found),
            Err(e) => warn!("could not scan {}: {}", dir.display(), e),
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_missing_dir_is_empty() {
        let missing = Path::new("/definitely/not/a/thumbnail/dir");
        assert!(scan_single_dir(missing).unwrap().is_empty());
    }
}
