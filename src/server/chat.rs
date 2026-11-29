//! The chat API: conversations and their messages (see [`crate::chat`]), with answers streamed as
//! Server-Sent Events.

use super::{ApiError, ApiResult, Project, blocking};
use crate::chat::{Change, ChatEvent, Next, Turn};
use axum::extract::{Extension, Path as UrlPath, Query};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;

pub(super) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/chats", get(list).post(create))
        .route("/api/chats/{id}", get(show).post(update).delete(remove))
        .route("/api/chats/{id}/messages", post(send))
        .route("/api/chats/{id}/stream", get(stream_answer))
        .route("/api/chats/{id}/stop", post(stop))
        .route("/api/chats/{id}/regenerate", post(regenerate))
        .route("/api/chats/{id}/fork", post(fork))
        .route("/api/files", get(files))
}

#[derive(Deserialize)]
struct FilesQuery {
    #[serde(default)]
    q: String,
}

/// Files of the project to attach to a message.
async fn files(Extension(st): Extension<Arc<Project>>, Query(q): Query<FilesQuery>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let (files, truncated) = e.chat_files(&q.q)?;
        Ok(Json(json!({ "files": files, "truncated": truncated })))
    })
    .await
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    archived: bool,
}

async fn list(Extension(st): Extension<Arc<Project>>, Query(q): Query<ListQuery>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let list: Vec<Value> = e.store.conversations(q.archived)?.iter().map(|c| e.chat_json(c)).collect();
        Ok(Json(json!(list)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewChat {
    title: Option<String>,
    model: Option<String>,
    #[serde(default)]
    allow_edits: bool,
}

async fn create(Extension(st): Extension<Arc<Project>>, Json(body): Json<NewChat>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let c = e.chat_create(body.title.as_deref(), body.model.as_deref(), body.allow_edits)?;
        Ok(Json(e.chat_json(&c)))
    })
    .await
}

async fn show(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let c = e.store.conversation(&id)?;
        // The conversation first: an answer that ends meanwhile shows as running, never half done.
        let conversation = e.chat_json(&c);
        Ok(Json(json!({ "conversation": conversation, "messages": e.store.messages(&id)? })))
    })
    .await
}

async fn update(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Change>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let c = e.chat_update(&id, body)?;
        Ok(Json(e.chat_json(&c)))
    })
    .await
}

async fn remove(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        e.chat_delete(&id)?;
        Ok(Json(json!({ "deleted": id })))
    })
    .await
}

#[derive(Deserialize)]
struct NewMessage {
    content: String,
}

/// What runs after an answer: its tools may have queued tasks.
fn wake(st: &Project) -> impl FnOnce() + Send + 'static {
    let wake = st.wake.clone();
    move || {
        let _ = wake.send(());
    }
}

async fn send(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<NewMessage>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let finished = wake(&st);
    blocking(move || {
        let (user, answer) = e.chat_send(&id, &body.content, finished)?;
        Ok(Json(json!({ "message": user, "answer": answer })))
    })
    .await
}

// `Json` bodies, even unused, keep other sites from sending these requests without a preflight.
async fn stop(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>, Json(_): Json<Value>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(json!({ "stopping": e.chat_stop(&id)? })))).await
}

#[derive(Deserialize)]
struct Regenerate {
    /// What the message to answer again says from now on.
    content: Option<String>,
}

async fn regenerate(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Regenerate>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let finished = wake(&st);
    blocking(move || Ok(Json(json!({ "answer": e.chat_regenerate(&id, body.content.as_deref(), finished)? })))).await
}

#[derive(Deserialize)]
struct Fork {
    message_id: i64,
}

async fn fork(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<Fork>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let c = e.chat_fork(&id, body.message_id)?;
        Ok(Json(e.chat_json(&c)))
    })
    .await
}

/// The events of the answer being written, from its start, ending when it does. Without one, the
/// end of the latest answer.
async fn stream_answer(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
) -> std::result::Result<Response, ApiError> {
    let e = Arc::clone(&st.engine);
    let (turn, last) = blocking(move || {
        e.store.conversation(&id)?;
        // Looked up first: an answer that ends in between is then found among the messages.
        let turn = e.chats.answering(&id);
        let last = match turn {
            Some(_) => None,
            None => e.store.messages(&id)?.into_iter().rfind(|m| m.role == "assistant"),
        };
        Ok((turn, last))
    })
    .await?;
    let stream: std::pin::Pin<Box<dyn Stream<Item = std::result::Result<Event, Infallible>> + Send>> = match turn {
        Some(turn) => Box::pin(follow(turn)),
        None => Box::pin(stream::iter(last.map(|m| Ok(sse(&ChatEvent::end_of(m)))))),
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()).into_response())
}

fn sse(event: &ChatEvent) -> Event {
    let data = serde_json::to_string(event).unwrap_or_default();
    Event::default().event(event.name()).data(data)
}

fn follow(turn: Arc<Turn>) -> impl Stream<Item = std::result::Result<Event, Infallible>> {
    let changed = turn.watch();
    stream::unfold((turn, changed, 0), |(turn, mut changed, at)| async move {
        loop {
            match turn.next(at) {
                Next::Event(event) => return Some((Ok(sse(&event)), (turn, changed, at + 1))),
                Next::Closed => return None,
                Next::Pending => changed.changed().await.ok()?,
            }
        }
    })
}
