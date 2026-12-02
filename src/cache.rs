use anyhow::{Context, Result};
use png::Decoder;
use png::Limits;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};

/// A thumbnail entry found in the cache.
#[derive(Debug, Clone)]
pub struct ThumbEntry {
    pub path: PathBuf,
    pub original_uri: Option<String>,
}

/// The sizes GNOME uses for thumbnails.
pub const THUMBNAIL_SIZES: &[&str] = &["normal", "large", "x-large", "xx-large"];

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

/// Read the Thumb::URI from a PNG thumbnail file.
pub fn read_thumb_uri(path: &Path) -> Result<Option<String>> {
    let file = fs::File::open(path).context("open thumbnail")?;
    let reader = BufReader::new(file);
    let limits = Limits {
        bytes: 8 * 1024 * 1024,
    }; // 8 MiB cap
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

/// Scan a single directory for thumbnail entries.
pub fn scan_single_dir(dir: &Path) -> Result<Vec<ThumbEntry>> {
    let mut entries = Vec::new();
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        // The directory disappeared between discovery and scanning. Its
        // thumbnails are gone too, so an empty directory is the right view.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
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
        if meta.len() > 16 * 1024 * 1024 {
            continue;
        }
        if let Some(uri) = read_thumb_uri(&path).ok().flatten() {
            entries.push(ThumbEntry {
                path,
                original_uri: Some(uri),
            });
        }
    }
    Ok(entries)
}

/// Scan the cache directories for thumbnail entries.
pub fn scan(cache_root: &Path) -> Result<Vec<ThumbEntry>> {
    let mut entries = Vec::new();
    for dir in cache_dirs(cache_root) {
        entries.extend(scan_single_dir(&dir)?);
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
