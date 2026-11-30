//! Attached files over HTTP: upload, attach, download and delete. A module of `web`, so it uses
//! its replies; the fork keeps it apart to stay easy to rebase on Kanzo. Open to guests on the
//! network, like images.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::{Reply, Shared, blocking, fail, with_store};
use crate::attachments;
use crate::home::Home;
use crate::store::{self, Comment, Store};

/// Kept on a downloaded file by `protect`: it may never run anything on the board's origin.
pub(super) const SANDBOX: &str = "sandbox";

pub(super) fn routes() -> Router<Arc<Home>> {
    Router::new()
        .route("/api/files", post(upload).layer(DefaultBodyLimit::max(attachments::LIMIT)))
        .route("/api/files/{id}", delete(remove))
        .route("/api/tasks/{id}/files", post(attach))
        .route("/files/{id}", get(download))
}

/// A file uploaded by `/api/files`, as a comment or a task attaches it.
#[derive(Deserialize)]
pub(super) struct Named {
    file: String,
    name: String,
}

/// The board's comments, with their files; see `add_comment` in `web`.
pub(super) fn add_comment(
    home: &Home,
    s: &Store,
    task_id: i64,
    body: &str,
    images: &[String],
    files: &[Named],
) -> store::Result<Comment> {
    let files = files.iter().map(|f| attachments::saved(home, &f.file, &f.name)).collect::<store::Result<Vec<_>>>()?;
    s.add_comment_with_files(task_id, "me", body, images, &files)
}

/// The body is the file; `X-File-Name` its name, URI-encoded, as `encodeURIComponent` does.
async fn upload(State(home): Shared, headers: HeaderMap, body: Bytes) -> Reply {
    let bad = |e: String| fail(StatusCode::BAD_REQUEST, e);
    let name = headers.get("x-file-name").and_then(|v| v.to_str().ok()).and_then(decode_uri);
    let name = attachments::clean_name(&name.unwrap_or_default()).map_err(bad)?;
    let ext = attachments::check(&name, &body).map_err(bad)?;
    let size = body.len();
    let path = blocking(move || attachments::write(&home.files(), ext, &body))
        .await?
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot save the file: {e}")))?;
    let file = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Json(json!({ "file": file, "name": name, "size": size })).into_response())
}

async fn attach(State(home): Shared, Path(id): Path<i64>, Json(f): Json<Named>) -> Response {
    with_store(home, move |h, s| s.add_attachment(id, None, &attachments::saved(h, &f.file, &f.name)?)).await
}

async fn remove(State(home): Shared, Path(id): Path<i64>) -> Response {
    with_store(home, move |h, s| {
        let removed = s.delete_attachment(id)?;
        attachments::remove_unused(&h.files(), s, vec![removed.file.clone()])?;
        Ok(removed)
    })
    .await
}

/// By id, not by file: the same content attached twice can have two names.
async fn download(State(home): Shared, Path(id): Path<i64>) -> Response {
    let found = blocking(move || {
        let attachment = home.store().and_then(|s| s.attachment(id)).ok()?;
        let bytes = attachments::read(&home.files(), &attachment.file).ok()?;
        Some((attachment, bytes))
    })
    .await;
    let Ok(Some((attachment, bytes))) = found else {
        return fail(StatusCode::NOT_FOUND, "this file is not on this computer").into_response();
    };
    let ext = attachment.file.split_once('.').map_or("", |(_, ext)| ext);
    let disposition = HeaderValue::from_str(&disposition(&attachment.name))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"));
    let mut res = bytes.into_response();
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(attachments::mime(ext)));
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(SANDBOX));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res
}

/// Always a download, under its name: plain ASCII for older browsers, UTF-8 for the others.
fn disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | '%') || c == ' ' { c } else { '_' })
        .collect();
    let mut encoded = String::new();
    for b in name.bytes() {
        // RFC 8187's attr-char; everything else is percent-encoded.
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// What `encodeURIComponent` encoded, if it is UTF-8.
fn decode_uri(s: &str) -> Option<String> {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::super::{Guard, router};
    use super::*;
    use crate::push::Push;
    use crate::share::Net;

    /// The head and body of the board's answer to `method path`, with `headers` and `body`.
    async fn send(home: &Home, method: &str, path: &str, headers: &str, body: &[u8]) -> (String, Vec<u8>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let guard = Arc::new(Guard::new(port, Ipv4Addr::LOCALHOST.into(), Net::Private, Vec::new()));
        let app = router(home.clone(), guard, CancellationToken::new(), Arc::new(Push::load(home)));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let head = format!(
            "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n{headers}Content-Length: {}\r\n\r\n",
            body.len()
        );
        conn.write_all(head.as_bytes()).await.unwrap();
        conn.write_all(body).await.unwrap();
        let mut reply = Vec::new();
        conn.read_to_end(&mut reply).await.unwrap();
        let at = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (String::from_utf8_lossy(&reply[..at]).into_owned(), reply[at + 4..].to_vec())
    }

    fn json(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).unwrap()
    }

    fn code(head: &str) -> &str {
        head.split(' ').nth(1).unwrap()
    }

    async fn upload(home: &Home, name: &str, bytes: &[u8]) -> (String, serde_json::Value) {
        let (head, body) = send(home, "POST", "/api/files", &format!("X-File-Name: {name}\r\n"), bytes).await;
        (code(&head).to_string(), json(&body))
    }

    const JSON: &str = "Content-Type: application/json\r\n";

    #[test]
    fn files_are_uploaded_attached_downloaded_and_deleted() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let home = Home::open(tmp.path().to_path_buf()).unwrap();
            let s = home.store().unwrap();
            let p = s.create_project("api", "", None).unwrap();
            let t = s.create_task(p.id, "t", "").unwrap();

            let (code_, up) = upload(&home, "Rapport%20d%C3%A9t%22ail.pdf", b"%PDF-1.7 report").await;
            assert_eq!(code_, "200", "{up}");
            assert_eq!(up["name"], "Rapport dét\"ail.pdf");
            assert_eq!(up["size"], 15);
            let file = up["file"].as_str().unwrap().to_string();
            assert!(home.files().join(&file).is_file());

            for (name, bytes) in [("page.html", &b"<script>"[..]), ("a.pdf", b"<html>"), ("", b"%PDF-")] {
                let (code_, refused) = upload(&home, name, bytes).await;
                assert_eq!(code_, "400", "{name}: {refused}");
            }

            let attach = |name: &str| json!({ "file": file, "name": name }).to_string();
            let path = format!("/api/tasks/{}/files", t.id);
            let (head, body) = send(&home, "POST", &path, JSON, attach("Rapport dét\"ail.pdf").as_bytes()).await;
            assert_eq!(code(&head), "200", "{}", String::from_utf8_lossy(&body));
            let first = json(&body)["id"].as_i64().unwrap();
            let (head, _) = send(&home, "POST", &path, JSON, attach("renamed.exe").as_bytes()).await;
            assert_eq!(code(&head), "400", "a name must keep the file's type");
            let missing = json!({ "file": "0123456789abcdef.pdf", "name": "a.pdf" }).to_string();
            let (head, _) = send(&home, "POST", &path, JSON, missing.as_bytes()).await;
            assert_eq!(code(&head), "400", "only a file saved here");

            let comment = json!({ "body": "", "files": [{ "file": file, "name": "copy.pdf" }] }).to_string();
            let comments = format!("/api/tasks/{}/comments", t.id);
            let (head, body) = send(&home, "POST", &comments, JSON, comment.as_bytes()).await;
            assert_eq!(code(&head), "200", "{}", String::from_utf8_lossy(&body));
            let comment_id = json(&body)["id"].as_i64().unwrap();

            let (head, body) = send(&home, "GET", &format!("/api/tasks/{}", t.id), "", b"").await;
            assert_eq!(code(&head), "200");
            let files = json(&body)["files"].clone();
            assert_eq!(files[0]["id"], first);
            assert_eq!(files[0]["comment_id"], serde_json::Value::Null);
            assert_eq!(files[0]["size"], 15);
            assert_eq!(files[0]["here"], true);
            assert_eq!(files[0]["computer"], attachments::computer());
            assert_eq!(files[1]["name"], "copy.pdf");
            assert_eq!(files[1]["comment_id"], comment_id);
            assert!(files[0].get("file").is_none());

            let (head, body) = send(&home, "GET", &format!("/files/{first}"), "", b"").await;
            assert_eq!(code(&head), "200");
            assert_eq!(body, b"%PDF-1.7 report");
            let head = head.to_ascii_lowercase();
            assert!(head.contains("content-type: application/pdf"), "{head}");
            assert!(head.contains("content-security-policy: sandbox\r\n"), "{head}");
            assert!(head.contains("x-content-type-options: nosniff"), "{head}");
            assert!(
                head.contains(
                    "content-disposition: attachment; filename=\"rapport d_t_ail.pdf\"; \
                     filename*=utf-8''rapport%20d%c3%a9t%22ail.pdf"
                ),
                "{head}"
            );

            // The same file attached twice: deleting one keeps it for the other.
            let (head, _) = send(&home, "DELETE", &format!("/api/files/{first}"), "", b"").await;
            assert_eq!(code(&head), "200");
            assert!(home.files().join(&file).is_file());
            let (head, _) = send(&home, "GET", &format!("/files/{first}"), "", b"").await;
            assert_eq!(code(&head), "404");
            let (head, _) = send(&home, "DELETE", &format!("/api/files/{first}"), "", b"").await;
            assert_eq!(code(&head), "404");
            let (head, _) = send(&home, "DELETE", &format!("/api/comments/{comment_id}"), "", b"").await;
            assert_eq!(code(&head), "200");
            assert!(!home.files().join(&file).exists(), "nothing uses it any more");
        });
    }

    #[test]
    fn a_file_saved_elsewhere_is_listed_but_not_here() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let home = Home::open(tmp.path().to_path_buf()).unwrap();
            let s = home.store().unwrap();
            let p = s.create_project("api", "", None).unwrap();
            let t = s.create_task(p.id, "t", "").unwrap();
            let big = store::NewFile {
                file: "0123456789abcdef.zip".into(),
                name: "big.zip".into(),
                size: 9 << 20,
                computer: "pi".into(),
            };
            let a = s.add_attachment(t.id, None, &big).unwrap();

            let (_, body) = send(&home, "GET", &format!("/api/tasks/{}", t.id), "", b"").await;
            let file = &json(&body)["files"][0];
            assert_eq!((file["here"].as_bool(), file["computer"].as_str()), (Some(false), Some("pi")));
            let (head, _) = send(&home, "GET", &format!("/files/{}", a.id), "", b"").await;
            assert_eq!(code(&head), "404");
            let (head, _) = send(&home, "GET", "/files/999", "", b"").await;
            assert_eq!(code(&head), "404");
        });
    }

    #[test]
    fn other_responses_keep_the_board_policy() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let home = Home::open(tmp.path().to_path_buf()).unwrap();
            let (head, _) = send(&home, "GET", "/api/ping", "", b"").await;
            assert!(head.to_ascii_lowercase().contains("content-security-policy: default-src 'none'"), "{head}");
        });
    }

    #[test]
    fn names_decode_and_download_safely() {
        assert_eq!(decode_uri("a%20b%C3%A9.pdf").as_deref(), Some("a bé.pdf"));
        assert_eq!(decode_uri("plain.txt").as_deref(), Some("plain.txt"));
        assert_eq!(decode_uri("bad%2"), None);
        assert_eq!(decode_uri("bad%zz"), None);
        assert_eq!(decode_uri("%FF.txt"), None);
        assert_eq!(
            disposition("a\\b%;c.txt"),
            "attachment; filename=\"a_b_;c.txt\"; filename*=UTF-8''a%5Cb%25%3Bc.txt"
        );
    }
}
