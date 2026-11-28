//! Long-running server: scheduler + HTTP API + embedded dashboard.

use crate::engine::{self, Engine, SHUTDOWN};
use crate::procs;
use anyhow::{Context, Result, bail};
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::Duration;

const DASHBOARD: &str = include_str!("../assets/dashboard.html");

#[derive(Clone)]
struct AppState {
    engine: Arc<Engine>,
    token: Option<String>,
    wake: mpsc::Sender<()>,
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

type ApiResult = std::result::Result<Json<Value>, ApiError>;

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(ApiError::from)
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    let name = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.rsplit_once(':').map(|(n, _)| n).unwrap_or(h)
    };
    matches!(name, "localhost" | "127.0.0.1" | "::1") || name.ends_with(".localhost")
}

async fn auth(State(st): State<AppState>, headers: HeaderMap, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path.starts_with("/api/") && path != "/api/health" {
        match &st.token {
            Some(token) => {
                let given = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("Bearer "))
                    .or_else(|| headers.get("x-forgetrain-token").and_then(|v| v.to_str().ok()));
                if given != Some(token.as_str()) {
                    return ApiError(StatusCode::UNAUTHORIZED, "missing or invalid API token".into()).into_response();
                }
            }
            None => {
                // Without a token only loopback Host headers are accepted (DNS-rebinding protection).
                let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
                if !is_loopback_host(host) {
                    return ApiError(StatusCode::FORBIDDEN, "non-local Host; configure server.token".into())
                        .into_response();
                }
            }
        }
    }
    let api = path.starts_with("/api/");
    let mut resp = next.run(req).await;
    if api {
        // Live data: never let a browser or proxy serve a stale copy to the dashboard's polling.
        resp.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    }
    resp
}

async fn dashboard() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(DASHBOARD))
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
}

async fn status(State(st): State<AppState>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(status_json(&e)?))).await
}

pub fn status_json(e: &Engine) -> Result<Value> {
    let reports = e.store.outbox_counts(crate::engine::REPORT_ATTEMPTS)?;
    let counts: serde_json::Map<String, Value> = e.store.counts()?.into_iter().map(|(k, v)| (k, json!(v))).collect();
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "repo": e.root.to_string_lossy(),
        "target_branch": e.cfg.project.target_branch,
        "provider": e.cfg.agent.provider,
        "max_parallel": e.cfg.project.max_parallel,
        "auto_train": e.cfg.integration.auto_train,
        "base": e.cfg.project.base_ref(),
        "permissions": e.cfg.agent.permissions,
        "task_checks": e.cfg.validation.task_checks(),
        "train_checks": e.cfg.validation.train_checks(),
        "isolation": e.cfg.integration.isolation,
        "chain": e.cfg.integration.chain,
        "connectors": e.cfg.connectors.iter().map(|c| json!({ "name": c.name, "import": c.import })).collect::<Vec<_>>(),
        "reports": { "pending": reports.0, "failed": reports.1 },
        "spend": { "last_24h": e.store.spend(Some(24))?, "total": e.store.spend(None)?, "daily_budget": e.cfg.agent.daily_budget_usd },
        "budget_paused": e.daily_budget_reached()?,
        "counts": counts,
        "active": e.active_tasks(),
        "train_running": e.train_running(),
        "shutting_down": engine::shutting_down(),
    }))
}

#[derive(Deserialize)]
struct ListQuery {
    status: Option<String>,
}

async fn list_tasks(State(st): State<AppState>, Query(q): Query<ListQuery>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(json!(e.store.tasks(q.status.as_deref())?)))).await
}

#[derive(Deserialize)]
struct NewTask {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    ready: bool,
    model: Option<String>,
    max_budget_usd: Option<f64>,
    #[serde(default)]
    labels: Vec<String>,
}

async fn add_task(State(st): State<AppState>, Json(body): Json<NewTask>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let t = blocking(move || {
        let t = e.store.add_task(&body.title, &body.description, body.ready)?;
        if body.model.is_some() || body.max_budget_usd.is_some() || !body.labels.is_empty() {
            let labels = (!body.labels.is_empty()).then_some(body.labels.as_slice());
            return e.store.set_options(&t.id, body.model.as_deref(), body.max_budget_usd, labels);
        }
        Ok(t)
    })
    .await?;
    let _ = st.wake.send(());
    Ok(Json(json!(t)))
}

async fn show_task(State(st): State<AppState>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let t = e.store.task(&id)?;
        let events = e.store.events(Some(&t.id), 200)?;
        Ok(Json(json!({ "task": t, "events": events })))
    })
    .await
}

async fn task_log(State(st): State<AppState>, UrlPath(id): UrlPath<String>) -> std::result::Result<Response, ApiError> {
    let e = Arc::clone(&st.engine);
    let text = blocking(move || {
        let name = if id.starts_with("train-") { id } else { e.store.task(&id)?.id };
        Ok(procs::tail(&e.log_path(&name), 256 * 1024))
    })
    .await?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

pub fn task_action(e: &Engine, id: &str, action: &str, reason: Option<&str>) -> Result<crate::store::Task> {
    match action {
        "ready" => e.store.transition(id, "ready", None),
        "backlog" => e.store.transition(id, "backlog", None),
        "retry" => e.retry(id, false),
        "retry-fresh" => e.retry(id, true),
        "cancel" => e.store.request_cancel(id),
        "resolve" => e.resolve(id, reason),
        other => bail!("unknown action '{other}' (ready, backlog, retry, retry-fresh, cancel, resolve)"),
    }
}

async fn act(State(st): State<AppState>, UrlPath((id, action)): UrlPath<(String, String)>, body: String) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let reason = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("reason").and_then(Value::as_str).map(str::to_string));
    let t = blocking(move || task_action(&e, &id, &action, reason.as_deref())).await?;
    let _ = st.wake.send(());
    Ok(Json(json!(t)))
}

async fn list_trains(State(st): State<AppState>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(json!(e.store.trains(50)?)))).await
}

#[derive(Deserialize, Default)]
struct TrainReq {
    batch: Option<usize>,
}

async fn start_train(State(st): State<AppState>, body: Option<Json<TrainReq>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    if e.train_running() {
        return Err(ApiError(StatusCode::CONFLICT, "an integration train is already running".into()));
    }
    let completed = {
        let e = Arc::clone(&e);
        blocking(move || e.store.count("completed")).await?
    };
    if completed == 0 {
        return Err(ApiError(StatusCode::CONFLICT, "no completed tasks to integrate".into()));
    }
    let batch = body.and_then(|b| b.0.batch);
    std::thread::spawn(move || {
        if let Err(err) = e.train(batch, false) {
            eprintln!("[forgetrain] train: {err:#}");
        }
    });
    Ok(Json(json!({ "started": true })))
}

#[derive(Deserialize)]
struct EventsQuery {
    limit: Option<usize>,
}

async fn drop_train(State(st): State<AppState>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let dropped = blocking(move || e.drop_train(&id)).await?;
    let _ = st.wake.send(());
    Ok(Json(json!({ "dropped": dropped })))
}

async fn import(State(st): State<AppState>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let results = blocking(move || {
        let r = e.import_tickets(None)?;
        let _ = e.flush_reports();
        Ok(r)
    })
    .await?;
    let _ = st.wake.send(());
    let out: serde_json::Map<String, Value> = results
        .into_iter()
        .map(|(name, r)| {
            (
                name,
                match r {
                    Ok(n) => json!({ "imported": n }),
                    Err(e) => json!({ "error": format!("{e:#}") }),
                },
            )
        })
        .collect();
    Ok(Json(Value::Object(out)))
}

async fn sync(State(st): State<AppState>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    if e.train_running() {
        return Err(ApiError(StatusCode::CONFLICT, "an integration train is running".into()));
    }
    let n = blocking(move || e.sync_landed(true)).await?;
    Ok(Json(json!({ "merged": n })))
}

async fn events(State(st): State<AppState>, Query(q): Query<EventsQuery>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(json!(e.store.events(None, q.limit.unwrap_or(100).min(1000))?)))).await
}

async fn shutdown(State(st): State<AppState>) -> ApiResult {
    SHUTDOWN.store(true, Ordering::SeqCst);
    let _ = st.wake.send(());
    Ok(Json(json!({ "stopping": true })))
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/api/health", get(health))
        .route("/api/status", get(status))
        .route("/api/tasks", get(list_tasks).post(add_task))
        .route("/api/tasks/{id}", get(show_task))
        .route("/api/tasks/{id}/log", get(task_log))
        .route("/api/tasks/{id}/{action}", post(act))
        .route("/api/trains", get(list_trains).post(start_train))
        .route(
            "/api/trains/{id}/log",
            get(|st, UrlPath(id): UrlPath<String>| task_log(st, UrlPath(format!("train-{id}")))),
        )
        .route("/api/trains/{id}/drop", post(drop_train))
        .route("/api/sync", post(sync))
        .route("/api/import", post(import))
        .route("/api/events", get(events))
        .route("/api/shutdown", post(shutdown))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

pub fn server_file(root: &Path) -> PathBuf {
    engine::state_dir(root).join("server.json")
}

pub struct ServeOptions {
    pub bind: Option<String>,
    pub scheduler: bool,
}

pub fn serve(engine: Engine, opts: ServeOptions) -> Result<()> {
    let bind = opts.bind.unwrap_or_else(|| engine.cfg.server.bind.clone());
    let addr: SocketAddr = bind
        .to_socket_addrs()
        .with_context(|| format!("invalid bind address '{bind}'"))?
        .next()
        .with_context(|| format!("cannot resolve '{bind}'"))?;
    let token = engine.cfg.token();
    if !addr.ip().is_loopback() && token.is_none() {
        bail!(
            "refusing to listen on non-loopback address {addr} without an API token (set server.token or FORGETRAIN_TOKEN)"
        );
    }
    let lock = if opts.scheduler { Some(engine.lock_runner()?) } else { None };
    if let Some(l) = &lock {
        let n = engine.recover(l)?;
        if n > 0 {
            println!("Recovered {n} interrupted task(s).");
        }
    }
    let engine = Arc::new(engine);
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(addr))
        .with_context(|| format!("cannot listen on {addr} (port in use? change server.bind or pass --bind)"))?;
    let local = listener.local_addr()?;
    let url = format!(
        "http://{}",
        if local.ip().is_unspecified() { format!("127.0.0.1:{}", local.port()) } else { local.to_string() }
    );

    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let sched = if opts.scheduler {
        let e = Arc::clone(&engine);
        let poll = Duration::from_secs(e.cfg.server.poll_seconds.max(1));
        let auto = e.cfg.integration.auto_train;
        Some(std::thread::spawn(move || {
            while !engine::shutting_down() {
                if let Err(err) = e.tick(auto) {
                    eprintln!("[forgetrain] scheduler: {err:#}");
                }
                let _ = wake_rx.recv_timeout(poll);
            }
        }))
    } else {
        None
    };

    std::fs::write(
        server_file(&engine.root),
        serde_json::to_string_pretty(&json!({
            "url": url, "pid": std::process::id(), "token_required": token.is_some(),
            "version": env!("CARGO_PKG_VERSION"), "scheduler": opts.scheduler
        }))?,
    )?;
    println!("ForgeTrain {} serving {} ", env!("CARGO_PKG_VERSION"), engine.root.display());
    println!("Dashboard: {url}/");
    if token.is_some() {
        println!("API token required (Authorization: Bearer <token>).");
    }
    println!(
        "Scheduler: {} (max_parallel = {}, auto_train = {}). Press Ctrl+C to stop.",
        if opts.scheduler { "on" } else { "off" },
        engine.cfg.project.max_parallel,
        engine.cfg.integration.auto_train
    );

    let state = AppState { engine: Arc::clone(&engine), token, wake: wake_tx.clone() };
    let app = router(state);
    let idle_engine = Arc::clone(&engine);
    let wake = wake_tx.clone();
    let result = rt.block_on(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !engine::shutting_down() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                let _ = wake.send(());
                println!("Stopping: waiting for running agents to be stopped and requeued...");
                // Keep serving (dashboard shows "stopping") until agents are stopped.
                let _ = tokio::task::spawn_blocking(move || idle_engine.wait_idle(Duration::from_secs(60))).await;
            })
            .await
    });
    SHUTDOWN.store(true, Ordering::SeqCst);
    let _ = wake_tx.send(());
    engine.wait_idle(Duration::from_secs(60));
    if let Some(h) = sched {
        let _ = h.join();
    }
    let _ = std::fs::remove_file(server_file(&engine.root));
    drop(lock);
    result?;
    println!("ForgeTrain server stopped.");
    Ok(())
}

/// Minimal HTTP/1.1 client for talking to a local server (no extra dependencies).
pub fn local_request(
    url: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> Result<(u16, String)> {
    use std::io::{Read, Write};
    let hostport = url.trim_start_matches("http://").trim_end_matches('/');
    let addr = hostport.to_socket_addrs()?.next().context("bad server address")?;
    let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let body = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes())?;
    let mut resp = String::new();
    s.read_to_string(&mut resp)?;
    let code = resp.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = resp.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    Ok((code, body))
}

/// Information about a server running for `root`, if it answers.
pub fn running_server(root: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(server_file(root)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let url = v["url"].as_str()?;
    match local_request(url, "GET", "/api/health", None, None) {
        Ok((200, _)) => Some(v),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::is_loopback_host;

    #[test]
    fn loopback_hosts() {
        assert!(is_loopback_host("127.0.0.1:7878"));
        assert!(is_loopback_host("localhost:7878"));
        assert!(is_loopback_host("[::1]:7878"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("evil.example.com:7878"));
        assert!(!is_loopback_host("192.168.1.5:7878"));
        assert!(!is_loopback_host(""));
    }
}
