use anyhow::{Context, Result};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use url::Url;

/// Decode a file:// URI to a local path.
pub fn decode(uri: &str) -> Result<PathBuf> {
    if uri.len() > 8192 {
        anyhow::bail!("URI too long");
    }
    let url = Url::parse(uri).context("invalid URI")?;
    if url.scheme() != "file" {
        anyhow::bail!("not a file URI");
    }
    match url.host_str() {
        None | Some("localhost") => {}
        Some(h) => anyhow::bail!("remote host: {}", h),
    }
    if url.query().is_some() || url.fragment().is_some() {
        anyhow::bail!("URI has query or fragment");
    }
    let path = url
        .to_file_path()
        .map_err(|_| anyhow::anyhow!("invalid file path"))?;
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        anyhow::bail!("path contains NUL");
    }
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir => anyhow::bail!("path contains .."),
            std::path::Component::CurDir => anyhow::bail!("path contains ."),
            _ => {}
        }
    }
    Ok(path)
}
