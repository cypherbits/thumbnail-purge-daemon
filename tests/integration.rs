use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use thumbnail_purge_daemon as tpd;

fn make_png_with_uri(path: &Path, uri: &str) {
    use png::Encoder;
    let file = fs::File::create(path).unwrap();
    let w = std::io::BufWriter::new(file);
    let mut enc = Encoder::new(w, 1, 1);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.add_text_chunk("Thumb::URI".to_string(), uri.to_string())
        .unwrap();
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&[0u8, 0, 0, 0]).unwrap();
    writer.finish().unwrap();
}

fn make_png_with_text_chunk(path: &Path, keyword: &str, text: &str, compressed: bool) {
    use png::Encoder;
    let file = fs::File::create(path).unwrap();
    let w = std::io::BufWriter::new(file);
    let mut enc = Encoder::new(w, 1, 1);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if compressed {
        enc.add_ztxt_chunk(keyword.to_string(), text.to_string())
            .unwrap();
    } else {
        enc.add_itxt_chunk(keyword.to_string(), text.to_string())
            .unwrap();
    }
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&[0u8, 0, 0, 0]).unwrap();
    writer.finish().unwrap();
}

fn cache_root(tmp: &TempDir) -> PathBuf {
    tmp.path().join("cache").join("thumbnails")
}

#[test]
fn uri_decode() {
    let uri = "file:///tmp/foo/Foto%20a%C3%B1o%20%231%20100%25.jpg";
    let p = tpd::uri_to_path(uri).unwrap();
    assert_eq!(p, PathBuf::from("/tmp/foo/Foto año #1 100%.jpg"));
}

#[test]
fn uri_reject_remote() {
    assert!(tpd::uri_to_path("http://example.com/x.png").is_err());
    assert!(tpd::uri_to_path("file://remote/x.png").is_err());
}

#[test]
fn uri_reject_query_fragment_nul_and_long() {
    assert!(tpd::uri_to_path("file:///tmp/x.png?query").is_err());
    assert!(tpd::uri_to_path("file:///tmp/x.png#fragment").is_err());
    assert!(tpd::uri_to_path("file:///tmp/x%00y.png").is_err());
    assert!(tpd::uri_to_path(&format!("file:///tmp/{}", "a".repeat(8192))).is_err());
}

#[test]
fn is_thumbnail_filename() {
    assert!(tpd::is_thumbnail_filename(
        "0123456789abcdef0123456789abcdef.png"
    ));
    assert!(!tpd::is_thumbnail_filename("short.png"));
    assert!(!tpd::is_thumbnail_filename(
        "0123456789abcdef0123456789abcdef.jpg"
    ));

    // 30 ASCII bytes + 2-byte UTF-8 char + ".png" = 36 bytes. This exercises
    // the byte-length/slice path with a non-ASCII character.
    let non_ascii = format!("{}é.png", "a".repeat(30));
    assert!(!tpd::is_thumbnail_filename(&non_ascii));
}

#[test]
fn sweep_removes_orphan_keeps_valid() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let normal = cache.join("normal");
    fs::create_dir_all(&normal).unwrap();

    // valid file exists
    let valid_file = tmp.path().join("valid.txt");
    fs::write(&valid_file, "x").unwrap();
    let valid_uri = format!("file://{}", valid_file.display());
    // Percent-encode? valid_file has no special chars
    let valid_hash = "aabbccdd11223344aabbccdd11223344";
    let valid_thumb = normal.join(format!("{}.png", valid_hash));
    make_png_with_uri(&valid_thumb, &valid_uri);

    // orphan file does not exist
    let orphan_file = tmp.path().join("orphan.txt");
    let orphan_uri = format!("file://{}", orphan_file.display());
    let orphan_hash = "11223344aabbccdd11223344aabbccdd";
    let orphan_thumb = normal.join(format!("{}.png", orphan_hash));
    make_png_with_uri(&orphan_thumb, &orphan_uri);

    let cfg = tpd::Config {
        cache_dir: cache.clone(),
    };
    let removed = tpd::sweep_once(&cfg, false).unwrap();
    assert_eq!(removed, 1);
    assert!(valid_thumb.exists());
    assert!(!orphan_thumb.exists());
}

#[test]
fn sweep_handles_all_sizes_and_fail() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let orphan = tmp.path().join("missing.txt");
    let uri = format!("file://{}", orphan.display());

    for size in &["normal", "large", "x-large", "xx-large"] {
        let dir = cache.join(size);
        fs::create_dir_all(&dir).unwrap();
        make_png_with_uri(&dir.join("deadbeefdeadbeefdeadbeefdeadbeef.png"), &uri);
    }
    let fail_dir = cache.join("fail").join("gnome-thumbnail-factory");
    fs::create_dir_all(&fail_dir).unwrap();
    make_png_with_uri(&fail_dir.join("deadbeefdeadbeefdeadbeefdeadbeef.png"), &uri);

    let cfg = tpd::Config {
        cache_dir: cache.clone(),
    };
    let removed = tpd::sweep_once(&cfg, false).unwrap();
    assert_eq!(removed, 5);
}

#[test]
fn sweep_continues_when_a_directory_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    // Root can read a 000 directory, so the scenario cannot be reproduced.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let normal = cache.join("normal");
    let large = cache.join("large");
    fs::create_dir_all(&normal).unwrap();
    fs::create_dir_all(&large).unwrap();
    let orphan = tmp.path().join("missing.txt");
    let uri = format!("file://{}", orphan.display());
    let thumb = normal.join("deadbeefdeadbeefdeadbeefdeadbeef.png");
    make_png_with_uri(&thumb, &uri);

    fs::set_permissions(&large, fs::Permissions::from_mode(0o000)).unwrap();
    let cfg = tpd::Config {
        cache_dir: cache.clone(),
    };
    let result = tpd::sweep_once(&cfg, false);
    fs::set_permissions(&large, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(result.unwrap(), 1);
    assert!(!thumb.exists());
}

#[test]
fn sweep_skips_missing_uri() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let normal = cache.join("normal");
    fs::create_dir_all(&normal).unwrap();
    // PNG without Thumb::URI
    make_png_with_uri(
        &normal.join("aabbccdd11223344aabbccdd11223344.png"),
        "no-uri",
    );
    // Actually write a png without the chunk
    let p = normal.join("11223344aabbccdd11223344aabbccdd.png");
    // write minimal png without text
    {
        use png::Encoder;
        let file = fs::File::create(&p).unwrap();
        let w = std::io::BufWriter::new(file);
        let mut enc = Encoder::new(w, 1, 1);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&[0u8, 0, 0, 0]).unwrap();
        writer.finish().unwrap();
    }
    let cfg = tpd::Config {
        cache_dir: cache.clone(),
    };
    let removed = tpd::sweep_once(&cfg, false).unwrap();
    assert_eq!(removed, 0);
    assert!(p.exists());
}

#[test]
fn sweep_dry_run_does_not_delete() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let normal = cache.join("normal");
    fs::create_dir_all(&normal).unwrap();
    let orphan = tmp.path().join("missing.txt");
    let uri = format!("file://{}", orphan.display());
    let thumb = normal.join("deadbeefdeadbeefdeadbeefdeadbeef.png");
    make_png_with_uri(&thumb, &uri);
    let cfg = tpd::Config {
        cache_dir: cache.clone(),
    };
    let removed = tpd::sweep_once(&cfg, true).unwrap();
    assert_eq!(removed, 1);
    assert!(thumb.exists());
}

#[test]
fn sweep_skips_symlink() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let normal = cache.join("normal");
    fs::create_dir_all(&normal).unwrap();
    let target = tmp.path().join("real.png");
    fs::write(&target, "x").unwrap();
    let link = normal.join("aabbccdd11223344aabbccdd11223344.png");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let cfg = tpd::Config {
        cache_dir: cache.clone(),
    };
    let removed = tpd::sweep_once(&cfg, false).unwrap();
    assert_eq!(removed, 0);
    assert!(link.exists()); // symlink not removed
}

#[test]
fn is_path_gone_safely_exists() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("f.txt");
    fs::write(&p, "x").unwrap();
    assert_eq!(tpd::is_path_gone_safely(&p), tpd::sweep::GoneStatus::Exists);
}

#[test]
fn is_path_gone_safely_gone() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("nope.txt");
    assert_eq!(tpd::is_path_gone_safely(&p), tpd::sweep::GoneStatus::Gone);
}

#[test]
fn read_thumb_uri_works() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("t.png");
    make_png_with_uri(&p, "file:///tmp/x.jpg");
    assert_eq!(
        tpd::read_thumb_uri(&p).unwrap(),
        Some("file:///tmp/x.jpg".to_string())
    );
}

#[test]
fn read_thumb_uri_supports_ztxt_and_itxt() {
    let tmp = TempDir::new().unwrap();

    let ztxt = tmp.path().join("ztxt.png");
    make_png_with_text_chunk(&ztxt, "Thumb::URI", "file:///tmp/z.jpg", true);
    assert_eq!(
        tpd::read_thumb_uri(&ztxt).unwrap(),
        Some("file:///tmp/z.jpg".to_string())
    );

    let itxt = tmp.path().join("itxt.png");
    make_png_with_text_chunk(&itxt, "Thumb::URI", "file:///tmp/i.jpg", false);
    assert_eq!(
        tpd::read_thumb_uri(&itxt).unwrap(),
        Some("file:///tmp/i.jpg".to_string())
    );
}

#[test]
fn remove_thumbnail_removes_regular_file() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let normal = cache.join("normal");
    fs::create_dir_all(&normal).unwrap();
    let thumb = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
    fs::write(&thumb, b"x").unwrap();

    assert!(tpd::remove_thumbnail(&thumb, &cache).unwrap());
    assert!(!thumb.exists());
}

#[test]
fn remove_thumbnail_rejects_outside_cache() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    fs::create_dir_all(&cache).unwrap();
    let outside = tmp.path().join("outside.png");
    fs::write(&outside, b"x").unwrap();

    assert!(!tpd::remove_thumbnail(&outside, &cache).unwrap());
    assert!(outside.exists());
}

#[test]
fn remove_thumbnail_skips_symlink_file() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    let normal = cache.join("normal");
    fs::create_dir_all(&normal).unwrap();
    let target = tmp.path().join("target.png");
    fs::write(&target, b"x").unwrap();
    let link = normal.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.png");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert!(!tpd::remove_thumbnail(&link, &cache).unwrap());
    assert!(link.exists());
    assert!(target.exists());
}

#[test]
fn remove_thumbnail_skips_symlink_parent() {
    let tmp = TempDir::new().unwrap();
    let cache = cache_root(&tmp);
    fs::create_dir_all(&cache).unwrap();
    let outside_dir = tmp.path().join("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let target = outside_dir.join("thumb.png");
    fs::write(&target, b"x").unwrap();
    let link = cache.join("linkdir");
    std::os::unix::fs::symlink(&outside_dir, &link).unwrap();

    assert!(!tpd::remove_thumbnail(&link.join("thumb.png"), &cache).unwrap());
    assert!(target.exists());
}
