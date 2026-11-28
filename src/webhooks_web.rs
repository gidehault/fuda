//! The board's webhooks over HTTP, for the Webhooks section of Settings. A module of `web`, so
//! it uses its replies; the fork keeps it apart to stay easy to rebase on Kanzo.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Shared, blocking, fail, guest, reply, with_store};
use crate::home::Home;
use crate::store::{self, Store, Webhook, WebhookPatch};

pub(super) fn routes() -> Router<Arc<Home>> {
    Router::new()
        .route("/api/webhooks", get(list).post(add))
        .route("/api/webhooks/sender", post(send_from_here))
        .route("/api/webhooks/{id}", patch(update).delete(remove))
        .route("/api/webhooks/{id}/test", post(test))
        .route_layer(middleware::from_fn(no_guests))
}

/// Like `/api/push`: a secret is set and the sender chosen on this computer, never by another
/// one on the network, nor by one that joined this board, whose page asks from its own address.
async fn no_guests(req: Request, next: Next) -> Response {
    if guest(&req).is_some() {
        return fail(StatusCode::FORBIDDEN, "webhooks are set up on the computer with the board").into_response();
    }
    next.run(req).await
}

#[derive(Serialize)]
struct Hooks {
    webhooks: Vec<Webhook>,
    sender: Option<String>,
    this_computer: String,
    kinds: [&'static str; 5],
}

fn hooks(s: &Store) -> store::Result<Hooks> {
    Ok(Hooks {
        webhooks: s.webhooks()?,
        sender: s.webhooks_sender()?,
        this_computer: crate::home::hostname(),
        kinds: store::EVENT_KINDS,
    })
}

async fn list(State(home): Shared) -> Response {
    with_store(home, |_, s| hooks(s)).await
}

/// A list, or the comma-separated text `WebhookPatch` takes.
#[derive(Deserialize)]
#[serde(untagged)]
enum Kinds {
    List(Vec<String>),
    Text(String),
}

#[derive(Deserialize)]
struct Body {
    url: Option<String>,
    secret: Option<String>,
    kinds: Option<Kinds>,
    project: Option<String>,
    status_to: Option<String>,
    enabled: Option<bool>,
}

impl From<Body> for WebhookPatch {
    fn from(b: Body) -> Self {
        let kinds = b.kinds.map(|k| match k {
            Kinds::List(list) => list.join(","),
            Kinds::Text(text) => text,
        });
        WebhookPatch {
            url: b.url,
            secret: b.secret,
            kinds,
            project: b.project,
            status_to: b.status_to,
            enabled: b.enabled,
        }
    }
}

async fn add(State(home): Shared, Json(b): Json<Body>) -> Response {
    with_store(home, |_, s| s.add_webhook(b.into(), &crate::home::hostname())).await
}

async fn update(State(home): Shared, Path(id): Path<i64>, Json(b): Json<Body>) -> Response {
    with_store(home, move |_, s| s.update_webhook(id, b.into())).await
}

async fn remove(State(home): Shared, Path(id): Path<i64>) -> Response {
    with_store(home, move |_, s| s.delete_webhook(id).map(|()| json!({}))).await
}

/// Makes this computer the one that sends the board's webhooks.
async fn send_from_here(State(home): Shared) -> Response {
    with_store(home, |_, s| {
        s.set_webhooks_sender(&crate::home::hostname())?;
        hooks(s)
    })
    .await
}

/// Sends a ping and says the receiver's HTTP status; a webhook that can't be reached is a 502.
async fn test(State(home): Shared, Path(id): Path<i64>) -> Response {
    let h = home.clone();
    match blocking(move || h.store().and_then(|s| s.webhook(id))).await {
        Ok(Ok(_)) => {}
        unknown => return reply(unknown),
    }
    match crate::webhooks::send_test(&home, id).await {
        Ok(status) => Json(json!({ "status": status })).into_response(),
        Err(e) => fail(StatusCode::BAD_GATEWAY, e).into_response(),
    }
}
