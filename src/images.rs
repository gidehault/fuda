//! Images pasted on the board's page. Each is checked, then saved once in `home.images()` under
//! its content's hash, `<hash16>.<ext>`: the folder `kanzo sync` and `kanzo share` already carry.

use std::io;
use std::path::{Path, PathBuf};

use crate::store::IMAGE_TYPES;

/// The largest image the board takes.
pub const LIMIT: usize = 25 * 1024 * 1024;

/// The extension of an image of type `mime`, or why it is refused.
pub fn check(mime: Option<&str>, bytes: &[u8]) -> Result<&'static str, String> {
    let Some(&(ext, mime)) = IMAGE_TYPES.iter().find(|(_, m)| Some(*m) == mime) else {
        return Err("paste a PNG, JPEG, GIF or WebP image".into());
    };
    if bytes.is_empty() {
        return Err("the image is empty".into());
    }
    if bytes.len() > LIMIT {
        return Err("the image is over 25 MB".into());
    }
    if !starts_like(ext, bytes) {
        return Err(format!("the data is not {mime}"));
    }
    Ok(ext)
}

/// Each type's signature, so a file named .png that isn't one is never saved.
fn starts_like(ext: &str, b: &[u8]) -> bool {
    match ext {
        "png" => b.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" => b.starts_with(&[0xff, 0xd8, 0xff]),
        "gif" => b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a"),
        "webp" => b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP",
        _ => false,
    }
}

/// Writes a checked image, unless it is there already, and returns its path.
pub fn write(dir: &Path, ext: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    // The hash the board always used, so an image keeps its name.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    let path = dir.join(format!("{:016x}.{ext}", hasher.finish()));
    if !path.exists() {
        crate::home::write_whole(&path, bytes)?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n tiny";

    #[test]
    fn checks_type_signature_and_size() {
        assert_eq!(check(Some("image/png"), PNG), Ok("png"));
        assert_eq!(check(Some("image/webp"), b"RIFF\0\0\0\0WEBPVP8 "), Ok("webp"));
        assert_eq!(check(Some("image/gif"), b"GIF89a.."), Ok("gif"));
        assert_eq!(check(Some("image/jpeg"), &[0xff, 0xd8, 0xff, 0xe0]), Ok("jpg"));
        assert!(check(Some("image/svg+xml"), b"<svg/>").unwrap_err().contains("PNG, JPEG"));
        assert!(check(None, PNG).is_err());
        assert_eq!(check(Some("image/png"), b"").unwrap_err(), "the image is empty");
        assert_eq!(check(Some("image/jpeg"), PNG).unwrap_err(), "the data is not image/jpeg");
        let big = [PNG, &vec![0; LIMIT][..]].concat();
        assert_eq!(check(Some("image/png"), &big).unwrap_err(), "the image is over 25 MB");
    }

    #[test]
    fn keeps_the_name_the_board_gave_pasted_images() {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        axum::body::Bytes::from_static(PNG).hash(&mut hasher);
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "png", PNG).unwrap();
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), format!("{:016x}.png", hasher.finish()));
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
        assert_eq!(write(dir.path(), "png", PNG).unwrap(), path);
    }
}
