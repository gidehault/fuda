//! The board's columns over HTTP, for the Columns section of Settings; `/api/board` lists them.
//! A module of `web`, so it uses its replies; the fork keeps it apart to stay easy to rebase on Kanzo.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{patch, post};
use serde::Deserialize;
use serde_json::json;

use super::{Shared, fail, guest, with_store};
use crate::home::Home;
use crate::store::ColumnPatch;

pub(super) fn routes() -> Router<Arc<Home>> {
    Router::new()
        .route("/api/columns", post(add))
        .route("/api/columns/{key}", patch(update).delete(remove))
        .route_layer(middleware::from_fn(no_guests))
}

/// Like webhooks: the board's columns are set up on the computer with the board, never by
/// another one on the network, nor by one that joined this board.
async fn no_guests(req: Request, next: Next) -> Response {
    if guest(&req).is_some() {
        return fail(StatusCode::FORBIDDEN, "columns are set up on the computer with the board").into_response();
    }
    next.run(req).await
}

#[derive(Deserialize)]
struct Body {
    label: Option<String>,
    color: Option<String>,
    wip: Option<i64>,
    after: Option<String>,
}

impl From<Body> for ColumnPatch {
    fn from(b: Body) -> Self {
        ColumnPatch { label: b.label, color: b.color, wip: b.wip, after: b.after }
    }
}

async fn add(State(home): Shared, Json(b): Json<Body>) -> Response {
    with_store(home, |_, s| s.add_column(b.into())).await
}

async fn update(State(home): Shared, Path(key): Path<String>, Json(b): Json<Body>) -> Response {
    with_store(home, move |_, s| s.update_column(&key, b.into())).await
}

#[derive(Deserialize)]
struct To {
    to: Option<String>,
}

async fn remove(State(home): Shared, Path(key): Path<String>, Query(q): Query<To>) -> Response {
    with_store(home, move |_, s| s.delete_column(&key, q.to.as_deref()).map(|moved| json!({ "moved": moved }))).await
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use axum::Extension;
    use axum::extract::ConnectInfo;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::super::{Guard, router};
    use super::*;
    use crate::push::Push;
    use crate::share::Net;

    /// The status and JSON body of the board's answer to `method path` with `body`, from `from`.
    async fn send(home: &Home, from: Option<IpAddr>, method: &str, path: &str, body: &str) -> (String, Value) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let guard = Arc::new(Guard::new(port, Ipv4Addr::LOCALHOST.into(), Net::Sharing, Vec::new()));
        let mut app = router(home.clone(), guard, CancellationToken::new(), Arc::new(Push::load(home)));
        if let Some(ip) = from {
            app = app.layer(Extension(ConnectInfo(SocketAddr::new(ip, 1))));
        }
        tokio::spawn(async move { axum::serve(listener, app).await });
        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        conn.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        conn.read_to_string(&mut reply).await.unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        (head.split(' ').nth(1).unwrap().to_string(), serde_json::from_str(body).unwrap_or(Value::Null))
    }

    fn run(test: impl AsyncFnOnce(&Home)) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let home = Home::open(tmp.path().to_path_buf()).unwrap();
            home.store().unwrap().migrate().unwrap();
            test(&home).await;
        });
    }

    #[test]
    fn columns_are_added_changed_and_deleted_and_the_board_lists_them() {
        run(async |home| {
            let s = home.store().unwrap();
            let api = s.create_project("api", "", None).unwrap();
            let web = s.create_project("web", "", None).unwrap();
            s.create_task(web.id, "elsewhere", "").unwrap();

            let (code, qa) =
                send(home, None, "POST", "/api/columns", r##"{"label":"QA","after":"review","wip":2}"##).await;
            assert_eq!(code, "200", "{qa}");
            assert_eq!(qa, json!({ "key": "qa", "label": "QA", "color": null, "wip": 2, "custom": true, "count": 0 }));
            let t = s.create_task(api.id, "check", "").unwrap();
            let (code, _) = send(home, None, "POST", &format!("/api/tasks/{}/move", t.id), r#"{"status":"qa"}"#).await;
            assert_eq!(code, "200");

            let (code, board) = send(home, None, "GET", "/api/board?project=api", "").await;
            assert_eq!(code, "200");
            assert_eq!(board["statuses"], json!(["todo", "doing", "review", "qa", "done"]));
            let columns = board["columns"].as_array().unwrap();
            assert_eq!(
                columns[0],
                json!({ "key": "todo", "label": null, "color": null, "wip": null, "custom": false, "count": 1 }),
                "every project"
            );
            assert_eq!(columns[3]["count"], 1);

            let patch = r##"{"label":"En cours","color":"#3b82f6","wip":3}"##;
            let (code, doing) = send(home, None, "PATCH", "/api/columns/doing", patch).await;
            assert_eq!(code, "200", "{doing}");
            assert_eq!(
                (doing["label"].as_str(), doing["wip"].as_i64(), doing["custom"].as_bool()),
                (Some("En cours"), Some(3), Some(false))
            );
            let (code, _) = send(home, None, "PATCH", "/api/columns/qa", r#"{"after":"todo"}"#).await;
            assert_eq!(code, "200");
            let (_, board) = send(home, None, "GET", "/api/board", "").await;
            assert_eq!(board["statuses"], json!(["todo", "qa", "doing", "review", "done"]));

            let (code, err) = send(home, None, "DELETE", "/api/columns/qa", "").await;
            assert_eq!(
                (code.as_str(), err["error"].as_str()),
                ("400", Some("qa holds 1 task; choose a column to move them to"))
            );
            let (code, moved) = send(home, None, "DELETE", "/api/columns/qa?to=review", "").await;
            assert_eq!((code.as_str(), moved), ("200", json!({ "moved": 1 })));
            assert_eq!(s.get_task(t.id).unwrap().status, "review");
            let (code, _) = send(home, None, "DELETE", "/api/columns/qa", "").await;
            assert_eq!(code, "404");
        });
    }

    #[test]
    fn a_bad_column_change_is_refused_with_the_reason() {
        run(async |home| {
            for (method, path, body) in [
                ("POST", "/api/columns", r#"{}"#),
                ("POST", "/api/columns", r#"{"label":"Todo"}"#),
                ("POST", "/api/columns", r#"{"label":"QA","after":"done"}"#),
                ("POST", "/api/columns", r#"{"label":"QA","color":"red"}"#),
                ("PATCH", "/api/columns/review", r#"{"after":"todo"}"#),
                ("DELETE", "/api/columns/done?to=todo", ""),
            ] {
                let (code, reply) = send(home, None, method, path, body).await;
                assert_eq!(code, "400", "{method} {path} {body}: {reply}");
                assert!(reply["error"].as_str().is_some_and(|e| !e.is_empty()), "{reply}");
            }
            let (code, _) = send(home, None, "PATCH", "/api/columns/nope", r#"{"label":"x"}"#).await;
            assert_eq!(code, "404");
            assert_eq!(home.store().unwrap().columns().unwrap().len(), 4);
        });
    }

    #[test]
    fn only_this_computer_sets_up_columns() {
        run(async |home| {
            let guest = Some(IpAddr::from([192, 168, 1, 9]));
            for (method, path) in
                [("POST", "/api/columns"), ("PATCH", "/api/columns/doing"), ("DELETE", "/api/columns/qa?to=todo")]
            {
                let (code, _) = send(home, guest, method, path, r#"{"label":"QA"}"#).await;
                assert_eq!(code, "403", "{method} {path}");
            }
            let s = home.store().unwrap();
            assert!(s.columns().unwrap().iter().all(|c| !c.custom && c.label.is_none()), "a guest changes nothing");
            let (code, board) = send(home, guest, "GET", "/api/board", "").await;
            assert_eq!((code.as_str(), board["columns"].as_array().map(Vec::len)), ("200", Some(4)), "but sees them");
            let (code, _) = send(home, None, "POST", "/api/columns", r#"{"label":"QA"}"#).await;
            assert_eq!(code, "200");
        });
    }
}
