//! Files other than images attached to tasks and comments: PDFs, text, archives and Office
//! documents. Each is checked, then saved once in `home.files()` under its content's hash,
//! `<hash16>.<ext>`, as images are. A file is named for people by the `fuda_attachments` row,
//! so the same content can be attached twice under two names.
//!
//! `fuda sync` carries the files up to `SYNC_LIMIT`; bigger ones stay on the computer that
//! saved them, which the row names. `fuda share` doesn't carry them yet.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use rmcp::model::{ContentBlock, ResourceContents};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::home::Home;
use crate::images;
use crate::store::{self, Attachment, Error, NewFile, Store};

/// The largest file the board takes.
pub const LIMIT: usize = 25 * 1024 * 1024;
/// Bigger files stay on the computer that saved them: `fuda sync` leaves them out.
pub const SYNC_LIMIT: u64 = 5 * 1024 * 1024;
/// The longest name kept, in characters.
const NAME_LIMIT: usize = 200;

/// What the board takes, by extension, and the type it is served as.
pub const TYPES: [(&str, &str); 9] = [
    ("pdf", "application/pdf"),
    ("txt", "text/plain; charset=utf-8"),
    ("md", "text/markdown; charset=utf-8"),
    ("csv", "text/csv; charset=utf-8"),
    ("json", "application/json"),
    ("log", "text/plain; charset=utf-8"),
    ("zip", "application/zip"),
    ("docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
    ("xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
];

const REFUSED: &str = "attach a PDF, TXT, Markdown, CSV, JSON, log, ZIP, Word (.docx) or Excel (.xlsx) file";

/// The listed extension a name ends with, in lower case.
pub fn ext_of(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    TYPES.iter().map(|(e, _)| *e).find(|e| *e == ext)
}

/// The type a listed extension is served as.
pub fn mime(ext: &str) -> &'static str {
    TYPES.iter().find(|(e, _)| *e == ext).map_or("application/octet-stream", |(_, m)| m)
}

/// The extension of a file named `name`, or why it is refused.
pub fn check(name: &str, bytes: &[u8]) -> Result<&'static str, String> {
    let Some(ext) = ext_of(name) else {
        return Err(REFUSED.into());
    };
    if bytes.is_empty() {
        return Err("the file is empty".into());
    }
    if bytes.len() > LIMIT {
        return Err("the file is over 25 MB".into());
    }
    if !starts_like(ext, bytes) {
        return Err(format!("the data is not a .{ext} file"));
    }
    Ok(ext)
}

/// A PDF or a zip (Word and Excel files are zips) by its signature; text must be UTF-8, with no
/// NUL, which no text file has.
fn starts_like(ext: &str, b: &[u8]) -> bool {
    match ext {
        "pdf" => b.starts_with(b"%PDF-"),
        "zip" | "docx" | "xlsx" => b.starts_with(b"PK\x03\x04") || b.starts_with(b"PK\x05\x06"),
        "txt" | "md" | "csv" | "json" | "log" => !b.contains(&0) && std::str::from_utf8(b).is_ok(),
        _ => false,
    }
}

/// A file name the board gave: `<hash16>.<ext>`, with a listed extension.
pub fn valid_file(file: &str) -> bool {
    match file.split_once('.') {
        Some((hash, ext)) => {
            hash.len() == 16
                && hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && TYPES.iter().any(|(e, _)| *e == ext)
        }
        None => false,
    }
}

/// The name people see and download the file as: its last path part, without control
/// characters, at most `NAME_LIMIT` characters, ending in a listed extension.
pub fn clean_name(name: &str) -> Result<String, String> {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name = name.trim();
    let Some(ext) = ext_of(name) else {
        return Err(if name.is_empty() { "the file has no name".into() } else { REFUSED.into() });
    };
    let count = name.chars().count();
    if count <= NAME_LIMIT {
        return Ok(name.to_string());
    }
    // Shortened before the extension, which says what the file is.
    let stem: String = name.chars().take(NAME_LIMIT - ext.len() - 1).collect();
    Ok(format!("{}.{ext}", stem.trim_end()))
}

/// Writes a checked file, unless it is there already, and returns its path.
pub fn write(dir: &Path, ext: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    // The same name images get, from the same hash.
    crate::images::write(dir, ext, bytes)
}

/// A saved file's bytes, at most `LIMIT`: only a regular file, never a link, a pipe or a folder.
pub fn read(dir: &Path, file: &str) -> io::Result<Vec<u8>> {
    let not_file = || io::Error::new(io::ErrorKind::InvalidInput, "not a regular file");
    if !valid_file(file) {
        return Err(not_file());
    }
    let path = dir.join(file);
    // Checked before opening too, as opening a pipe waits for a writer.
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(not_file());
    }
    let f = File::open(&path)?;
    if !f.metadata()?.is_file() {
        return Err(not_file());
    }
    let mut bytes = Vec::new();
    f.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(io::ErrorKind::FileTooLarge, "the file is over 25 MB"));
    }
    Ok(bytes)
}

/// The size of a saved file, if it is a regular file here.
fn size_here(dir: &Path, file: &str) -> Option<u64> {
    let meta = fs::symlink_metadata(dir.join(file)).ok()?;
    meta.is_file().then_some(meta.len())
}

/// This computer's name, as attachments it saves record it.
pub fn computer() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(crate::home::hostname).clone()
}

/// A file saved here, ready to attach as `name`: its size is read from the disk.
pub fn saved(home: &Home, file: &str, name: &str) -> store::Result<NewFile> {
    let size = valid_file(file).then(|| size_here(&home.files(), file)).flatten();
    let Some(size) = size else {
        return Err(Error::Invalid(format!("no saved file {file:?}; upload it again")));
    };
    Ok(NewFile { file: file.into(), name: name.into(), size: size as i64, computer: computer() })
}

/// Deletes the files in `files` no attachment uses any more.
pub fn remove_unused(dir: &Path, store: &Store, files: Vec<String>) -> store::Result<()> {
    for file in store.unused_attachments(files)? {
        let _ = fs::remove_file(dir.join(file));
    }
    Ok(())
}

/// Stages `files/` for `fuda sync`, which leaves it out of its own `git add`: each file saved
/// here up to `SYNC_LIMIT` that an attachment uses, and out of the board the tracked files
/// deleted here, too big or used by none, like an upload never attached. A file saved after the
/// listing waits for the next sync. `git` runs git in the board's folder.
pub fn stage(home: &Home, git: impl Fn(&[&str]) -> anyhow::Result<String>) -> anyhow::Result<()> {
    let dir = home.files();
    let small = |file: &str| valid_file(file) && size_here(&dir, file).is_some_and(|size| size <= SYNC_LIMIT);
    let mut here = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if small(&name) {
                here.push(name);
            }
        }
    }
    let unused = Store::open(&home.db_path(), None)?.unused_attachments(here.clone())?;
    let saved: Vec<String> = here.into_iter().filter(|f| !unused.contains(f)).map(|f| format!("files/{f}")).collect();
    let tracked = git(&["ls-files", "--", "files"])?;
    let gone: Vec<&str> = tracked.lines().filter(|path| !saved.iter().any(|s| s == path)).collect();
    // In chunks, so a board with many files stays under the command line's limit.
    for chunk in gone.chunks(200) {
        git(&[&["rm", "--cached", "--quiet", "--ignore-unmatch", "--"], chunk].concat())?;
    }
    for chunk in saved.chunks(200) {
        let paths: Vec<&str> = chunk.iter().map(String::as_str).collect();
        git(&[&["add", "--"], &paths[..]].concat())?;
    }
    Ok(())
}

/// A file an agent attaches: `data` in base64 with its `name`, or a `path` on its computer.
#[derive(Deserialize)]
pub struct Attached {
    data: Option<String>,
    name: Option<String>,
    path: Option<String>,
}

/// A local file's clean name and bytes, at most `LIMIT`.
fn read_path(path: &str) -> store::Result<(String, Vec<u8>)> {
    let name = clean_name(path).map_err(|e| Error::Invalid(format!("{path}: {e}")))?;
    let bytes = images::read_file(Path::new(path)).map_err(|e| match e.kind() {
        io::ErrorKind::FileTooLarge => Error::Invalid("the file is over 25 MB".into()),
        _ => Error::Invalid(format!("cannot read {path}: {e}")),
    })?;
    Ok((name, bytes))
}

/// Saves the images and files an agent sent in one call, all or none, 100 MB at most in all,
/// and returns the images' files and the files to attach. Only an agent on this computer
/// (`local`) can send paths.
pub fn save(
    home: &Home,
    images: Option<&[images::Attached]>,
    files: Option<&[Attached]>,
    local: bool,
) -> store::Result<(Vec<String>, Vec<NewFile>)> {
    let (mut checked, mut total) = (Vec::new(), 0);
    for file in files.unwrap_or_default() {
        let (name, bytes) = match file {
            Attached { path: Some(path), .. } if local => read_path(path)?,
            Attached { path: Some(_), .. } => {
                return Err(Error::Invalid("Over HTTP, send files as data and name, not path.".into()));
            }
            Attached { data: Some(data), name: Some(name), .. } => {
                (clean_name(name).map_err(Error::Invalid)?, images::decode(data, "file")?)
            }
            _ => return Err(Error::Invalid("Each file needs data and name, or path.".into())),
        };
        let ext = check(&name, &bytes).map_err(Error::Invalid)?;
        total += bytes.len();
        if total > images::CALL_LIMIT {
            return Err(Error::Invalid("the images and files are over 100 MB in all".into()));
        }
        checked.push((name, ext, bytes));
    }
    let images = images::save(&home.images(), images, local, total)?;
    let dir = home.files();
    let mut saved = Vec::new();
    for (name, ext, bytes) in checked {
        let path = write(&dir, ext, &bytes).map_err(|e| Error::Invalid(format!("cannot save the file: {e}")))?;
        let file = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        saved.push(NewFile { file, name, size: bytes.len() as i64, computer: computer() });
    }
    Ok((images, saved))
}

/// What a tool adds to its reply when it attached files.
pub fn attached(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "\n1 file attached.".into(),
        n => format!("\n{n} files attached."),
    }
}

/// On a computer that joined a shared board, the host can't read this computer's paths: the
/// files go as data instead. `used` counts the bytes read so far in this call, images too.
pub fn inline_paths(args: Option<&mut Map<String, Value>>, used: &mut usize) -> Result<(), String> {
    let Some(files) = args.and_then(|a| a.get_mut("files")).and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for file in files {
        if let Some(path) = file.get("path").and_then(Value::as_str) {
            let (name, bytes) = read_path(path).map_err(|e| e.to_string())?;
            check(&name, &bytes)?;
            images::count(used, bytes.len())?;
            *file = json!({ "data": B64.encode(bytes), "name": name });
        }
    }
    Ok(())
}

/// An attachment as the board shows it.
#[derive(Debug, Serialize)]
pub struct Shown {
    pub id: i64,
    pub comment_id: Option<i64>,
    pub name: String,
    pub size: i64,
    pub computer: String,
    /// The file is on this computer, so it can be downloaded.
    pub here: bool,
}

pub fn shown(home: &Home, attachments: Vec<Attachment>) -> Vec<Shown> {
    let dir = home.files();
    attachments
        .into_iter()
        .map(|a| Shown {
            here: size_here(&dir, &a.file).is_some(),
            id: a.id,
            comment_id: a.comment_id,
            name: a.name,
            size: a.size,
            computer: a.computer,
        })
        .collect()
}

/// An attachment as an MCP resource: text for a text file, base64 for the others.
pub fn content(home: &Home, a: &Attachment) -> Result<ContentBlock, String> {
    let bytes = read(&home.files(), &a.file).map_err(|e| match e.kind() {
        io::ErrorKind::FileTooLarge => e.to_string(),
        _ => format!("File #{} {} is not on this computer; it was saved on {}.", a.id, a.name, a.computer),
    })?;
    let ext = a.file.rsplit_once('.').map_or("", |(_, ext)| ext);
    let mut uri = format!("fuda://files/{}/", a.id);
    for b in a.name.bytes() {
        // Unreserved characters stay; the rest are percent-encoded.
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    let contents = match matches!(ext, "txt" | "md" | "csv" | "json" | "log") {
        true => String::from_utf8(bytes).map_err(|e| e.into_bytes()),
        false => Err(bytes),
    };
    let contents = match contents {
        Ok(text) => ResourceContents::text(text, uri),
        Err(bytes) => ResourceContents::blob(B64.encode(bytes), uri),
    };
    let mime = mime(ext).split(';').next().unwrap_or_default();
    Ok(ContentBlock::resource(contents.with_mime_type(mime)))
}

/// `Files: #12 rapport.pdf (240 KB), #13 notes.md (2 KB)`, as `get_task` lists them.
pub fn line<'a>(files: impl Iterator<Item = &'a Shown>) -> String {
    let files: Vec<String> = files
        .map(|f| {
            let away = if f.here { "" } else { " (not here)" };
            format!("#{} {} ({}){away}", f.id, f.name, size(f.size))
        })
        .collect();
    if files.is_empty() { String::new() } else { format!("Files: {}", files.join(", ")) }
}

fn size(bytes: i64) -> String {
    const MB: i64 = 1024 * 1024;
    if bytes < MB {
        format!("{} KB", ((bytes + 1023) / 1024).max(1))
    } else {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_joined_call_reads_at_most_100_mb_of_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        fs::write(&path, vec![b'a'; 21 << 20]).unwrap();
        let path = path.to_str().unwrap();
        let mut args = json!({ "files": [{ "path": path }, { "path": path }, { "path": path }, { "path": path }] });
        let mut used = 0;
        inline_paths(args.as_object_mut(), &mut used).unwrap();
        assert_eq!(args["files"][3]["name"], "big.txt");
        let mut args = json!({ "files": [{ "path": path }, { "path": path }, { "path": path }, { "path": path }, { "path": path }] });
        let mut used = 0;
        assert_eq!(
            inline_paths(args.as_object_mut(), &mut used).unwrap_err(),
            "the images and files are over 100 MB in all"
        );
        assert!(args["files"][4].get("data").is_none(), "the fifth never goes as data");
    }

    #[test]
    fn checks_type_signature_and_size() {
        assert_eq!(check("Rapport.PDF", b"%PDF-1.7 ..."), Ok("pdf"));
        assert_eq!(check("a.zip", b"PK\x05\x06"), Ok("zip"));
        assert_eq!(check("a.docx", b"PK\x03\x04..."), Ok("docx"));
        assert_eq!(check("a.xlsx", b"PK\x03\x04..."), Ok("xlsx"));
        for name in ["a.txt", "a.md", "a.csv", "a.json", "a.log"] {
            assert!(check(name, "héllo, 世界\n".as_bytes()).is_ok(), "{name}");
        }
        for name in ["a.html", "a.svg", "a.exe", "a.png", "pdf", "a", ""] {
            assert_eq!(check(name, b"%PDF-").unwrap_err(), REFUSED, "{name}");
        }
        assert_eq!(check("a.pdf", b"").unwrap_err(), "the file is empty");
        assert_eq!(check("a.pdf", b"<html>").unwrap_err(), "the data is not a .pdf file");
        assert_eq!(check("a.docx", b"%PDF-").unwrap_err(), "the data is not a .docx file");
        assert_eq!(check("a.txt", b"a\0b").unwrap_err(), "the data is not a .txt file");
        assert_eq!(check("a.md", b"\xff\xfe").unwrap_err(), "the data is not a .md file");
        let big = [b"%PDF-".as_slice(), &vec![0; LIMIT]].concat();
        assert_eq!(check("a.pdf", &big).unwrap_err(), "the file is over 25 MB");
    }

    #[test]
    fn one_call_attaches_at_most_100_mb_of_images_and_files() {
        use base64::Engine;
        let dir = tempfile::tempdir().unwrap();
        let home = Home::open(dir.path().to_path_buf()).unwrap();
        let pdf = |n: u8| {
            let mut bytes = vec![n; LIMIT];
            bytes[..5].copy_from_slice(b"%PDF-");
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            serde_json::from_value(serde_json::json!({ "data": data, "name": "a.pdf" })).unwrap()
        };
        let files: Vec<Attached> = (0..4).map(pdf).collect();
        let png = serde_json::json!([{ "data": "iVBORw0KGgoB", "mime": "image/png" }]);
        let images: Vec<images::Attached> = serde_json::from_value(png).unwrap();
        let refused = save(&home, Some(&images), Some(&files), true).unwrap_err();
        assert_eq!(refused.to_string(), "the images and files are over 100 MB in all");
        let files: Vec<Attached> = (0..5).map(pdf).collect();
        let refused = save(&home, None, Some(&files), true).unwrap_err();
        assert_eq!(refused.to_string(), "the images and files are over 100 MB in all");
        assert!(!home.files().exists() && !home.images().exists(), "nothing saved");
    }

    #[test]
    fn files_are_listed_in_one_short_line() {
        let shown =
            |id, size, here| Shown { id, comment_id: None, name: "a.pdf".into(), size, computer: "pc".into(), here };
        let files = [shown(12, 240 * 1024, true), shown(13, 1, true), shown(14, 3 * 1024 * 1024 + 300_000, false)];
        assert_eq!(line(files.iter()), "Files: #12 a.pdf (240 KB), #13 a.pdf (1 KB), #14 a.pdf (3.3 MB) (not here)");
        assert_eq!(line(files[..0].iter()), "");
    }

    #[test]
    fn only_names_the_board_gave_are_files() {
        assert!(valid_file("6fec521a01297ab5.pdf"));
        assert!(valid_file("6fec521a01297ab5.xlsx"));
        for bad in ["6FEC521A01297AB5.pdf", "6fec521a01297ab5.png", "6fec521a01297ab.pdf", "../etc/passwd", "x.pdf"] {
            assert!(!valid_file(bad), "{bad}");
        }
        assert!(!valid_file("6fec521a01297ab5.pdf.part"));
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name(" ../../etc/rapport.pdf ").unwrap(), "rapport.pdf");
        assert_eq!(clean_name("C:\\Users\\me\\notes.MD").unwrap(), "notes.MD");
        assert_eq!(clean_name("a\nb\u{7}.txt").unwrap(), "ab.txt");
        assert_eq!(clean_name("").unwrap_err(), "the file has no name");
        assert_eq!(clean_name("dir/").unwrap_err(), "the file has no name");
        assert_eq!(clean_name("page.html").unwrap_err(), REFUSED);
        let long = clean_name(&format!("{}.pdf", "é".repeat(300))).unwrap();
        assert_eq!(long.chars().count(), NAME_LIMIT);
        assert!(long.ends_with("é.pdf"));
    }

    #[test]
    fn writes_once_by_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "pdf", b"%PDF-1").unwrap();
        let file = path.file_name().unwrap().to_str().unwrap();
        assert!(valid_file(file), "{file}");
        assert_eq!(write(dir.path(), "pdf", b"%PDF-1").unwrap(), path);
        assert_eq!(read(dir.path(), file).unwrap(), b"%PDF-1");
    }

    #[test]
    fn reads_only_regular_files_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = "0123456789abcdef.pdf";
        assert_eq!(read(dir.path(), file).unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::create_dir(dir.path().join(file)).unwrap();
        assert_eq!(read(dir.path(), file).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        fs::remove_dir(dir.path().join(file)).unwrap();
        fs::write(dir.path().join(file), vec![b'%'; LIMIT + 1]).unwrap();
        assert_eq!(read(dir.path(), file).unwrap_err().kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(read(dir.path(), "../x.pdf").unwrap_err().kind(), io::ErrorKind::InvalidInput);
        #[cfg(unix)]
        {
            let secret = dir.path().join("secret.txt");
            fs::write(&secret, "secret").unwrap();
            let link = "fedcba9876543210.txt";
            std::os::unix::fs::symlink(&secret, dir.path().join(link)).unwrap();
            assert_eq!(read(dir.path(), link).unwrap_err().kind(), io::ErrorKind::InvalidInput);
            assert_eq!(size_here(dir.path(), link), None);
            // A pipe is refused without waiting for a writer.
            let fifo = "00000000000000aa.log";
            assert!(std::process::Command::new("mkfifo").arg(dir.path().join(fifo)).status().unwrap().success());
            assert_eq!(read(dir.path(), fifo).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }
}
