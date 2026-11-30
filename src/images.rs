//! Images, from the board's page or from agents over MCP. Each is checked, then saved once in
//! `home.images()` under its content's hash, `<hash16>.<ext>`: the folder `kanzo sync` and
//! `kanzo share` already carry, so an image an agent sends follows the board like a pasted one.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use rmcp::model::ContentBlock;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::store::{self, Error, IMAGE_TYPES};

/// The largest image the board takes, pasted or from an agent.
pub const LIMIT: usize = 25 * 1024 * 1024;
/// An agent sends an image in base64, a third larger than the image.
pub const MCP_BODY_LIMIT: usize = LIMIT / 3 * 4 + (1 << 20);
/// What one call may attach in all, images and files, four at the limit. An HTTP body already
/// stops near this; a list of local paths has no other bound.
pub const CALL_LIMIT: usize = 4 * LIMIT;
/// How many images `get_task` sends; it names the others.
const SENT: usize = 5;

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

/// An image an agent attaches: `data` in base64 with its `mime`, or a `path` on its computer.
#[derive(Deserialize)]
pub struct Attached {
    data: Option<String>,
    mime: Option<String>,
    path: Option<String>,
}

/// Saves the images an agent sent, all or none, and returns their files. Only an agent on
/// this computer (`local`) can send a path. `used` is what the call's files already take.
pub fn save(dir: &Path, images: Option<&[Attached]>, local: bool, used: usize) -> store::Result<Vec<String>> {
    let (mut checked, mut total) = (Vec::new(), used);
    for image in images.unwrap_or_default() {
        let (mime, bytes) = match image {
            Attached { path: Some(path), .. } if local => read(path)?,
            Attached { path: Some(_), .. } => {
                return Err(Error::Invalid("Over HTTP, send images as data and mime, not path.".into()));
            }
            Attached { data: Some(data), mime, .. } => (mime.clone().unwrap_or_default(), decode(data, "image")?),
            _ => return Err(Error::Invalid("Each image needs data and mime, or path.".into())),
        };
        let ext = check(Some(&mime), &bytes).map_err(Error::Invalid)?;
        total += bytes.len();
        if total > CALL_LIMIT {
            let what = if used > 0 { "the images and files" } else { "the images" };
            return Err(Error::Invalid(format!("{what} are over 100 MB in all")));
        }
        checked.push((ext, bytes));
    }
    let mut files = Vec::new();
    for (ext, bytes) in checked {
        let path = write(dir, ext, &bytes).map_err(|e| Error::Invalid(format!("cannot save the image: {e}")))?;
        files.push(path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
    }
    Ok(files)
}

/// Base64 that would decode to more than an image's limit, a file's too, is refused before it
/// is decoded. `what` it is names it in errors.
pub fn decode(data: &str, what: &str) -> store::Result<Vec<u8>> {
    let data: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let padding = data.bytes().rev().take_while(|b| *b == b'=').count().min(2);
    if (data.len() / 4 * 3).saturating_sub(padding) > LIMIT {
        return Err(Error::Invalid(format!("the {what} is over 25 MB")));
    }
    B64.decode(data).map_err(|_| Error::Invalid(format!("{what} data is not base64")))
}

/// A regular file's bytes, at most `LIMIT`: a pipe or a growing file can't make it read more.
pub fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let not_file = || io::Error::new(io::ErrorKind::InvalidInput, "not a regular file");
    // Checked before opening too, as opening a pipe waits for a writer.
    if !std::fs::metadata(path)?.is_file() {
        return Err(not_file());
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_file());
    }
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(io::ErrorKind::FileTooLarge, "the image is over 25 MB"));
    }
    Ok(bytes)
}

/// A local image's type, by its extension, and its bytes.
fn read(path: &str) -> store::Result<(String, Vec<u8>)> {
    let ext = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let ext = if ext == "jpeg" { "jpg".to_string() } else { ext };
    let Some((_, mime)) = IMAGE_TYPES.iter().find(|(e, _)| *e == ext) else {
        return Err(Error::Invalid(format!("{path} is not a PNG, JPEG, GIF or WebP file")));
    };
    let bytes = read_file(Path::new(path)).map_err(|e| match e.kind() {
        io::ErrorKind::FileTooLarge => Error::Invalid(e.to_string()),
        _ => Error::Invalid(format!("cannot read {path}: {e}")),
    })?;
    Ok((mime.to_string(), bytes))
}

/// On a computer that joined a shared board, the host can't read this computer's paths: the
/// images go as data instead. `used` counts the bytes read so far in this call, at most `CALL_LIMIT`.
pub fn inline_paths(args: Option<&mut Map<String, Value>>, used: &mut usize) -> Result<(), String> {
    let Some(images) = args.and_then(|a| a.get_mut("images")).and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for image in images {
        if let Some(path) = image.get("path").and_then(Value::as_str) {
            let (mime, bytes) = read(path).map_err(|e| e.to_string())?;
            count(used, bytes.len())?;
            *image = json!({ "data": B64.encode(bytes), "mime": mime });
        }
    }
    Ok(())
}

/// Adds `n` bytes to a call's `used`, refused past `CALL_LIMIT` before more is read.
pub fn count(used: &mut usize, n: usize) -> Result<(), String> {
    *used += n;
    if *used > CALL_LIMIT { Err("the images and files are over 100 MB in all".into()) } else { Ok(()) }
}

/// One saved image as MCP content. `file` may be its whole path, as `get_task` shows it.
pub fn content(dir: &Path, file: &str) -> Result<ContentBlock, String> {
    let file = file.trim().rsplit(['/', '\\']).next().unwrap_or_default();
    let mime = IMAGE_TYPES.iter().find(|(e, _)| file.rsplit_once('.').is_some_and(|(_, x)| x == *e));
    let (Some((_, mime)), true) = (mime, store::valid_image_file(file)) else {
        return Err(format!("{file:?} is not an image Fuda saved"));
    };
    let bytes = read_file(&dir.join(file)).map_err(|e| match e.kind() {
        io::ErrorKind::FileTooLarge => e.to_string(),
        _ => format!("No image {file} on this board."),
    })?;
    Ok(ContentBlock::image(B64.encode(bytes), *mime))
}

/// The first images as content, then a line naming the others, which are never read.
pub fn contents(dir: &Path, files: Vec<String>) -> Vec<ContentBlock> {
    let (mut out, mut rest) = (Vec::new(), Vec::new());
    for file in files {
        match (out.len() < SENT).then(|| content(dir, &file)) {
            Some(Ok(image)) => out.push(image),
            _ => rest.push(file),
        }
    }
    if !rest.is_empty() {
        let images = if rest.len() == 1 { "image" } else { "images" };
        out.push(ContentBlock::text(format!("{} more {images}: get_image {}", rest.len(), rest.join(", "))));
    }
    out
}

/// What a tool adds to its reply when it saved images.
pub fn attached(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "\n1 image attached.".into(),
        n => format!("\n{n} images attached."),
    }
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
    fn an_agent_image_over_the_limit_is_refused_unsaved() {
        let dir = tempfile::tempdir().unwrap();
        let big = [PNG, &vec![0; LIMIT][..]].concat();
        let image = Attached { data: Some(B64.encode(&big)), mime: Some("image/png".into()), path: None };
        let refused = save(dir.path(), Some(&[image]), true, 0).unwrap_err();
        assert_eq!(refused.to_string(), "the image is over 25 MB");
        let shot = dir.path().join("big.png");
        std::fs::write(&shot, &big).unwrap();
        let path = Some(shot.display().to_string());
        let refused = save(dir.path(), Some(&[Attached { data: None, mime: None, path }]), true, 0).unwrap_err();
        assert_eq!(refused.to_string(), "the image is over 25 MB");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "only big.png");
        // Saved by hand, as if the board took a bigger one once: never sent whole.
        let saved = "0123456789abcdef.png";
        std::fs::rename(&shot, dir.path().join(saved)).unwrap();
        assert_eq!(content(dir.path(), saved).unwrap_err(), "the image is over 25 MB");
    }

    #[test]
    fn base64_too_long_is_refused_before_decoding() {
        // Not even base64: refused for its length alone.
        let long = "!".repeat(LIMIT / 3 * 4 + 8);
        assert_eq!(decode(&long, "image").unwrap_err().to_string(), "the image is over 25 MB");
        assert_eq!(decode(&long, "file").unwrap_err().to_string(), "the file is over 25 MB");
        let at_limit = B64.encode(vec![0; LIMIT]);
        assert_eq!(decode(&at_limit, "image").unwrap().len(), LIMIT);
    }

    #[test]
    fn one_call_attaches_at_most_100_mb() {
        let dir = tempfile::tempdir().unwrap();
        let image = |n: u8| {
            let mut bytes = vec![n; LIMIT];
            bytes[..PNG.len()].copy_from_slice(PNG);
            Attached { data: Some(B64.encode(bytes)), mime: Some("image/png".into()), path: None }
        };
        let images: Vec<Attached> = (0..5).map(image).collect();
        let refused = save(dir.path(), Some(&images), true, 0).unwrap_err();
        assert_eq!(refused.to_string(), "the images are over 100 MB in all");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn only_regular_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("x.png");
        std::fs::create_dir(&folder).unwrap();
        let path = Some(folder.display().to_string());
        let refused = save(dir.path(), Some(&[Attached { data: None, mime: None, path }]), true, 0).unwrap_err();
        assert!(refused.to_string().ends_with("not a regular file"), "{refused}");
        // A pipe is refused without waiting for a writer.
        let fifo = dir.path().join("0123456789abcdef.png");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        assert_eq!(
            content(dir.path(), "0123456789abcdef.png").unwrap_err(),
            "No image 0123456789abcdef.png on this board."
        );
        let path = Some(fifo.display().to_string());
        let refused = save(dir.path(), Some(&[Attached { data: None, mime: None, path }]), true, 0).unwrap_err();
        assert!(refused.to_string().ends_with("not a regular file"), "{refused}");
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
