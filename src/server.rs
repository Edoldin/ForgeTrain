//! Long-running server: scheduler + HTTP API + embedded dashboard.

mod chat;

use crate::chat::ChatError;
use crate::config::{Config, ConnectorConfig, EVENTS, GithubImport};
use crate::connectors::{self, Connector};
use crate::engine::{self, Engine, RunnerLock, SHUTDOWN};
use crate::failure;
use crate::gitops;
use crate::helpers;
use crate::machines;
use crate::notify;
use crate::procs;
use crate::projects::{self, OutsideHome, Source};
use crate::remote;
use crate::store::TaskEdit;
use crate::sysmon;
use anyhow::{Context, Result, bail};
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};

const DASHBOARD: &str = include_str!("../assets/dashboard.html");
// What a phone needs to keep the dashboard on its home screen.
const MANIFEST: &[u8] = include_bytes!("../assets/manifest.webmanifest");
const ICON_SVG: &[u8] = include_bytes!("../assets/icon.svg");
const ICON_180: &[u8] = include_bytes!("../assets/icon-180.png");
const ICON_512: &[u8] = include_bytes!("../assets/icon-512.png");

/// API paths that concern the whole server rather than one project.
const HUB_PATHS: &[&str] = &["/api/health", "/api/projects", "/api/system", "/api/hub/shutdown", "/api/hub/restart"];

/// Set when the server should start again after stopping (after an update).
static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Exit code asking a supervisor (systemd unit with FORGETRAIN_SUPERVISED=1) to restart us.
const RESTART_EXIT_CODE: i32 = 75;

/// One repository served by this process: its engine, scheduler and runner lock.
pub struct Project {
    pub name: String,
    pub engine: Arc<Engine>,
    wake: mpsc::Sender<()>,
    sched: Mutex<Option<std::thread::JoinHandle<()>>>,
    lock: Mutex<Option<RunnerLock>>,
    worktrees_size: sysmon::DirSize,
}

/// The server: several projects behind one address, dashboard and API.
pub struct Hub {
    projects: RwLock<Vec<Arc<Project>>>,
    /// Provider CLIs being installed from the dashboard.
    installs: Mutex<std::collections::HashMap<String, std::process::Child>>,
    /// Agent account logins started from the dashboard.
    logins: crate::login::Logins,
    /// The last browser login to GitHub started from the dashboard.
    github_login: Mutex<Option<crate::github::DeviceLogin>>,
    updating: std::sync::atomic::AtomicBool,
    /// Held while a project is reloaded or detached, so those never overlap.
    changes: Mutex<()>,
    monitor: Mutex<sysmon::Monitor>,
    started: Instant,
    url: String,
    /// The address listened on.
    addr: SocketAddr,
    token: Option<String>,
    /// Where `token` comes from: "env", "config" or "stored".
    token_source: Option<&'static str>,
    /// `serve --bind`, which a restart keeps unless another address was saved meanwhile.
    cli_bind: Option<String>,
    /// A listen address was saved from the dashboard since this server started.
    bind_saved: std::sync::atomic::AtomicBool,
    /// How the last phone notifications went.
    notified: Mutex<notify::Last>,
    scheduler: bool,
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        let status = match (e.downcast_ref::<OutsideHome>(), e.downcast_ref::<ChatError>()) {
            (Some(_), _) => StatusCode::FORBIDDEN,
            (_, Some(ChatError::NotFound(_))) => StatusCode::NOT_FOUND,
            (_, Some(ChatError::Busy(_))) => StatusCode::CONFLICT,
            _ => StatusCode::BAD_REQUEST,
        };
        ApiError(status, format!("{e:#}"))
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

/// The helper a request comes from.
#[derive(Clone)]
struct FromHelper(String);

async fn auth(State(hub): State<Arc<Hub>>, headers: HeaderMap, mut req: Request, next: Next) -> Response {
    // Helpers have a token of their own, which opens nothing else.
    if req.uri().path().starts_with("/api/helper/") {
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        if hub.token.is_none() && !is_loopback_host(host) {
            return ApiError(StatusCode::FORBIDDEN, "non-local Host; configure server.token".into()).into_response();
        }
        if req.uri().path() != "/api/helper/join" {
            let given = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
            match given.and_then(|v| v.strip_prefix("Bearer ")).and_then(helpers::authenticate) {
                Some(id) => req.extensions_mut().insert(FromHelper(id)),
                None => return ApiError(StatusCode::UNAUTHORIZED, "unknown helper".into()).into_response(),
            };
        }
        return next.run(req).await;
    }
    let path = req.uri().path();
    if path.starts_with("/api/") && path != "/api/health" {
        match &hub.token {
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
    let hub_wide = HUB_PATHS.contains(&path)
        || path.starts_with("/api/projects/")
        || path.starts_with("/api/fs/")
        || path.starts_with("/api/accounts")
        || path.starts_with("/api/providers")
        || path.starts_with("/api/github")
        || path.starts_with("/api/remote")
        || path.starts_with("/api/notify")
        || path.starts_with("/api/helpers")
        || path == "/api/overview"
        || path.starts_with("/api/update");
    if api && !hub_wide {
        // Pick the project: ?project=NAME or the X-ForgeTrain-Project header; default: the first one.
        let wanted = req
            .uri()
            .query()
            .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("project=")))
            .map(|v| v.to_string())
            .or_else(|| headers.get("x-forgetrain-project").and_then(|v| v.to_str().ok()).map(str::to_string))
            .filter(|v| !v.is_empty());
        match hub.project(wanted.as_deref()) {
            Some(p) => {
                req.extensions_mut().insert(p);
            }
            None => {
                let msg = match wanted {
                    Some(w) => format!("unknown project '{w}'"),
                    None => "no project is attached to this server".into(),
                };
                return ApiError(StatusCode::NOT_FOUND, msg).into_response();
            }
        }
    }
    let get = req.method() == Method::GET;
    let known = req.headers().get(header::IF_NONE_MATCH).cloned();
    let mut resp = next.run(req).await;
    if api {
        if get && resp.status() == StatusCode::OK {
            resp = with_etag(resp, known).await;
        }
        // Live data: never let a browser or proxy serve a stale copy to the dashboard's polling.
        resp.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    }
    resp
}

/// Tag an answer with a hash of its body; a client that already has that body gets a 304 instead, so
/// the dashboard's polling downloads only what changed.
async fn with_etag(resp: Response, known: Option<header::HeaderValue>) -> Response {
    // A stream of events is sent as it happens.
    if resp.headers().get(header::CONTENT_TYPE).is_some_and(|t| t.as_bytes().starts_with(b"text/event-stream")) {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(e) => return ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let hash: String = Sha256::digest(&bytes).iter().take(16).map(|b| format!("{b:02x}")).collect();
    let Ok(tag) = header::HeaderValue::from_str(&format!("\"{hash}\"")) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let unchanged = known.as_ref() == Some(&tag);
    parts.headers.insert(header::ETAG, tag);
    if unchanged {
        parts.status = StatusCode::NOT_MODIFIED;
        parts.headers.remove(header::CONTENT_TYPE);
        parts.headers.remove(header::CONTENT_LENGTH);
        return Response::from_parts(parts, Body::empty());
    }
    Response::from_parts(parts, Body::from(bytes))
}

async fn asset(content_type: &'static str, bytes: &'static [u8]) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "max-age=86400")], bytes)
}

async fn dashboard() -> impl IntoResponse {
    // Frames only show artifact previews: they cannot navigate to another site.
    let headers = [(header::CACHE_CONTROL, "no-store"), (header::CONTENT_SECURITY_POLICY, "frame-src 'self'")];
    (headers, Html(DASHBOARD))
}

async fn health() -> Json<Value> {
    // `instance` tells a restarted server from the one before it.
    static INSTANCE: std::sync::LazyLock<String> = std::sync::LazyLock::new(crate::store::short_id);
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION"), "instance": *INSTANCE }))
}

async fn status(Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let name = st.name.clone();
    blocking(move || {
        let mut v = status_json(&e)?;
        v["project"] = json!(name);
        Ok(Json(v))
    })
    .await
}

pub fn status_json(e: &Engine) -> Result<Value> {
    let reports = e.store.outbox_counts(crate::engine::REPORT_ATTEMPTS)?;
    let counts: serde_json::Map<String, Value> = e.store.counts()?.into_iter().map(|(k, v)| (k, json!(v))).collect();
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "repo": e.root.to_string_lossy(),
        "target_branch": e.cfg.project.target_branch,
        "provider": e.cfg.agent.provider,
        "default_execution": e.cfg.agent.default_execution,
        "max_parallel": e.cfg.project.max_parallel,
        "auto_train": e.cfg.integration.auto_train,
        "base": e.cfg.project.base_ref(),
        "permissions": e.cfg.agent.permissions,
        "task_checks": e.cfg.validation.task_checks(),
        "train_checks": e.cfg.validation.train_checks(),
        "isolation": e.cfg.integration.isolation,
        "chain": e.cfg.integration.chain,
        "land": e.cfg.integration.land,
        "connectors": e.cfg.connectors.iter().map(|c| json!({ "name": c.name, "import": c.import })).collect::<Vec<_>>(),
        "reports": { "pending": reports.0, "failed": reports.1 },
        "spend": { "last_24h": e.store.spend(Some(24))?, "total": e.store.spend(None)?, "daily_budget": e.cfg.agent.daily_budget_usd },
        "budget_paused": e.daily_budget_reached()?,
        "paused": e.pauses()?,
        "validated": e.validated()?,
        "budget_banner": e.cfg.agent.budget_banner,
        "unlanded": e.unlanded_pause()?,
        "config_unapplied": e.config_unapplied(),
        "accounts_exhausted": e.accounts_exhausted(true),
        "counts": counts,
        "sandbox": { "mode": e.cfg.agent.sandbox, "problem": e.sandbox_problem() },
        "processes": e.cfg.agent.process,
        "rules_proposed": e.store.rules("proposed")?.len(),
        "active": e.active_tasks(),
        "running": e.running()?,
        "train_running": e.train_running(),
        "shutting_down": e.stopping(),
    }))
}

fn settings_json(cfg: &Config) -> Value {
    json!({ "values": cfg.settings(), "options": Config::setting_options(), "help": Config::setting_help(),
        "process_templates": crate::flow::templates(),
        "process_focuses": crate::flow::FOCUSES.iter().map(|f| json!({ "id": f.0, "label": f.1 })).collect::<Vec<_>>() })
}

async fn get_settings(Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let mut v = settings_json(&e.cfg);
        v["union_suggestions"] = json!(e.union_suggestions()?);
        let stats = e.store.model_stats()?;
        let advice = crate::automodel::suggestions(&e.cfg.agent, &stats);
        v["auto"] = json!({ "stats": stats, "suggestions": advice });
        Ok(Json(v))
    })
    .await
}

#[derive(Deserialize)]
struct SaveQuery {
    /// Reload the project even though that stops running work.
    #[serde(default)]
    confirm: bool,
}

/// Write the changed settings to ForgeTrain.toml and apply them to the running project.
async fn save_settings(
    State(hub): State<Arc<Hub>>,
    Extension(st): Extension<Arc<Project>>,
    Query(q): Query<SaveQuery>,
    Json(body): Json<Value>,
) -> ApiResult {
    tokio::task::spawn_blocking(move || hub.apply_settings(&st.name, &body, q.confirm).map(Json))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

/// The Connectors card: the GitHub issues connector (its defaults while there is none) and the others.
fn connectors_json(cfg: &Config) -> Value {
    let github = cfg.github_connector();
    let shown = github.cloned().unwrap_or_else(|| ConnectorConfig { import: false, ..Default::default() });
    let labels = shown.options.get("labels").and_then(|l| serde_json::to_value(l).ok()).unwrap_or_else(|| json!([]));
    let others: Vec<Value> = cfg
        .connectors
        .iter()
        .filter(|c| github.is_none_or(|g| g.name != c.name))
        .map(|c| {
            let kind = if c.builtin.is_empty() { "command".to_string() } else { format!("builtin {}", c.builtin) };
            json!({ "name": c.name, "kind": kind, "import": c.import })
        })
        .collect();
    json!({
        "github": {
            "name": github.map(|g| g.name.clone()),
            "import": shown.import,
            "labels": labels,
            "import_as": shown.import_as,
            "report": shown.report,
        },
        "events": EVENTS,
        "others": others,
    })
}

async fn get_connectors(Extension(st): Extension<Arc<Project>>) -> Json<Value> {
    Json(connectors_json(&st.engine.cfg))
}

/// Write the GitHub issues connector to ForgeTrain.toml and apply it to the running project.
async fn save_github_connector(
    State(hub): State<Arc<Hub>>,
    Extension(st): Extension<Arc<Project>>,
    Json(body): Json<GithubImport>,
) -> ApiResult {
    tokio::task::spawn_blocking(move || hub.apply_github_connector(&st.name, &body).map(Json))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

#[derive(Deserialize)]
struct TestQuery {
    /// A configured connector. Without it, the body holds GitHub settings to try before saving them.
    name: Option<String>,
}

/// Exercise a connector without side effects (as `forgetrain connector test`).
async fn test_connector(Extension(st): Extension<Arc<Project>>, Query(q): Query<TestQuery>, body: Bytes) -> ApiResult {
    let body: Option<GithubImport> = if body.is_empty() {
        None
    } else {
        let parsed = serde_json::from_slice(&body);
        Some(parsed.map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("invalid GitHub settings: {e}")))?)
    };
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let candidate;
        let connector = match (&q.name, body) {
            (Some(name), _) => e.cfg.connectors.iter().find(|c| &c.name == name),
            (None, Some(new)) => {
                let text = std::fs::read_to_string(Config::path(&e.root))?;
                candidate = Config::edit_github_import(&text, &new)?.1;
                candidate.github_connector()
            }
            (None, None) => e.cfg.github_connector(),
        };
        let connector = connector.context("no such connector")?;
        let checks = connectors::checks(&Connector::new(connector, &e.root));
        Ok(Json(json!({ "ok": checks.iter().all(|c| c.ok), "checks": checks })))
    })
    .await
}

#[derive(Deserialize)]
struct ListQuery {
    status: Option<String>,
}

async fn list_tasks(Extension(st): Extension<Arc<Project>>, Query(q): Query<ListQuery>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let tasks = e.store.tasks(q.status.as_deref())?;
        Ok(Json(Value::Array(e.describe_tasks(&tasks)?)))
    })
    .await
}

#[derive(Deserialize)]
struct BulkReq {
    action: String,
    ids: Vec<String>,
}

async fn bulk_tasks(Extension(st): Extension<Arc<Project>>, Json(body): Json<BulkReq>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let results = blocking(move || e.bulk(&body.action, &body.ids)).await?;
    let _ = st.wake.send(());
    Ok(Json(json!({ "results": results })))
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
    priority: Option<i64>,
    parent_id: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    execution: Option<String>,
    process: Option<String>,
    /// Hidden scenarios (see [`crate::scenarios`]).
    #[serde(default)]
    scenarios: Vec<String>,
}

async fn add_task(Extension(st): Extension<Arc<Project>>, Json(body): Json<NewTask>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let t = blocking(move || {
        // Checked first, so that a bad value creates nothing.
        let execution = body.execution.as_deref().map(crate::cloud::choice).transpose()?.flatten();
        let process = body.process.as_deref().unwrap_or_default();
        e.check_process(process)?;
        let scenarios = crate::scenarios::checked(&body.scenarios)?;
        // Its process and scenarios must be known when it starts, and its labels may choose the first.
        let hold = body.ready && (!process.is_empty() || !body.labels.is_empty() || !scenarios.is_empty());
        let mut t = e.store.create_task(
            &body.title,
            &body.description,
            body.ready && !hold,
            body.parent_id.as_deref(),
            &body.depends_on,
        )?;
        if let Some(x) = execution {
            t = crate::cli::set_execution(&e.store, &t.id, x)?;
        }
        if let Some(p) = body.priority {
            t = e.store.set_priority(&t.id, Some(p))?;
        }
        if body.model.is_some() || body.max_budget_usd.is_some() || !body.labels.is_empty() {
            let labels = (!body.labels.is_empty()).then_some(body.labels.as_slice());
            t = e.store.set_options(&t.id, body.model.as_deref(), body.max_budget_usd, labels)?;
        }
        if !process.is_empty() {
            t = e.store.edit(&t.id, &TaskEdit { process: Some(process), ..Default::default() })?;
        }
        if !scenarios.is_empty() {
            e.store.set_scenarios(&t.id, &scenarios)?;
        }
        if hold {
            t = e.store.transition(&t.id, "ready", None)?;
        }
        Ok(t)
    })
    .await?;
    let _ = st.wake.send(());
    Ok(Json(json!(t)))
}

async fn show_task(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let t = e.store.task(&id)?;
        let events = failure::labelled(&e.store.events(Some(&t.id), 200)?);
        let task = e.describe_tasks(std::slice::from_ref(&t))?.remove(0);
        Ok(Json(json!({ "task": task, "events": events })))
    })
    .await
}

/// What a running task's agent is doing, and the messages sent to it.
async fn task_messages(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(e.conversation(&id)?))).await
}

#[derive(Deserialize)]
struct LogQuery {
    /// Only what the log gained since this byte (see the `X-Log-Offset` header of the answer).
    offset: Option<u64>,
    /// The log of this step of the task's process, instead of the task's own.
    step: Option<String>,
}

/// How much of a log one answer carries at most.
const LOG_TAIL: u64 = 256 * 1024;

async fn task_log(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<LogQuery>,
) -> std::result::Result<Response, ApiError> {
    let e = Arc::clone(&st.engine);
    let chunk = blocking(move || {
        let name = if id.starts_with("train-") { id } else { e.store.task(&id)?.id };
        let name = match &q.step {
            None => name,
            Some(step) if step.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) => {
                let own = format!("step-{step}-{name}");
                // Plans have theirs under another name.
                if e.log_path(&own).exists() { own } else { format!("plan-{step}-{name}") }
            }
            Some(_) => bail!("no such step"),
        };
        let path = e.log_path(&name);
        Ok(match q.offset {
            Some(offset) => procs::read_from(&path, offset, LOG_TAIL),
            None => procs::Chunk { text: procs::tail(&path, LOG_TAIL), next: 0, reset: true },
        })
    })
    .await?;
    let mut resp = ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], chunk.text).into_response();
    if q.offset.is_some() {
        resp.headers_mut().insert("x-log-offset", chunk.next.into());
        resp.headers_mut().insert("x-log-reset", u16::from(chunk.reset).into());
    }
    Ok(resp)
}

#[derive(Deserialize)]
struct DiffQuery {
    /// Only the lines of this file (`old`: its path before, if it was renamed).
    path: Option<String>,
    old: Option<String>,
    /// How many of them at most.
    lines: Option<usize>,
}

/// What a task changed: its files, or the lines of one of them.
pub fn diff_json(e: &Engine, id: &str, path: Option<&str>, old: Option<&str>, lines: Option<usize>) -> Result<Value> {
    let t = e.store.task(id)?;
    let work = e.changes(&t)?;
    if let Some(path) = path {
        let work = work.with_context(|| format!("task {} has no changes", t.id))?;
        return Ok(json!(work.range.file(path, old, lines)?));
    }
    let files = work.as_ref().map(|w| w.range.files()).transpose()?.unwrap_or_default();
    let mut v = json!(files);
    v["task"] = json!(t.id);
    v["title"] = json!(t.title);
    v["status"] = json!(t.status);
    v["from"] = json!(work.as_ref().map(|w| &w.range.from));
    v["head"] = json!(work.as_ref().map(|w| &w.head));
    // The files as they are now, committed or not.
    v["live"] = json!(work.as_ref().is_some_and(|w| w.range.to.is_none()));
    v["correction"] = json!(e.correction(&t)?);
    Ok(v)
}

async fn task_diff(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<DiffQuery>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(diff_json(&e, &id, q.path.as_deref(), q.old.as_deref(), q.lines)?))).await
}

/// Apply a user's action to a task. `args` holds what some actions take: `reason` (resolve), `title`,
/// `description`, `priority`, `model`, `max_budget_usd`, `labels`, `parent_id`, `depends_on` and
/// `complexity` (edit),
/// `max_budget_usd` (budget). Also returns what a retry chose to do.
pub fn task_action(e: &Engine, id: &str, action: &str, args: &Value) -> Result<(crate::store::Task, Option<String>)> {
    let text = |key: &str| match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(anyhow::anyhow!("{key} must be a string")),
    };
    if matches!(action, "retry" | "retry-smart" | "retry-keep-branch" | "retry-fresh") {
        return e.retry_as(id, action).map(|r| (r.task, Some(r.chosen)));
    }
    if action == "retry-dependency" {
        return e.retry_dependency(id).map(|r| (r.task, Some(r.chosen)));
    }
    let task = match action {
        "edit" => {
            let list = |key: &str| match args.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
                    .map(Some)
                    .map_err(|_| anyhow::anyhow!("{key} must be a list of strings")),
            };
            // For the priority and the parent, null clears the value.
            let priority = match args.get("priority") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => match v.as_i64().filter(|p| *p >= 0) {
                    Some(p) => Some(Some(p)),
                    None => bail!("priority must be a whole number from 0 (the most urgent), or null to clear it"),
                },
            };
            let max_budget_usd = match args.get("max_budget_usd") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_f64() {
                    Some(b) => Some(b),
                    None => bail!("max_budget_usd must be a number of US dollars (0 clears it)"),
                },
            };
            let process = text("process")?;
            process.map_or(Ok(()), |p| e.check_process(p))?;
            let change = TaskEdit {
                process,
                title: text("title")?,
                description: text("description")?,
                priority,
                model: text("model")?,
                max_budget_usd,
                labels: list("labels")?,
                parent: match args.get("parent_id") {
                    Some(Value::Null) => Some(None),
                    _ => text("parent_id")?.map(Some),
                },
                depends_on: list("depends_on")?,
                complexity: text("complexity")?,
            };
            if change == TaskEdit::default() {
                bail!(
                    "nothing to change; pass title, description, priority, model, max_budget_usd, labels, \
                     parent_id, depends_on, process and/or complexity"
                );
            }
            e.store.edit(id, &change)
        }
        "ready" => e.store.transition(id, "ready", None),
        "backlog" => e.store.transition(id, "backlog", None),
        "budget" => {
            let usd = args.get("max_budget_usd").and_then(Value::as_f64).filter(|b| b.is_finite() && *b >= 0.0);
            let Some(usd) = usd else { bail!("pass max_budget_usd: a positive amount in USD, or 0 to clear it") };
            e.store.set_options(id, None, Some(usd), None)
        }
        "reintegrate" => e.reintegrate(id),
        "cancel" => e.store.request_cancel(id),
        "answer" => match text("answer")? {
            Some(answer) => {
                // What the user was shown, so that an answer never goes to a later question.
                if let Some(shown) = text("question")?
                    && e.store.task(id)?.recovery.open_question().is_some_and(|q| q.question != shown)
                {
                    bail!(
                        "the agent has asked something else meanwhile: close this and open the task's question again"
                    );
                }
                e.store.answer(id, answer)
            }
            None => bail!("pass answer: what to tell the agent"),
        },
        "message" => match text("message")? {
            Some(message) => e.store.tell_agent(id, message),
            None => bail!("pass message: what to tell the agent"),
        },
        "approve" | "send-back" => {
            if let Some(shown) = text("question")?
                && e.store.task(id)?.recovery.open_question().is_some_and(|q| q.question != shown)
            {
                bail!("there is something else to approve by now: close this and open the task again");
            }
            let changes = text("changes")?.unwrap_or_default();
            e.decide(id, (action == "send-back").then_some(changes))
        }
        "fix" => match text("changes")? {
            Some(changes) => e.request_changes(id, changes, text("head")?),
            None => bail!("pass changes: what to change in the work"),
        },
        // The server runs it in the background instead (see `refine_task`).
        "refine" => e.refine(id),
        "refine-accept" => {
            let replace = args.get("replace").and_then(Value::as_bool).unwrap_or(false);
            e.store.accept_proposal(id, text("title")?, text("description")?, replace)
        }
        "refine-discard" => e.store.discard_proposal(id),
        "resolve" => e.resolve(id, args.get("reason").and_then(Value::as_str)),
        "execution-local" | "execution-cloud" | "execution-auto" => {
            crate::cli::set_execution(&e.store, id, action.trim_start_matches("execution-"))
        }
        other => bail!(
            "unknown action '{other}' (ready, backlog, retry, retry-keep-branch, retry-fresh, retry-dependency, \
             answer, message, approve, send-back, fix, refine, refine-accept, refine-discard, reintegrate, cancel, resolve, edit, budget, execution-local, execution-cloud, execution-auto)"
        ),
    };
    Ok((task?, None))
}

/// Start splitting a task in the background; the outcome shows in its history and log.
async fn split_task(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>, body: String) -> ApiResult {
    let ready = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["ready"].as_bool()).unwrap_or(false);
    let e = Arc::clone(&st.engine);
    let job = blocking(move || e.split_begin(&id)).await?;
    let task = json!(job.task);
    let wake = st.wake.clone();
    st.engine.spawn_split(job, ready, move || {
        let _ = wake.send(());
    });
    Ok(Json(task))
}

/// Start improving a task's text in the background; the proposal is kept with the task.
async fn refine_task(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let job = blocking(move || e.refine_begin(&id)).await?;
    let task = json!(job.task);
    let wake = st.wake.clone();
    st.engine.spawn_refine(job, move || {
        let _ = wake.send(());
    });
    Ok(Json(task))
}

/// The scenarios of a task and how they went. Apart from the task and its actions, which agents get.
async fn get_scenarios(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        let id = e.store.task(&id)?.id;
        let mut v = json!(e.store.scenarios(&id)?);
        v["writing"] = json!(e.store.is_writing_scenarios(&id));
        Ok(Json(v))
    })
    .await
}

#[derive(Deserialize)]
struct ScenariosReq {
    list: Vec<String>,
}

async fn set_scenarios(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<ScenariosReq>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let set = blocking(move || e.store.set_scenarios(&id, &body.list)).await?;
    let _ = st.wake.send(());
    Ok(Json(json!(set)))
}

/// Start writing scenarios for a task in the background; the user decides on them.
async fn propose_scenarios(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let job = blocking(move || e.scenarios_begin(&id)).await?;
    let task = json!(job.task);
    let wake = st.wake.clone();
    st.engine.spawn_scenarios(job, move || {
        let _ = wake.send(());
    });
    Ok(Json(task))
}

async fn discard_scenarios(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || e.store.discard_scenarios(&id)).await?;
    let _ = st.wake.send(());
    Ok(Json(json!({ "ok": true })))
}

/// A picture kept of a try. An agent made it: it is served as nothing but an image.
async fn scenario_image(
    Extension(st): Extension<Arc<Project>>,
    UrlPath((id, name)): UrlPath<(String, String)>,
) -> std::result::Result<Response, ApiError> {
    let e = Arc::clone(&st.engine);
    let (kind, bytes) = blocking(move || {
        let kind = crate::scenarios::image_type(&name).context("no such picture")?;
        let path = e.scenario_images(&e.store.task(&id)?.id).join(&name);
        Ok((kind, std::fs::read(path).ok().context("no such picture")?))
    })
    .await?;
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox"),
        (header::CACHE_CONTROL, "private, max-age=86400"),
    ];
    Ok((headers, bytes).into_response())
}

async fn act(
    Extension(st): Extension<Arc<Project>>,
    UrlPath((id, action)): UrlPath<(String, String)>,
    body: String,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    // Actions without arguments come with an empty body.
    let args = serde_json::from_str::<Value>(&body).unwrap_or_default();
    let (t, chosen) = blocking(move || task_action(&e, &id, &action, &args)).await?;
    let _ = st.wake.send(());
    let mut v = json!(t);
    if let Some(chosen) = chosen {
        v["chosen"] = json!(chosen);
    }
    Ok(Json(v))
}

fn rules_json(e: &Engine) -> Result<Json<Value>> {
    Ok(Json(json!({ "proposed": e.store.rules("proposed")?, "accepted": e.store.rules("accepted")? })))
}

/// Rules learned from failures: those waiting for the user and those in force.
async fn list_rules(Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || rules_json(&e)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleReq {
    text: Option<String>,
}

async fn add_rule(Extension(st): Extension<Arc<Project>>, Json(body): Json<RuleReq>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        e.store.add_rule(&body.text.unwrap_or_default())?;
        rules_json(&e)
    })
    .await
}

async fn decide_rule(
    Extension(st): Extension<Arc<Project>>,
    UrlPath((id, action)): UrlPath<(String, String)>,
    Json(body): Json<RuleReq>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || {
        match action.as_str() {
            "accept" => e.store.accept_rule(&id, body.text.as_deref())?,
            "reject" => e.store.reject_rule(&id)?,
            other => bail!("unknown action '{other}' (accept, reject)"),
        };
        rules_json(&e)
    })
    .await
}

async fn list_trains(Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(json!(e.store.trains(50)?)))).await
}

#[derive(Deserialize, Default)]
struct TrainReq {
    batch: Option<usize>,
}

async fn start_train(Extension(st): Extension<Arc<Project>>, body: Option<Json<TrainReq>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let batch = body.and_then(|b| b.0.batch);
    blocking(move || e.spawn_train(batch)).await?;
    Ok(Json(json!({ "started": true })))
}

#[derive(Deserialize)]
struct EventsQuery {
    limit: Option<usize>,
}

async fn drop_train(Extension(st): Extension<Arc<Project>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let dropped = blocking(move || e.drop_train(&id)).await?;
    let _ = st.wake.send(());
    Ok(Json(json!({ "dropped": dropped })))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FixReq {
    /// Ids of comments of the pull request.
    comments: Vec<String>,
    /// Its failed checks too.
    checks: bool,
}

/// "Fix this" on the pull request of a train: queue a task for it.
async fn fix_pull(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<FixReq>,
) -> ApiResult {
    let e = Arc::clone(&st.engine);
    let task = blocking(move || e.fix_pull(&id, &body.comments, body.checks)).await?;
    let _ = st.wake.send(());
    Ok(Json(json!({ "task": task.id })))
}

#[derive(Deserialize, Default)]
struct LandReq {
    /// Fingerprints (`recovery.risk.print`) of the delicate changes the user was shown: landing approves them.
    #[serde(default)]
    approved: Vec<String>,
}

/// Land an accepted train by hand. Rebuilding it may run the checks, so it goes on in the background;
/// the outcome shows in the train's status and the activity feed.
async fn land_train(
    Extension(st): Extension<Arc<Project>>,
    UrlPath(id): UrlPath<String>,
    body: Option<Json<LandReq>>,
) -> ApiResult {
    let seen = body.map(|b| b.0.approved).unwrap_or_default();
    let e = Arc::clone(&st.engine);
    if e.train_running() {
        return Err(ApiError(StatusCode::CONFLICT, "an integration train is running".into()));
    }
    let chain = {
        let (e, seen) = (Arc::clone(&e), seen.clone());
        blocking(move || {
            let chain = e.landing_chain(&id)?;
            // Said now, instead of in the background.
            e.approve_landing(&chain, &seen)?;
            Ok(chain)
        })
        .await?
    };
    let id = chain.last().cloned().unwrap_or_default();
    let wake = st.wake.clone();
    std::thread::spawn(move || {
        if let Err(err) = e.land_train(&id, &seen) {
            eprintln!("[forgetrain] landing: {err:#}");
        }
        let _ = e.flush_reports();
        let _ = wake.send(());
    });
    Ok(Json(json!({ "started": true, "trains": chain })))
}

async fn merged_branches(Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(json!(e.merged_branches()?)))).await
}

async fn clean_merged_branches(Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    if e.train_running() {
        return Err(ApiError(StatusCode::CONFLICT, "an integration train is running".into()));
    }
    blocking(move || Ok(Json(json!(e.clean_merged_branches()?)))).await
}

async fn import(Extension(st): Extension<Arc<Project>>) -> ApiResult {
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

async fn sync(Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    if e.train_running() {
        return Err(ApiError(StatusCode::CONFLICT, "an integration train is running".into()));
    }
    let n = blocking(move || {
        let n = e.sync_landed(true)?;
        e.land()?;
        Ok(n)
    })
    .await?;
    Ok(Json(json!({ "merged": n })))
}

async fn events(Extension(st): Extension<Arc<Project>>, Query(q): Query<EventsQuery>) -> ApiResult {
    let e = Arc::clone(&st.engine);
    blocking(move || Ok(Json(json!(failure::labelled(&e.store.events(None, q.limit.unwrap_or(100).min(1000))?))))).await
}

/// Detach this project from the server; the server exits when no project is left.
async fn shutdown(State(hub): State<Arc<Hub>>, Extension(st): Extension<Arc<Project>>) -> ApiResult {
    let last = hub.projects.read().unwrap().len() <= 1;
    if last {
        SHUTDOWN.store(true, Ordering::SeqCst);
        let _ = st.wake.send(());
        return Ok(Json(json!({ "stopping": true, "server": true })));
    }
    let name = st.name.clone();
    tokio::task::spawn_blocking(move || {
        let _changes = hub.lock_changes();
        hub.detach(&name, true)
    });
    Ok(Json(json!({ "stopping": true, "server": false })))
}

#[derive(Deserialize)]
struct RefreshQuery {
    refresh: Option<String>,
}

async fn list_accounts(State(hub): State<Arc<Hub>>, Query(q): Query<RefreshQuery>) -> ApiResult {
    let force = q.refresh.is_some_and(|r| r != "0");
    blocking(move || {
        let store = crate::accounts::Accounts::open_default()?;
        // Polling never waits for a provider: usage is checked in the background.
        let mut list = json!(if force { store.views(true)? } else { store.cached_views()? });
        // So that a reloaded dashboard can follow a login in progress.
        for a in list.as_array_mut().into_iter().flatten() {
            a["logging_in"] = json!(a["id"].as_str().is_some_and(|id| hub.logins.running(id)));
        }
        Ok(Json(list))
    })
    .await
}

/// Check one account's usage now.
async fn refresh_account(UrlPath(id): UrlPath<String>) -> ApiResult {
    blocking(move || Ok(Json(json!(crate::accounts::Accounts::open_default()?.refreshed_view(&id)?)))).await
}

async fn add_account(Json(body): Json<crate::accounts::NewAccount>) -> ApiResult {
    blocking(move || {
        let s = crate::accounts::Accounts::open_default()?;
        let a = s.add(&body)?;
        Ok(Json(json!({
            "account": a,
            "login_command": crate::accounts::login_command(&a),
            "web_login": crate::login::supported(&a),
            "needs_login": !crate::accounts::login_ready(&a),
        })))
    })
    .await
}

#[derive(Deserialize)]
struct AccountPatch {
    enabled: Option<bool>,
    /// Weekly token allowance; 0 or null clears it.
    #[serde(default, deserialize_with = "double_option")]
    weekly_limit: Option<Option<i64>>,
}

fn double_option<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Option<i64>>, D::Error> {
    Ok(Some(Option::<i64>::deserialize(d)?))
}

async fn update_account(UrlPath(id): UrlPath<String>, Json(body): Json<AccountPatch>) -> ApiResult {
    blocking(move || {
        Ok(Json(json!(crate::accounts::Accounts::open_default()?.update(&id, body.enabled, body.weekly_limit)?)))
    })
    .await
}

async fn remove_account(State(hub): State<Arc<Hub>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    blocking(move || {
        let a = crate::accounts::Accounts::open_default()?.remove(&id)?;
        hub.logins.cancel(&a.id);
        Ok(Json(json!({ "removed": a.name })))
    })
    .await
}

// The login POSTs take a JSON body, so that another web page cannot send them without a CORS preflight.

#[derive(Deserialize)]
struct LoginStart {
    /// Give up after this long (default 15 minutes, at most 30).
    timeout_secs: Option<u64>,
}

/// Start a login (or return the one in progress) once the CLI has printed where to go.
async fn account_login(
    State(hub): State<Arc<Hub>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<LoginStart>,
) -> ApiResult {
    blocking(move || {
        let a = crate::accounts::Accounts::open_default()?.get(&id)?;
        let timeout = body
            .timeout_secs
            .map(|s| Duration::from_secs(s.clamp(1, 30 * 60)))
            .unwrap_or(crate::login::DEFAULT_TIMEOUT);
        let mut view = hub.logins.start(&a, crate::login::flow(&a)?, timeout)?;
        let start = Instant::now();
        // A slow CLI keeps running: the dashboard asks again.
        while view.running && view.url.is_none() && start.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(100));
            view = hub.logins.view(&a.id).context("the login was cancelled")?;
        }
        Ok(Json(json!(view)))
    })
    .await
}

async fn account_login_state(State(hub): State<Arc<Hub>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    blocking(move || {
        let a = crate::accounts::Accounts::open_default()?.get(&id)?;
        Ok(Json(json!(hub.logins.view(&a.id).context("no login was started for this account")?)))
    })
    .await
}

#[derive(Deserialize)]
struct LoginInput {
    text: String,
}

async fn account_login_input(
    State(hub): State<Arc<Hub>>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<LoginInput>,
) -> ApiResult {
    blocking(move || {
        let a = crate::accounts::Accounts::open_default()?.get(&id)?;
        Ok(Json(json!(hub.logins.send(&a.id, &body.text)?)))
    })
    .await
}

async fn account_login_cancel(State(hub): State<Arc<Hub>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    blocking(move || {
        let a = crate::accounts::Accounts::open_default()?.get(&id)?;
        Ok(Json(json!({ "cancelled": hub.logins.cancel(&a.id) })))
    })
    .await
}

async fn list_providers(State(hub): State<Arc<Hub>>) -> ApiResult {
    let installing: Vec<String> = {
        let mut m = hub.installs.lock().unwrap();
        m.retain(|_, c| matches!(c.try_wait(), Ok(None)));
        m.keys().cloned().collect()
    };
    blocking(move || {
        let list: Vec<Value> = crate::accounts::providers()
            .into_iter()
            .map(|p| {
                let mut v = json!(p);
                v["installing"] = json!(installing.iter().any(|i| i == p.id));
                v
            })
            .collect();
        Ok(Json(json!(list)))
    })
    .await
}

fn install_log(id: &str) -> PathBuf {
    hub_dir().join(format!("install-{id}.log"))
}

async fn install_provider(State(hub): State<Arc<Hub>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    start_install(&hub, &id, |log| crate::accounts::install(&id, log))
}

/// Run an installer in the background, one at a time per `id`.
fn start_install(hub: &Hub, id: &str, spawn: impl FnOnce(&Path) -> Result<std::process::Child>) -> ApiResult {
    let mut m = hub.installs.lock().unwrap();
    if let Some(c) = m.get_mut(id)
        && matches!(c.try_wait(), Ok(None))
    {
        return Err(ApiError(StatusCode::CONFLICT, format!("{id} is already being installed")));
    }
    let log = install_log(id);
    let _ = std::fs::remove_file(&log);
    let child = spawn(&log)?;
    m.insert(id.to_string(), child);
    Ok(Json(json!({ "installing": true, "log": log.to_string_lossy() })))
}

/// Whether the installer of `id` is running or how it ended, with the end of its log.
fn install_state(hub: &Hub, id: &str) -> Value {
    let mut v = {
        let mut m = hub.installs.lock().unwrap();
        match m.get_mut(id).map(|c| c.try_wait()) {
            Some(Ok(None)) => json!({ "running": true }),
            Some(Ok(Some(st))) => json!({ "running": false, "success": st.success(), "code": st.code() }),
            _ => json!({ "running": false }),
        }
    };
    v["log"] = json!(procs::tail(&install_log(id), 16 * 1024));
    v
}

async fn install_status(State(hub): State<Arc<Hub>>, UrlPath(id): UrlPath<String>) -> ApiResult {
    let mut v = install_state(&hub, &id);
    // The catalog may run an installed CLI to ask its version.
    blocking(move || {
        let installed = crate::accounts::providers().into_iter().find(|p| p.id == id).and_then(|p| p.installed);
        v["installed"] = json!(installed);
        Ok(Json(v))
    })
    .await
}

// The GitHub POSTs take a JSON body, so that another web page cannot send them without a CORS preflight.

fn github_login_poll(hub: &Hub) -> Option<crate::github::LoginState> {
    hub.github_login.lock().unwrap().as_mut().map(|l| l.state())
}

async fn github_status(State(hub): State<Arc<Hub>>) -> ApiResult {
    blocking(move || {
        // First: a login that just finished changes the status.
        let login = github_login_poll(&hub);
        let mut v = json!(crate::github::status());
        v["login"] = json!(login.filter(|l| l.running));
        v["required_scopes"] = json!(crate::github::REQUIRED_SCOPES);
        v["install_command"] = json!(crate::github::install_description());
        v["install_hint"] = json!(crate::github::install_hint());
        v["installing"] = install_state(&hub, "gh")["running"].clone();
        Ok(Json(v))
    })
    .await
}

/// Start a browser login (or return the one in progress) once gh has printed its one-time code.
async fn github_login(State(hub): State<Arc<Hub>>, Json(_): Json<Value>) -> ApiResult {
    blocking(move || {
        {
            let mut login = hub.github_login.lock().unwrap();
            if !login.as_mut().is_some_and(|l| l.state().running) {
                *login = Some(crate::github::DeviceLogin::start()?);
            }
        }
        let start = Instant::now();
        loop {
            let state = github_login_poll(&hub).context("the login was cancelled")?;
            if let Some(e) = &state.error {
                bail!("{e}");
            }
            let prompted = state.code.is_some() && state.url.is_some();
            // A slow gh keeps running: the dashboard asks again.
            if prompted || !state.running || start.elapsed() > Duration::from_secs(8) {
                return Ok(Json(json!(state)));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })
    .await
}

async fn github_login_state(State(hub): State<Arc<Hub>>) -> ApiResult {
    blocking(move || Ok(Json(json!(github_login_poll(&hub).unwrap_or_default())))).await
}

async fn github_login_cancel(State(hub): State<Arc<Hub>>) -> ApiResult {
    blocking(move || Ok(Json(json!({ "cancelled": hub.github_login.lock().unwrap().take().is_some() })))).await
}

#[derive(Deserialize)]
struct GithubToken {
    token: String,
}

async fn github_token(State(hub): State<Arc<Hub>>, Json(body): Json<GithubToken>) -> ApiResult {
    blocking(move || {
        // A pending browser login would replace the token when it completes.
        hub.github_login.lock().unwrap().take();
        crate::github::link_token(&body.token)?;
        Ok(Json(json!(crate::github::status())))
    })
    .await
}

async fn github_logout(State(hub): State<Arc<Hub>>, Json(_): Json<Value>) -> ApiResult {
    blocking(move || {
        hub.github_login.lock().unwrap().take();
        Ok(Json(json!({ "message": crate::github::logout()? })))
    })
    .await
}

async fn github_install(State(hub): State<Arc<Hub>>, Json(_): Json<Value>) -> ApiResult {
    start_install(&hub, "gh", crate::github::install)
}

async fn github_install_status(State(hub): State<Arc<Hub>>) -> ApiResult {
    let mut v = install_state(&hub, "gh");
    v["installed"] = json!(crate::github::program());
    Ok(Json(v))
}

async fn update_info(Query(q): Query<RefreshQuery>) -> ApiResult {
    let force = q.refresh.is_some_and(|r| r != "0");
    blocking(move || Ok(Json(json!(crate::update::check(force))))).await
}

/// Install the latest release over this executable, then restart the server on it.
async fn update_now(State(hub): State<Arc<Hub>>) -> ApiResult {
    if hub.updating.swap(true, Ordering::SeqCst) {
        return Err(ApiError(StatusCode::CONFLICT, "an update is already in progress".into()));
    }
    let result = blocking(move || {
        let info = crate::update::check(true);
        if let Some(e) = info.error {
            bail!("cannot check for updates: {e}");
        }
        let latest = info.latest.clone().unwrap_or_default();
        if !info.available {
            bail!("already up to date ({})", info.current);
        }
        crate::update::install(&latest)?;
        Ok(latest)
    })
    .await;
    let tag = match result {
        Ok(t) => t,
        Err(e) => {
            hub.updating.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    println!("Updated to {tag}; restarting.");
    RESTART.store(true, Ordering::SeqCst);
    SHUTDOWN.store(true, Ordering::SeqCst);
    Ok(Json(json!({ "updated": tag, "restarting": true })))
}

/// Where the server listens and with which token, now and after a restart.
async fn remote_info(State(hub): State<Arc<Hub>>) -> ApiResult {
    blocking(move || Ok(Json(hub.remote_json()?))).await
}

#[derive(Deserialize)]
struct RemoteReq {
    mode: String,
    #[serde(default)]
    address: String,
}

/// Save the address to listen on; it applies when the server restarts.
async fn remote_save(State(hub): State<Arc<Hub>>, Json(body): Json<RemoteReq>) -> ApiResult {
    blocking(move || {
        let bind = remote::bind_for(&body.mode, &body.address, hub.addr.port(), remote::tailscale_ip())?;
        let addr = remote::check_bind(&bind, hub.addr)?;
        if !addr.ip().is_loopback() && remote::startup_token(&hub.configured()?.token).is_none() {
            bail!("generate an API token first: other devices can only be let in with one");
        }
        remote::save_bind(&bind)?;
        hub.bind_saved.store(true, Ordering::SeqCst);
        Ok(Json(hub.remote_json()?))
    })
    .await
}

/// The token (the one in force after a restart) and QR codes that include it. Only for a dashboard
/// that authenticated itself, which an open server never asks for.
async fn remote_token(State(hub): State<Arc<Hub>>) -> ApiResult {
    if hub.token.is_none() {
        return Err(ApiError(StatusCode::FORBIDDEN, "the token is only shown to an authenticated dashboard".into()));
    }
    blocking(move || {
        let token = remote::startup_token(&hub.configured()?.token).map(|(t, _)| t).or_else(|| hub.token.clone());
        let urls = remote::urls(hub.next_addr()?.1, remote::tailscale_ip(), token.as_deref());
        Ok(Json(json!({ "token": token, "urls": urls })))
    })
    .await
}

/// Generate or rotate the stored token; it applies when the server restarts.
async fn remote_rotate(State(hub): State<Arc<Hub>>, Json(_): Json<Value>) -> ApiResult {
    let configured = Arc::clone(&hub);
    let external = blocking(move || Ok(remote::external_token(&configured.configured()?.token))).await?;
    if external.is_some() {
        let msg = "the token is set by FORGETRAIN_TOKEN or server.token; remove that to manage it here";
        return Err(ApiError(StatusCode::CONFLICT, msg.into()));
    }
    blocking(|| Ok(Json(json!({ "token": remote::generate_token()?, "restart_needed": true })))).await
}

/// Notifications on a phone: settings and how the last ones went.
async fn notify_info(State(hub): State<Arc<Hub>>) -> ApiResult {
    blocking(move || Ok(Json(notify::Settings::load()?.json(&hub.notified.lock().unwrap())))).await
}

async fn notify_save(State(hub): State<Arc<Hub>>, Json(body): Json<notify::Change>) -> ApiResult {
    blocking(move || {
        let _changes = hub.lock_changes();
        let new = notify::Settings::load()?.changed(body)?;
        new.save()?;
        Ok(Json(new.json(&hub.notified.lock().unwrap())))
    })
    .await
}

/// The computers that run checks for this one, and which checks each project lets them run.
async fn list_helpers(State(hub): State<Arc<Hub>>) -> ApiResult {
    let projects: Vec<Value> = hub
        .projects
        .read()
        .unwrap()
        .iter()
        .map(|p| json!({ "name": p.name, "commands": p.engine.cfg.validation.helper_commands }))
        .collect();
    let reachable = !hub.addr.ip().is_loopback();
    let os = std::env::consts::OS;
    blocking(move || {
        Ok(Json(json!({ "helpers": helpers::list()?, "projects": projects, "reachable": reachable, "os": os })))
    })
    .await
}

/// A one-time code, and the command that joins with it from each address of this server.
async fn invite_helper(State(hub): State<Arc<Hub>>, Json(_): Json<Value>) -> ApiResult {
    blocking(move || {
        let code = helpers::invite();
        let addresses = remote::addresses(hub.addr, remote::tailscale_ip());
        let any = addresses.iter().any(|a| a.remote);
        let commands: Vec<Value> = addresses
            .iter()
            .filter(|a| a.remote || !any)
            .map(|a| json!({ "label": a.label, "command": format!("forgetrain join {} {code}", a.url.trim_end_matches('/')) }))
            .collect();
        Ok(Json(json!({ "commands": commands, "minutes": helpers::invite_minutes(), "reachable": any })))
    })
    .await
}

async fn remove_helper(UrlPath(id): UrlPath<String>) -> ApiResult {
    blocking(move || Ok(Json(json!({ "removed": helpers::remove(&id)? })))).await
}

async fn helper_join(Json(body): Json<helpers::Join>) -> ApiResult {
    blocking(move || helpers::join(&body)).await.map(Json).map_err(|e| ApiError(StatusCode::FORBIDDEN, e.1))
}

async fn helper_poll(Extension(from): Extension<FromHelper>, Json(hello): Json<helpers::Hello>) -> ApiResult {
    let since = Instant::now();
    loop {
        let job = helpers::offer(&from.0, &hello)?;
        if job.is_some() || since.elapsed() > helpers::hold() || SHUTDOWN.load(Ordering::SeqCst) {
            return Ok(Json(json!({ "job": job })));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn helper_machine(Extension(from): Extension<FromHelper>, Json(body): Json<machines::Machine>) -> ApiResult {
    helpers::machine(&from.0, body);
    Ok(Json(json!({ "ok": true })))
}

fn no_job() -> ApiError {
    ApiError(StatusCode::GONE, "this check is no longer wanted".into())
}

#[derive(Deserialize)]
struct HelperQuery {
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    begun: bool,
}

#[derive(Deserialize)]
struct Have {
    have: Vec<String>,
}

async fn helper_source(
    Extension(from): Extension<FromHelper>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<HelperQuery>,
    Json(body): Json<Have>,
) -> std::result::Result<Response, ApiError> {
    let piece = blocking(move || helpers::source(&from.0, &id, &body.have, q.offset)).await?;
    let (bytes, size) = piece.ok_or_else(no_job)?;
    let kind = [(header::CONTENT_TYPE.as_str(), "application/octet-stream".to_string()), ("x-size", size.to_string())];
    Ok((kind, bytes).into_response())
}

async fn helper_log(
    Extension(from): Extension<FromHelper>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<HelperQuery>,
    body: Bytes,
) -> ApiResult {
    let received = blocking(move || helpers::output(&from.0, &id, q.offset, q.begun, &body)).await?;
    Ok(Json(json!({ "received": received.ok_or_else(no_job)? })))
}

async fn helper_done(
    Extension(from): Extension<FromHelper>,
    UrlPath(id): UrlPath<String>,
    Json(ended): Json<helpers::Ended>,
) -> ApiResult {
    if !helpers::finish(&from.0, &id, ended) {
        return Err(no_job());
    }
    Ok(Json(json!({ "ok": true })))
}

/// Send a notification now, with the saved settings.
async fn notify_test(State(hub): State<Arc<Hub>>, Json(_): Json<Value>) -> ApiResult {
    blocking(move || {
        let s = notify::Settings::load()?;
        if !s.enabled {
            bail!("turn notifications on and save first");
        }
        let dashboard = notify::dashboard(hub.addr);
        let sent = notify::send(&s, &notify::test_message(), dashboard.as_deref()).map_err(|e| e.into_inner());
        let mut last = hub.notified.lock().unwrap();
        notify::record(&mut last, &sent);
        sent?;
        let mut v = s.json(&last);
        // Without an address the phone can open, a tap on a notification leads nowhere.
        v["opens_dashboard"] = json!(dashboard.is_some());
        Ok(Json(v))
    })
    .await
}

async fn hub_restart() -> ApiResult {
    RESTART.store(true, Ordering::SeqCst);
    SHUTDOWN.store(true, Ordering::SeqCst);
    Ok(Json(json!({ "restarting": true })))
}

async fn hub_shutdown() -> ApiResult {
    SHUTDOWN.store(true, Ordering::SeqCst);
    Ok(Json(json!({ "stopping": true, "server": true })))
}

#[derive(Deserialize)]
struct ProjectsQuery {
    /// Also the registered projects that are not served.
    #[serde(default)]
    all: bool,
}

async fn list_projects(State(hub): State<Arc<Hub>>, Query(q): Query<ProjectsQuery>) -> ApiResult {
    let projects = hub.projects.read().unwrap().clone();
    blocking(move || {
        let mut out = vec![];
        for p in &projects {
            let counts: serde_json::Map<String, Value> =
                p.engine.store.counts()?.into_iter().map(|(k, v)| (k, json!(v))).collect();
            out.push(json!({
                "name": p.name,
                "repo": p.engine.root.to_string_lossy(),
                "served": true,
                "provider": p.engine.cfg.agent.provider,
                "last_activity": p.engine.store.events(None, 1)?.pop().map(|e| e.created_at),
                "counts": counts,
                "active": p.engine.active_tasks().len(),
                "train_running": p.engine.train_running(),
            }));
        }
        if q.all {
            for r in load_registry() {
                if !r.detached || projects.iter().any(|p| p.engine.root == r.path) {
                    continue;
                }
                let cfg = Config::load(&r.path).ok();
                out.push(json!({
                    "name": r.name,
                    "repo": r.path.to_string_lossy(),
                    "served": false,
                    "missing": !Config::path(&r.path).exists(),
                    "provider": cfg.map(|c| c.agent.provider),
                }));
            }
        }
        Ok(Json(json!(out)))
    })
    .await
}

/// Every project at a glance: what runs, what waits for the user and what is paused. A project that
/// cannot be read says why and leaves the others alone.
async fn overview(State(hub): State<Arc<Hub>>) -> ApiResult {
    let projects = hub.projects.read().unwrap().clone();
    blocking(move || {
        let about = |p: &Project| -> anyhow::Result<Value> {
            let mut v = status_json(&p.engine)?;
            v["asks"] = json!(p.engine.asks_you()?);
            v["last_activity"] = json!(p.engine.store.events(None, 1)?.pop().map(|e| e.created_at));
            Ok(v)
        };
        let list: Vec<Value> = projects
            .iter()
            .map(|p| {
                let mut v = about(p).unwrap_or_else(|e| json!({ "error": format!("{e:#}") }));
                v["name"] = json!(p.name);
                v
            })
            .collect();
        Ok(Json(json!({ "projects": list })))
    })
    .await
}

/// Resources of the machine, of this server and of the agents it runs.
async fn system(State(hub): State<Arc<Hub>>) -> ApiResult {
    blocking(move || Ok(Json(system_json(&hub)))).await
}

fn system_json(hub: &Hub) -> Value {
    let projects = hub.projects.read().unwrap().clone();
    let disks = sysmon::disks();
    let project_list: Vec<Value> = projects
        .iter()
        .map(|p| {
            let root = &p.engine.root;
            json!({
                "name": p.name,
                "repo": root.to_string_lossy(),
                "disk": sysmon::disk_of(&disks, root),
                "worktrees_bytes": p.worktrees_size.get(p.engine.cfg.work_root(root)),
            })
        })
        .collect();
    let mut monitor = hub.monitor.lock().unwrap();
    monitor.refresh();
    let mut agents = vec![];
    for p in &projects {
        let work_root = p.engine.cfg.work_root(&p.engine.root);
        for task in p.engine.active_tasks() {
            let usage = monitor.tree_usage(&procs::running_in(&work_root.join(&task)));
            if usage.processes > 0 {
                agents.push(json!({
                    "project": p.name, "task": task, "processes": usage.processes,
                    "cpu_percent": usage.cpu_percent, "memory": usage.memory,
                }));
            }
        }
    }
    let mut v = monitor.machine_json();
    v["server"] = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build": env!("FORGETRAIN_VERSION"),
        "pid": std::process::id(),
        "uptime_seconds": hub.started.elapsed().as_secs(),
        "memory": monitor.process_memory(std::process::id()),
    });
    v["projects"] = json!(project_list);
    v["agents"] = json!(agents);
    v["usage"] = machines::Usage::load().of(machines::SERVER);
    v
}

/// POST /api/projects. `{path}` attaches an initialized repository (`forgetrain serve`), `{name}` one
/// that was detached; with a `source`, a project is set up first.
#[derive(Deserialize)]
struct ProjectReq {
    path: Option<String>,
    name: Option<String>,
    source: Option<Source>,
    /// The git URL to clone.
    url: Option<String>,
    /// Prepare the repository and answer its proposed configuration, without saving or serving it.
    #[serde(default)]
    preview: bool,
    /// Settings changed from the proposed configuration.
    #[serde(default)]
    settings: serde_json::Map<String, Value>,
    /// Add `.forgetrain/` to .gitignore.
    #[serde(default)]
    gitignore: bool,
    /// The GitHub issues connector.
    github: Option<GithubImport>,
}

async fn create_project(State(hub): State<Arc<Hub>>, Json(body): Json<ProjectReq>) -> ApiResult {
    tokio::task::spawn_blocking(move || hub.create_project(body).map(Json))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

#[derive(Deserialize)]
struct RemoveQuery {
    /// Also remove it from the registry. Its files are never touched.
    #[serde(default)]
    remove: bool,
    /// Detach even though that stops running work.
    #[serde(default)]
    confirm: bool,
}

async fn delete_project(
    State(hub): State<Arc<Hub>>,
    UrlPath(name): UrlPath<String>,
    Query(q): Query<RemoveQuery>,
) -> ApiResult {
    tokio::task::spawn_blocking(move || hub.remove_project(&name, q.remove, q.confirm).map(Json))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

#[derive(Deserialize)]
struct DirsQuery {
    #[serde(default)]
    path: String,
}

async fn list_dirs(Query(q): Query<DirsQuery>) -> ApiResult {
    blocking(move || Ok(Json(projects::list_dirs(&q.path)?))).await
}

fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/manifest.webmanifest", get(|| asset("application/manifest+json", MANIFEST)))
        .route("/icon.svg", get(|| asset("image/svg+xml", ICON_SVG)))
        .route("/icon-180.png", get(|| asset("image/png", ICON_180)))
        .route("/icon-512.png", get(|| asset("image/png", ICON_512)))
        .route("/api/health", get(health))
        .route("/api/projects", get(list_projects).post(create_project))
        .route("/api/projects/{name}", delete(delete_project))
        .route("/api/fs/dirs", get(list_dirs))
        .route("/api/overview", get(overview))
        .route("/api/system", get(system))
        .route("/api/hub/shutdown", post(hub_shutdown))
        .route("/api/hub/restart", post(hub_restart))
        .route("/api/remote", get(remote_info).post(remote_save))
        .route("/api/notify", get(notify_info).post(notify_save))
        .route("/api/notify/test", post(notify_test))
        .route("/api/helpers", get(list_helpers))
        .route("/api/helpers/invite", post(invite_helper))
        .route("/api/helpers/{id}", delete(remove_helper))
        .route("/api/helper/join", post(helper_join))
        .route("/api/helper/poll", post(helper_poll))
        .route("/api/helper/machine", post(helper_machine))
        .route("/api/helper/jobs/{id}/source", post(helper_source))
        .route("/api/helper/jobs/{id}/log", post(helper_log))
        .route("/api/helper/jobs/{id}/done", post(helper_done))
        .route("/api/remote/token", get(remote_token).post(remote_rotate))
        .route("/api/update", get(update_info).post(update_now))
        .route("/api/accounts", get(list_accounts).post(add_account))
        .route("/api/accounts/{id}", post(update_account).delete(remove_account))
        .route("/api/accounts/{id}/refresh", post(refresh_account))
        .route("/api/accounts/{id}/login", get(account_login_state).post(account_login).delete(account_login_cancel))
        .route("/api/accounts/{id}/login/input", post(account_login_input))
        .route("/api/providers", get(list_providers))
        .route("/api/providers/{id}/install", get(install_status).post(install_provider))
        .route("/api/github", get(github_status))
        .route("/api/github/login", get(github_login_state).post(github_login).delete(github_login_cancel))
        .route("/api/github/token", post(github_token))
        .route("/api/github/logout", post(github_logout))
        .route("/api/github/install", get(github_install_status).post(github_install))
        .route("/api/status", get(status))
        .route("/api/settings", get(get_settings).post(save_settings))
        .route("/api/connectors", get(get_connectors))
        .route("/api/connectors/github", post(save_github_connector))
        .route("/api/connectors/test", post(test_connector))
        .route("/api/rules", get(list_rules).post(add_rule))
        .route("/api/rules/{id}/{action}", post(decide_rule))
        .route("/api/tasks", get(list_tasks).post(add_task))
        .route("/api/tasks/bulk", post(bulk_tasks))
        .route("/api/tasks/{id}", get(show_task))
        .route("/api/tasks/{id}/log", get(task_log))
        .route("/api/tasks/{id}/diff", get(task_diff))
        .route("/api/tasks/{id}/messages", get(task_messages))
        .route("/api/tasks/{id}/split", post(split_task))
        .route("/api/tasks/{id}/refine", post(refine_task))
        .route("/api/tasks/{id}/scenarios", get(get_scenarios).post(set_scenarios))
        .route("/api/tasks/{id}/scenarios/propose", post(propose_scenarios))
        .route("/api/tasks/{id}/scenarios/discard", post(discard_scenarios))
        .route("/api/tasks/{id}/scenarios/images/{name}", get(scenario_image))
        .route("/api/tasks/{id}/{action}", post(act))
        .route("/api/trains", get(list_trains).post(start_train))
        .route(
            "/api/trains/{id}/log",
            get(|st, UrlPath(id): UrlPath<String>, q| task_log(st, UrlPath(format!("train-{id}")), q)),
        )
        .route("/api/trains/{id}/drop", post(drop_train))
        .route("/api/trains/{id}/land", post(land_train))
        .route("/api/trains/{id}/fix", post(fix_pull))
        .route("/api/clean/merged-branches", get(merged_branches).post(clean_merged_branches))
        .route("/api/sync", post(sync))
        .route("/api/import", post(import))
        .route("/api/events", get(events))
        .merge(chat::routes())
        .route("/api/shutdown", post(shutdown))
        .layer(middleware::from_fn_with_state(Arc::clone(&hub), auth))
        // The task list of a big project is megabytes, sent again whenever a task changes: too much for a
        // phone. Fastest, as it is done at every poll; event streams are left as they are.
        .layer(tower_http::compression::CompressionLayer::new().quality(tower_http::CompressionLevel::Fastest))
        .with_state(hub)
}

pub fn server_file(root: &Path) -> PathBuf {
    engine::state_dir(root).join("server.json")
}

/// Per-user directory of the shared server: its address and the projects it serves.
/// `FORGETRAIN_HOME` overrides it (tests, several independent setups).
pub fn hub_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("FORGETRAIN_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        if let Some(d) = env("LOCALAPPDATA") {
            return d.join("forgetrain");
        }
    } else if let Some(d) = env("XDG_STATE_HOME") {
        return d.join("forgetrain");
    }
    match env("HOME").or_else(|| env("USERPROFILE")) {
        Some(h) if cfg!(target_os = "macos") => h.join("Library/Application Support/forgetrain"),
        Some(h) => h.join(".local/state/forgetrain"),
        None => std::env::temp_dir().join("forgetrain"),
    }
}

pub fn hub_file() -> PathBuf {
    hub_dir().join("server.json")
}

fn registry_file() -> PathBuf {
    hub_dir().join("projects.json")
}

#[derive(serde::Serialize, Deserialize, Clone)]
struct Registered {
    name: String,
    path: PathBuf,
    /// Not served until it is attached again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    detached: bool,
}

fn load_registry() -> Vec<Registered> {
    std::fs::read_to_string(registry_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The shared server of this user, if one answers.
pub fn running_hub() -> Option<Value> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(hub_file()).ok()?).ok()?;
    match local_request(v["url"].as_str()?, "GET", "/api/health", None, None) {
        Ok((200, _)) => Some(v),
        _ => None,
    }
}

/// Attach `root` to the running shared server. Returns its URL, or None when no server runs.
pub fn attach_to_hub(root: &Path, token: Option<&str>) -> Result<Option<(String, String)>> {
    let Some(hub) = running_hub() else { return Ok(None) };
    let url = hub["url"].as_str().unwrap_or_default().to_string();
    let body = json!({ "path": root.to_string_lossy() }).to_string();
    let (code, resp) = local_request(&url, "POST", "/api/projects", token, Some(&body))?;
    let v: Value = serde_json::from_str(&resp).unwrap_or(Value::Null);
    match code {
        200 => Ok(Some((url, v["name"].as_str().unwrap_or_default().to_string()))),
        401 => {
            bail!("the ForgeTrain server at {url} uses a different API token (check FORGETRAIN_TOKEN and server.token)")
        }
        _ => bail!(
            "the ForgeTrain server at {url} could not add this repository: {}",
            v["error"].as_str().unwrap_or(&resp)
        ),
    }
}

/// Dashboard URL of a repository's server, selecting its project.
pub fn dashboard_url(info: &Value) -> String {
    let base = info["url"].as_str().unwrap_or_default();
    match info["project"].as_str() {
        Some(p) => format!("{base}/?project={p}"),
        None => format!("{base}/"),
    }
}

impl Hub {
    fn project(&self, name: Option<&str>) -> Option<Arc<Project>> {
        let list = self.projects.read().unwrap();
        match name {
            Some(n) => list.iter().find(|p| p.name == n).cloned(),
            None => list.first().cloned(),
        }
    }

    /// The [server] configuration a restart would read: that of the first project, as it is on disk.
    fn configured(&self) -> Result<crate::config::ServerConfig> {
        let first = self.project(None).context("no project is attached to this server")?;
        Ok(Config::load(&first.engine.root)?.server)
    }

    /// The listen address a restart would use, as written and resolved.
    fn next_addr(&self) -> Result<(String, SocketAddr)> {
        let cli = self.cli_bind.clone().filter(|_| !self.bind_saved.load(Ordering::SeqCst));
        let bind = match cli.or_else(remote::saved_bind) {
            Some(b) => b,
            None => self.configured()?.bind,
        };
        let mut addr = remote::resolve(&bind)?;
        if addr.port() == 0 {
            addr.set_port(self.addr.port());
        }
        Ok((bind, addr))
    }

    fn remote_json(&self) -> Result<Value> {
        let tailscale = remote::tailscale_ip();
        let (bind, next) = self.next_addr()?;
        let external = remote::external_token(&self.configured()?.token).map(|(_, source)| source);
        let pending = external.is_none() && remote::token_pending();
        Ok(json!({
            "listen": self.addr.to_string(),
            "bind": bind,
            "mode": remote::mode(next, tailscale),
            "tailscale_ip": tailscale,
            "urls": remote::urls(self.addr, tailscale, None),
            "next_urls": remote::urls(next, tailscale, None),
            "token": {
                "required": self.token.is_some(), "source": self.token_source,
                "external": external, "pending": pending,
            },
            "restart_needed": pending || next != self.addr,
        }))
    }

    /// Record the projects served, keeping those that were detached.
    fn save_registry(&self) {
        self.write_registry(load_registry().into_iter().filter(|r| r.detached).collect());
    }

    fn write_registry(&self, detached: Vec<Registered>) {
        let mut list: Vec<Registered> = self
            .projects
            .read()
            .unwrap()
            .iter()
            .map(|p| Registered { name: p.name.clone(), path: p.engine.root.clone(), detached: false })
            .collect();
        for d in detached {
            if !list.iter().any(|r| r.path == d.path) {
                list.push(d);
            }
        }
        let _ = std::fs::create_dir_all(hub_dir());
        let tmp = registry_file().with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(&list).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, registry_file());
        }
    }

    /// Start serving a repository: open it, take its runner lock, recover and schedule it.
    pub fn attach(&self, root: &Path) -> Result<Arc<Project>> {
        let root = std::fs::canonicalize(root).with_context(|| format!("no such directory: {}", root.display()))?;
        let root = crate::cli::repo_root(Some(&root))?;
        if let Some(p) = self.projects.read().unwrap().iter().find(|p| p.engine.root == root) {
            return Ok(Arc::clone(p));
        }
        let mut p = self.open_project(&root)?;
        let registry = load_registry();
        let mut list = self.projects.write().unwrap();
        // Names of detached projects stay theirs, and a project attached again gets its own back.
        let taken = |name: &str| {
            list.iter().any(|p| p.name == name)
                || registry.iter().any(|r| r.detached && r.path != root && r.name == name)
        };
        let base = project_name(&root);
        let mut name = match registry.iter().find(|r| r.detached && r.path == root) {
            Some(r) => r.name.clone(),
            None => base.clone(),
        };
        let mut n = 2;
        while taken(&name) {
            name = format!("{base}-{n}");
            n += 1;
        }
        p.name = name;
        self.write_server_file(&p)?;
        let p = Arc::new(p);
        list.push(Arc::clone(&p));
        drop(list);
        self.save_registry();
        println!("Serving {} as project '{}'", p.engine.root.display(), p.name);
        Ok(p)
    }

    /// Open a repository, take its runner lock, recover and schedule it. The caller names it.
    fn open_project(&self, root: &Path) -> Result<Project> {
        let engine = Engine::open(root)?;
        let lock = if self.scheduler { Some(engine.lock_runner()?) } else { None };
        if let Some(l) = &lock {
            let n = engine.recover(l)?;
            if n > 0 {
                println!("[{}] recovered {n} interrupted task(s)", root.display());
            }
        }
        // Only a server answers chats, one per user: answers left unfinished have nobody writing them.
        engine.store.recover_chats()?;
        let engine = Arc::new(engine);
        let (wake, wake_rx) = mpsc::channel::<()>();
        let sched = self.scheduler.then(|| {
            let e = Arc::clone(&engine);
            std::thread::spawn(move || {
                while !e.stopping() {
                    // Read each time: saved settings apply to a running project.
                    let poll = Duration::from_secs(e.cfg.server.poll_seconds.max(1));
                    if let Err(err) = e.tick(e.cfg.integration.auto_train) {
                        eprintln!("[forgetrain] {}: scheduler: {err:#}", e.root.display());
                    }
                    let _ = wake_rx.recv_timeout(poll);
                }
            })
        });
        Ok(Project {
            name: String::new(),
            engine,
            wake,
            sched: Mutex::new(sched),
            lock: Mutex::new(lock),
            worktrees_size: Default::default(),
        })
    }

    fn write_server_file(&self, p: &Project) -> Result<()> {
        std::fs::write(
            server_file(&p.engine.root),
            serde_json::to_string_pretty(&json!({
                "url": self.url, "pid": std::process::id(), "token_required": self.token.is_some(),
                "version": env!("CARGO_PKG_VERSION"), "scheduler": self.scheduler, "project": p.name,
            }))?,
        )?;
        Ok(())
    }

    /// Check the usage of the agent accounts every `accounts.usage_refresh_minutes` (the shortest
    /// non-zero value of the projects served), until the server stops. No model tokens are spent.
    fn refresh_usage(&self) {
        let mut last: Option<Instant> = None;
        while !engine::shutting_down() {
            let minutes = self
                .projects
                .read()
                .unwrap()
                .iter()
                .map(|p| p.engine.cfg.accounts.usage_refresh_minutes)
                .filter(|m| *m > 0)
                .min();
            if let Some(m) = minutes
                && last.is_none_or(|t| t.elapsed() >= Duration::from_secs(m.saturating_mul(60)))
            {
                last = Some(Instant::now());
                if let Err(e) = crate::accounts::Accounts::open_default().and_then(|a| a.refresh_all()) {
                    eprintln!("[forgetrain] could not check agent usage: {e:#}");
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// Tell the user's phone about what needs them, until the server stops.
    fn notify_phones(&self) {
        let mut watcher = notify::Watcher::default();
        let mut complained = false;
        while !engine::shutting_down() {
            match notify::Settings::load() {
                Ok(s) => {
                    complained = false;
                    let projects = self.projects.read().unwrap().clone();
                    for p in projects {
                        let e = &p.engine;
                        if let Err(err) = watcher.look(&s, &p.name, &e.root, &e.store, &e.cfg) {
                            eprintln!("[forgetrain] {}: notifications: {err:#}", e.root.display());
                        }
                    }
                    if let Some(sent) = watcher.deliver(&s, || notify::dashboard(self.addr)) {
                        if let Err(err) = &sent {
                            eprintln!("[forgetrain] notification not sent: {err:#}");
                        }
                        notify::record(&mut self.notified.lock().unwrap(), &sent);
                    }
                }
                Err(err) if !complained => {
                    complained = true;
                    eprintln!("[forgetrain] notifications: {err:#}");
                }
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    fn lock_changes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Save settings. Most apply to the running engine at once; those that need a reload (which
    /// stops its agents) are refused while work runs, unless `confirm`.
    fn apply_settings(&self, name: &str, body: &Value, confirm: bool) -> std::result::Result<Value, ApiError> {
        let invalid = |msg: &str| ApiError(StatusCode::BAD_REQUEST, msg.into());
        let changes = body.as_object().ok_or_else(|| invalid("expected a JSON object of settings"))?;
        let _changes = self.lock_changes();
        let Some(p) = self.project(Some(name)) else {
            return Err(ApiError(StatusCode::NOT_FOUND, format!("unknown project '{name}'")));
        };
        if engine::shutting_down() {
            return Err(ApiError(StatusCode::CONFLICT, "the server is stopping".into()));
        }
        let path = Config::path(&p.engine.root);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let (new_text, cfg) = Config::edit_settings(&text, changes)?;
        let base = cfg.project.base_ref();
        if base != p.engine.cfg.project.base_ref() {
            if cfg.project.fetch {
                // A failure shows below: the ref is then not known here.
                let _ = gitops::fetch_ref(&p.engine.root, base);
            }
            if gitops::rev(&p.engine.root, base).is_err() {
                return Err(invalid(&format!("not saved: '{base}' is not a branch or ref of this repository")));
            }
        }
        // Nothing to apply when the running project already uses these values: leave it alone.
        // Without changes, it is what was edited by hand that is to be applied.
        let changed = match changes.is_empty() {
            true => !p.engine.cfg.same_as(&cfg),
            false => changes.keys().any(|k| p.engine.cfg.settings().get(k) != cfg.settings().get(k)),
        };
        let reload = changed && p.engine.cfg.needs_reload(&cfg);
        let agents = p.engine.active_tasks().len();
        let train = p.engine.train_running();
        let chats = p.engine.chats.running();
        if reload && !confirm && (agents > 0 || train || chats > 0) {
            let running = [
                (agents > 0).then(|| format!("{agents} running agent(s)")),
                train.then(|| "the running train".into()),
                (chats > 0).then(|| format!("{chats} chat answer(s) being written")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<String>>()
            .join(" and ");
            let msg = format!(
                "not saved: applying this reloads the project, which stops {running} (unfinished tasks are \
                 requeued); to do it anyway, repeat with ?confirm=true"
            );
            return Err(ApiError(StatusCode::CONFLICT, msg));
        }
        if new_text != text {
            replace_file(&path, &new_text)?;
        }
        if changed && !reload {
            p.engine.apply_config(cfg.clone());
            // A raised limit or budget takes effect now, not at the next poll.
            let _ = p.wake.send(());
        }
        if reload {
            self.reload(&p).map_err(|e| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("the settings were saved but not applied (save again or restart the server): {e:#}"),
                )
            })?;
        }
        let mut v = settings_json(&cfg);
        v["reloaded"] = json!(reload);
        Ok(v)
    }

    /// Save the GitHub issues connector; it applies to the running project at once.
    fn apply_github_connector(&self, name: &str, new: &GithubImport) -> std::result::Result<Value, ApiError> {
        let _changes = self.lock_changes();
        let Some(p) = self.project(Some(name)) else {
            return Err(ApiError(StatusCode::NOT_FOUND, format!("unknown project '{name}'")));
        };
        if engine::shutting_down() {
            return Err(ApiError(StatusCode::CONFLICT, "the server is stopping".into()));
        }
        let path = Config::path(&p.engine.root);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let (new_text, cfg) = Config::edit_github_import(&text, new)?;
        if new_text != text {
            replace_file(&path, &new_text)?;
        }
        // Only the connectors: other changes made to the file by hand may need a reload.
        let mut live = (*p.engine.cfg).clone();
        live.connectors = cfg.connectors;
        let saved = connectors_json(&live);
        p.engine.apply_config(live);
        let _ = p.wake.send(());
        Ok(saved)
    }

    /// Detach a project and attach the same repository again, so it reads its configuration anew.
    /// It keeps its name and place in the list: the default project stays the default, and a server
    /// with a single project does not stop for lack of one.
    fn reload(&self, old: &Project) -> Result<()> {
        self.detach(&old.name, false);
        if !old.engine.active_tasks().is_empty() || old.engine.train_running() {
            bail!("running work did not stop in time");
        }
        let mut p = self.open_project(&old.engine.root)?;
        p.name = old.name.clone();
        self.write_server_file(&p)?;
        if let Some(slot) = self.projects.write().unwrap().iter_mut().find(|q| q.name == p.name) {
            *slot = Arc::new(p);
        }
        println!("Reloaded project '{}'", old.name);
        Ok(())
    }

    /// Stop serving a project: its agents are stopped and their tasks requeued.
    fn detach(&self, name: &str, forget: bool) {
        let Some(p) = self.project(Some(name)) else { return };
        p.engine.request_stop();
        let _ = p.wake.send(());
        if let Some(h) = p.sched.lock().unwrap().take() {
            let _ = h.join();
        }
        p.engine.wait_idle(Duration::from_secs(60));
        let _ = std::fs::remove_file(server_file(&p.engine.root));
        p.lock.lock().unwrap().take();
        if forget {
            self.projects.write().unwrap().retain(|q| q.name != p.name);
            let root = p.engine.root.clone();
            let mut detached: Vec<Registered> =
                load_registry().into_iter().filter(|r| r.detached && r.path != root).collect();
            detached.push(Registered { name: p.name.clone(), path: root, detached: true });
            self.write_registry(detached);
            println!("Stopped serving project '{}'", p.name);
        }
    }

    fn create_project(&self, req: ProjectReq) -> std::result::Result<Value, ApiError> {
        let invalid = |msg: &str| ApiError(StatusCode::BAD_REQUEST, msg.into());
        let stopping = || ApiError(StatusCode::CONFLICT, "the server is stopping".into());
        let served = |p: &Project| json!({ "name": p.name, "repo": p.engine.root.to_string_lossy() });
        let Some(source) = req.source else {
            let _changes = self.lock_changes();
            if engine::shutting_down() {
                return Err(stopping());
            }
            let path = match (req.path, req.name) {
                (Some(path), _) => PathBuf::from(path),
                (None, Some(name)) => match self.project(Some(&name)) {
                    Some(p) => return Ok(served(&p)),
                    None => load_registry()
                        .into_iter()
                        .find(|r| r.name == name)
                        .map(|r| r.path)
                        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("unknown project '{name}'")))?,
                },
                (None, None) => return Err(invalid("expected 'path', 'name' or 'source'")),
            };
            return Ok(served(&*self.attach(&path)?));
        };
        let path = req.path.as_deref().unwrap_or_default();
        // Not under the lock: a clone takes as long as it takes.
        let root = projects::prepare(source, path, req.url.as_deref())?;
        let attached = || {
            let real = std::fs::canonicalize(&root).ok();
            let list = self.projects.read().unwrap();
            list.iter().find(|p| std::fs::canonicalize(&p.engine.root).ok() == real).map(|p| p.name.clone())
        };
        if req.preview {
            let proposal = projects::proposal(&root)?;
            let mut v = settings_json(&proposal.config);
            v["path"] = json!(root.to_string_lossy());
            v["existing"] = json!(proposal.existing);
            v["text"] = json!(proposal.text);
            v["served"] = json!(attached());
            v["gitignored"] = json!(projects::is_ignored(&root));
            v["connectors"] = connectors_json(&proposal.config);
            return Ok(v);
        }
        let _changes = self.lock_changes();
        if engine::shutting_down() {
            return Err(stopping());
        }
        if let Some(name) = attached() {
            let msg = format!("already served as project '{name}'; change it in its settings");
            return Err(ApiError(StatusCode::CONFLICT, msg));
        }
        projects::configure(&root, &req.settings, req.github.as_ref(), req.gitignore)?;
        let p = self.attach(&root).context("ForgeTrain.toml was saved but the project cannot be served")?;
        Ok(served(&p))
    }

    /// Detach a project and, with `remove`, forget it. Nothing of the repository is deleted.
    fn remove_project(&self, name: &str, remove: bool, confirm: bool) -> std::result::Result<Value, ApiError> {
        let conflict = |msg: &str| ApiError(StatusCode::CONFLICT, msg.into());
        let _changes = self.lock_changes();
        if engine::shutting_down() {
            return Err(conflict("the server is stopping"));
        }
        if let Some(p) = self.project(Some(name)) {
            if self.projects.read().unwrap().len() <= 1 {
                return Err(conflict(
                    "this is the only project served; add another first, or stop the server ('forgetrain stop --all')",
                ));
            }
            if !confirm
                && (!p.engine.active_tasks().is_empty() || p.engine.train_running() || p.engine.chats.running() > 0)
            {
                return Err(conflict(
                    "work is running: detaching stops it (unfinished tasks are requeued); to do it anyway, \
                     repeat with ?confirm=true",
                ));
            }
            self.detach(name, true);
        } else if !load_registry().iter().any(|r| r.detached && r.name == name) {
            return Err(ApiError(StatusCode::NOT_FOUND, format!("unknown project '{name}'")));
        }
        if remove {
            self.write_registry(load_registry().into_iter().filter(|r| r.detached && r.name != name).collect());
        }
        Ok(json!({ "name": name, "served": false, "removed": remove }))
    }

    fn wait_all_idle(&self) {
        let list = self.projects.read().unwrap().clone();
        for p in &list {
            let _ = p.wake.send(());
        }
        for p in &list {
            p.engine.wait_idle(Duration::from_secs(60));
        }
    }
}

/// Overwrite a file atomically, keeping its permissions (and the link, if it is a symlink).
pub(crate) fn replace_file(path: &Path, text: &str) -> Result<()> {
    let path = std::fs::canonicalize(path)?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::copy(&path, &tmp)
        .and_then(|_| std::fs::write(&tmp, text))
        .and_then(|_| std::fs::rename(&tmp, &path))
        .with_context(|| format!("writing {}", path.display()))
}

/// Project name shown in the dashboard: the repository folder name.
fn project_name(root: &Path) -> String {
    let n: String = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".into())
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .collect();
    if n.is_empty() { "repo".into() } else { n }
}

pub struct ServeOptions {
    pub bind: Option<String>,
    pub scheduler: bool,
    /// On a restart, the address the previous server listened on: its port is kept when the address
    /// to use names none (port 0), and it is used again if the new one cannot be.
    pub previous: Option<SocketAddr>,
}

fn listen(
    rt: &tokio::runtime::Runtime,
    bind: &str,
    previous: Option<SocketAddr>,
    has_token: bool,
) -> Result<tokio::net::TcpListener> {
    let mut addr = remote::resolve(bind)?;
    if addr.port() == 0
        && let Some(p) = previous
    {
        addr.set_port(p.port());
    }
    if !addr.ip().is_loopback() && !has_token {
        bail!(
            "refusing to listen on non-loopback address {addr} without an API token (generate one in the dashboard's ForgeTrain settings while listening locally, or set server.token or FORGETRAIN_TOKEN)"
        );
    }
    rt.block_on(tokio::net::TcpListener::bind(addr))
        .with_context(|| format!("cannot listen on {addr} (port in use? change server.bind or pass --bind)"))
}

/// Serve `root`. If this user's shared server is already running, the repository is added to it;
/// otherwise a new server starts with `root` plus every project it served last time.
pub fn serve(root: &Path, opts: ServeOptions) -> Result<()> {
    let cfg = Config::load(root)?;
    let token = cfg.token();
    if let Some((url, name)) = attach_to_hub(root, token.as_deref())? {
        println!("Added {} to the ForgeTrain server at {url} (project '{name}').", root.display());
        println!("Dashboard: {url}/?project={name}");
        return Ok(());
    }
    let (token, token_source) = remote::startup_token(&cfg.server.token).unzip();
    crate::sandbox::set_open_api(token.is_none());
    let bind = opts.bind.clone().or_else(remote::saved_bind).unwrap_or_else(|| cfg.server.bind.clone());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let listener = match (listen(&rt, &bind, opts.previous, token.is_some()), opts.previous) {
        (Ok(l), _) => l,
        // A restart must not leave the user without a server.
        (Err(e), Some(previous)) => {
            eprintln!("[forgetrain] {e:#}; listening on {previous} as before");
            listen(&rt, &previous.to_string(), None, token.is_some())?
        }
        (Err(e), None) => return Err(e),
    };
    remote::activate_token()?;
    let local = listener.local_addr()?;
    let url = format!(
        "http://{}",
        if local.ip().is_unspecified() { format!("127.0.0.1:{}", local.port()) } else { local.to_string() }
    );
    let hub = Arc::new(Hub {
        projects: RwLock::new(vec![]),
        installs: Mutex::new(Default::default()),
        logins: Default::default(),
        github_login: Default::default(),
        updating: Default::default(),
        changes: Default::default(),
        monitor: Default::default(),
        started: Instant::now(),
        url: url.clone(),
        addr: local,
        token,
        token_source,
        cli_bind: opts.bind.clone(),
        bind_saved: Default::default(),
        notified: Default::default(),
        scheduler: opts.scheduler,
    });
    let remembered = load_registry(); // read before attaching rewrites it
    let first = hub.attach(root)?;
    for r in remembered {
        if r.detached || std::fs::canonicalize(&r.path).ok().as_deref() == Some(first.engine.root.as_path()) {
            continue;
        }
        if let Err(e) = hub.attach(&r.path) {
            eprintln!("[forgetrain] not serving {} ({}): {e:#}", r.path.display(), r.name);
        }
    }
    std::fs::create_dir_all(hub_dir())?;
    std::fs::write(
        hub_file(),
        serde_json::to_string_pretty(&json!({
            "url": url, "pid": std::process::id(), "token_required": hub.token.is_some(),
            "version": env!("CARGO_PKG_VERSION"), "scheduler": opts.scheduler,
        }))?,
    )?;
    println!("ForgeTrain {} serving {} project(s)", env!("FORGETRAIN_VERSION"), hub.projects.read().unwrap().len());
    println!("Dashboard: {url}/");
    if hub.token.is_some() {
        println!("API token required (Authorization: Bearer <token>).");
    }
    if hub.token_source == Some("stored") {
        println!("The token is stored in {}; the CLI uses it by itself.", hub_dir().join("api-token").display());
    }
    println!(
        "Scheduler: {}. Other repositories join with 'forgetrain serve --detach'. Press Ctrl+C to stop.",
        if opts.scheduler { "on" } else { "off" }
    );

    let usage_hub = Arc::clone(&hub);
    std::thread::spawn(move || usage_hub.refresh_usage());
    let notify_hub = Arc::clone(&hub);
    std::thread::spawn(move || notify_hub.notify_phones());
    let app = router(Arc::clone(&hub));
    let idle_hub = Arc::clone(&hub);
    let login_hub = Arc::clone(&hub);
    let result = rt.block_on(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                // Also stop when the last project was detached.
                while !engine::shutting_down() && !idle_hub.projects.read().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                SHUTDOWN.store(true, Ordering::SeqCst);
                println!("Stopping: waiting for running agents to be stopped and requeued...");
                // Keep serving (dashboard shows "stopping") until agents are stopped.
                let _ = tokio::task::spawn_blocking(move || idle_hub.wait_all_idle()).await;
            })
            .await
    });
    SHUTDOWN.store(true, Ordering::SeqCst);
    login_hub.github_login.lock().unwrap().take(); // stops a pending 'gh auth login'
    login_hub.logins.cancel_all();
    let first_root = hub.projects.read().unwrap().first().map(|p| p.engine.root.clone());
    let changes = hub.lock_changes(); // let a reload in progress finish first
    let names: Vec<String> = hub.projects.read().unwrap().iter().map(|p| p.name.clone()).collect();
    for n in names {
        hub.detach(&n, false);
    }
    drop(changes);
    if running_hub_pid() == Some(std::process::id()) {
        let _ = std::fs::remove_file(hub_file());
    }
    result?;
    if RESTART.load(Ordering::SeqCst) {
        if std::env::var_os("FORGETRAIN_SUPERVISED").is_some() {
            println!("ForgeTrain server stopped; exiting with {RESTART_EXIT_CODE} so the service restarts it.");
            std::process::exit(RESTART_EXIT_CODE);
        }
        let root = first_root.unwrap_or_else(|| root.to_path_buf());
        // The new server reads the configuration, listen address and token anew.
        let bind = opts.bind.filter(|_| !hub.bind_saved.load(Ordering::SeqCst));
        crate::cli::spawn_server(&root, bind.as_deref(), !opts.scheduler, Some(local))
            .context("restarting the server")?;
        println!("ForgeTrain server restarted in the background.");
        return Ok(());
    }
    println!("ForgeTrain server stopped.");
    Ok(())
}

fn running_hub_pid() -> Option<u32> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(hub_file()).ok()?).ok()?;
    v["pid"].as_u64().map(|p| p as u32)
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
    use super::{DASHBOARD, is_loopback_host};

    #[test]
    fn dashboard_keeps_the_settings_of_forgetrain_apart_from_those_of_the_project() {
        let panel = |id: &str| {
            let from = format!(r#"id="{id}" role="tabpanel""#);
            let rest = DASHBOARD.split_once(&from).unwrap_or_else(|| panic!("no panel {id}")).1;
            rest.split_once(r#"role="tabpanel""#).map_or(rest, |(panel, _)| panel)
        };
        let of_forge: &[&str] = &[
            "remote",
            "remoteForm",
            "notifyForm",
            "helpers",
            "restartBtn",
            "usage",
            "accounts",
            "acctForm",
            "github",
            "githubForm",
            "providers",
            "system",
            "version",
            "updateBtn",
        ];
        let of_project: &[&str] = &["settingsForm", "connForm", "procList", "rulesCard", "cleanBtn"];
        for (tab, ids) in [
            ("overview", &["ovNow", "ovAsks", "ovProjects", "ovMachines", "ovAccounts"][..]),
            ("work", &["tasks", "filters", "bulk", "trains", "events"][..]),
            ("forge", of_forge),
            ("options", of_project),
        ] {
            for id in ids {
                let attr = format!("id=\"{id}\"");
                assert!(panel(tab).contains(&attr), "{tab} lacks {id}");
                assert_eq!(DASHBOARD.matches(&attr).count(), 1, "{id}");
            }
        }
        // The address the accounts had before still opens them.
        assert!(DASHBOARD.contains("id=\"usageBtn\"") && DASHBOARD.contains("\"forge/usage\""));
        assert!(DASHBOARD.contains("/^#options\\/usage/"));
    }

    #[test]
    fn dashboard_says_what_runs_and_where() {
        for place in ["here", "helper", "cloud"] {
            assert!(DASHBOARD.contains(&format!("{place}: \"")), "{place}");
        }
        // Commands, titles and names of computers come from outside.
        let row = function("runRows");
        assert!(row.contains("esc(r.command)") && row.contains("esc(r.title)") && row.contains("esc(r.project)"));
        assert!(function("placeChip").contains("esc(name)"));
        assert!(function("taskRow").contains("nowLines(") && function("renderTrains").contains("nowLines("));
    }

    #[test]
    fn dashboard_shows_changes_as_text_and_keeps_comments() {
        // Code, paths and comments come from agents and repositories: each goes through an escape.
        let (file, patch) = (function("renderFile"), function("patchHtml"));
        assert!(DASHBOARD.contains("const codeHtml = (s) => esc(s)"));
        for raw in ["${f.path", "${f.old_path", "${l.text", "${h.section}", "${n.text", "${file.error"] {
            assert!(!file.contains(raw) && !patch.contains(raw), "{raw}");
        }
        assert!(function("noteHtml").contains("${esc(n.text)}") && file.contains("codeHtml(f.path"));
        // Added and removed lines differ by a sign and its name, not only by colour.
        assert!(patch.contains("\"added\"") && patch.contains("\"removed\"") && patch.contains("aria-label"));
        // Comments outlive a reload, go away once sent, and are never sent for other work than was read.
        assert!(function("storeDraft").contains("localStorage.setItem"));
        let send = function("sendComments");
        assert!(send.contains("head: view.data.head"));
        assert!(send.find("await api(").unwrap() < send.find("storeDraft(view.key, null)").unwrap());
        for entry in [function("landingList"), function("actionsFor")] {
            assert!(entry.contains("data-diff=\"open\""));
        }
        assert!(DASHBOARD.contains("$(\"approveDiff\").onclick = () => openDiff("));
    }

    #[test]
    fn dashboard_click_handler_matches_every_action_attribute() {
        // Attributes that only parameterize an action or a widget. Any other `data-*` attribute in
        // the page is an action and must be matched by the click handler (or have its own).
        const PARAMETERS: &[&str] = &[
            "data-id",
            "data-acct-act",
            "data-base",
            "data-limit",
            "data-comments",
            "data-checks",
            "data-name",
            "data-cmd",
            "data-source",
            "data-menu",
            "data-key",
            "data-list",
            "data-tip",
            "data-tip-id",
            "data-tip-more",
            // When something began: its age is counted from it.
            "data-since",
            // Tabs get their handlers by element id.
            "data-tab",
        ];
        let rendered: std::collections::BTreeSet<&str> = DASHBOARD
            .match_indices("data-")
            .filter(|(at, _)| DASHBOARD[..*at].ends_with(' '))
            .map(|(at, _)| {
                let rest = &DASHBOARD[at..];
                let end = rest.find(|c: char| !(c.is_ascii_lowercase() || c == '-')).unwrap_or(rest.len());
                (&rest[..end], &rest[end..])
            })
            // An attribute in markup: with a value, or a bare one before the end of its tag.
            .filter(|(_, after)| after.starts_with("=\"") || after.starts_with('>'))
            .map(|(name, _)| name)
            .collect();
        let selector = DASHBOARD.split_once("const el = ev.target.closest(\"[data-act]").unwrap().1;
        let selector = format!("[data-act]{}", selector.split_once('"').unwrap().0);
        for name in ["data-act", "data-landtrain", "data-bulk", "data-showall", "data-retry"] {
            assert!(rendered.contains(name), "{name} not found in the page");
        }
        for name in rendered.iter().filter(|n| !PARAMETERS.contains(n)) {
            assert!(selector.contains(&format!("[{name}]")), "no click handler matches {name}: {selector}");
        }
    }

    /// The source of a top-level function of the dashboard script.
    fn function(name: &str) -> &'static str {
        let at = DASHBOARD.find(&format!("function {name}(")).unwrap_or_else(|| panic!("no function {name}"));
        &DASHBOARD[at..at + DASHBOARD[at..].find("\n}").unwrap()]
    }

    #[test]
    fn dashboard_asks_for_the_token_in_one_dialog() {
        assert!(DASHBOARD.contains(r#"<dialog id="tokenDlg""#));
        assert!(DASHBOARD.contains(r#"<input type="password" id="tokenInput""#));
        assert!(DASHBOARD.contains(r#"id="tokenError" role="alert""#));
        assert!(!DASHBOARD.contains("requires an API token:"), "the token must not be asked with prompt()");
        assert!(function("askToken").contains("if (!tokenAsk) tokenAsk = new Promise"));
        for paused in ["loop", "refresh"] {
            assert!(function(paused).contains("if (tokenAsk) return"), "{paused} polls while the dialog is open");
        }
    }

    #[test]
    fn dashboard_actions_have_a_pending_state() {
        for (name, key) in [
            ("act", "`${id}:${action}`"),
            ("landTrain", "`${id}:land`"),
            ("dropTrain", "`${id}:drop`"),
            ("runTrain", "\"train:run\""),
            ("raiseTaskBudget", "`${id}:budget`"),
        ] {
            assert!(function(name).contains(&format!("once({key}")), "{name} can post twice");
        }
        assert!(function("once").contains("if (pending.has(key)) return;"));
        assert!(function("busyAttr").contains(r#"aria-disabled="true" aria-busy="true""#));
        assert!(DASHBOARD.contains(r#"el.getAttribute("aria-disabled") === "true") return;"#));
    }

    #[test]
    fn dashboard_keeps_errors_and_announces_changes_of_state() {
        assert!(DASHBOARD.contains(r#"id="notices""#) && DASHBOARD.contains(".notice.success"));
        assert!(function("notify").contains(r#"if (kind !== "error") n._timer = setTimeout"#));
        // The age of the data changes every second: it must not be in a live region.
        let live = DASHBOARD.split_once(r#"<span class="live""#).unwrap().1.split_once('>').unwrap().0;
        assert!(!live.contains("aria-live") && !live.contains("role="), "{live}");
        assert!(function("updateLive").contains("if (state !== liveState)"));
        for section in [
            "tasks",
            "trains",
            "events",
            "accounts",
            "providers",
            "github",
            "remote",
            "notify",
            "helpers",
            "system",
            "settings",
        ] {
            assert!(DASHBOARD.contains(&format!("id=\"err-{section}\"")), "{section} cannot show that it failed");
        }
    }

    #[test]
    fn dashboard_has_one_status_filter_and_a_phone_layout() {
        assert!(!DASHBOARD.contains(r#"id="counts""#) && function("renderChips").contains(".n\")"));
        assert!(DASHBOARD.contains(r#"<select id="projectSelect""#));
        for pane in ["tasks", "trains", "activity"] {
            assert!(DASHBOARD.contains(&format!("id=\"pane-{pane}\"")), "{pane}");
        }
        // The sub-navigation is hidden by default and shown by the later narrow-screen rule.
        let hidden = DASHBOARD.find(".subnav { display: none;").unwrap();
        let narrow = &DASHBOARD[hidden..];
        assert!(narrow.contains("header { position: static;") && narrow.contains(".subnav { display: flex; }"));
        let coarse = DASHBOARD.rsplit_once("@media (pointer: coarse)").unwrap().1;
        assert!(coarse.contains("min-height: 44px") && coarse.contains("button.help::after"));
        assert!(DASHBOARD.contains(".acct.off .meter {") && !DASHBOARD.contains(".acct.off {"));
    }

    #[test]
    fn dashboard_rows_are_keyed_with_few_tab_stops() {
        assert!(function("renderTasks").contains("renderRows($(\"tasks\")"));
        assert!(!function("tip").contains("tabindex"), "a tooltip alone does not make a tab stop");
        for chip in ["statusChip", "trainChip"] {
            assert!(function(chip).contains(r#"class="status" tabindex="0""#), "{chip}");
        }
        assert!(DASHBOARD.contains(r#"if (tipPointer === "touch" && control"#));
    }

    #[test]
    fn dashboard_board_shows_every_stage() {
        let board = DASHBOARD.split_once("$(\"mainLine\").innerHTML").unwrap().1;
        let board = board.split_once("$(\"filterBtn\")").unwrap().0;
        for status in crate::store::STATUSES {
            assert!(board.contains(&format!("\"{status}\"")), "the board lacks {status}");
            assert!(DASHBOARD.contains(&format!(".is-{status}")), "{status} has no signal");
        }
        assert!(function("renderChips").contains("data-stage"));
        // Stopping an agent and landing ask first.
        assert!(DASHBOARD.contains("confirm(\"Stop the agent working on this task?"));
        assert!(function("landTrain").contains("if (!confirm("));
    }

    #[test]
    fn dashboard_is_reachable_with_one_hand_on_phones() {
        let phone = DASHBOARD.split_once("@media (max-width: 600px) {").unwrap().1;
        assert!(phone.contains(".tabbar {") && phone.contains("position: fixed; z-index: 8; top: auto; bottom: 0;"));
        assert!(DASHBOARD.contains(r#"id="navNew" data-new aria-label="New task""#));
        assert!(function("chatSize").contains("navHeight()"), "the chat must end above the navigation");
        // Back moves between tabs and closes dialogs instead of leaving the page.
        assert!(function("selectTab").contains("pushState") && function("showDialog").contains("pushState"));
        for dialog in ["logDlg", "editDlg", "newDlg", "legendDlg"] {
            assert!(DASHBOARD.contains(&format!("showDialog($(\"{dialog}\"))")), "{dialog}");
        }
    }

    #[test]
    fn dashboard_can_be_kept_on_the_home_screen() {
        let manifest: serde_json::Value = serde_json::from_slice(super::MANIFEST).unwrap();
        assert_eq!(manifest["display"], "standalone");
        assert_eq!(manifest["icons"].as_array().unwrap().len(), 3);
        for link in ["/manifest.webmanifest", "/icon.svg", "/icon-180.png"] {
            assert!(DASHBOARD.contains(&format!("href=\"{link}\"")), "{link}");
        }
        for png in [super::ICON_180, super::ICON_512] {
            assert!(png.starts_with(b"\x89PNG"));
        }
    }

    #[test]
    fn dashboard_edits_every_task_field_and_lists_providers_from_the_server() {
        for id in ["Title", "Desc", "Priority", "Model", "Budget", "Labels", "Parent", "Deps"] {
            assert!(DASHBOARD.contains(&format!("id=\"edit{id}\"")), "{id}");
        }
        assert!(DASHBOARD.contains(r#"<input type="number" id="priority""#));
        assert!(function("closeEdit").contains("editDirty() && !confirm"));
        assert!(DASHBOARD.contains(r#"<select id="aProvider" required></select>"#));
        assert!(DASHBOARD.contains("const PROVIDER_NAMES = {};"));
        assert!(function("loadLog").contains("offset=${target.offset}"));
    }

    #[test]
    fn dashboard_has_a_chat_tab_next_to_work() {
        let at = |id: &str| DASHBOARD.find(&format!("id=\"tab-{id}\"")).unwrap_or_else(|| panic!("no tab {id}"));
        // First what is of ForgeTrain, then what is of the project.
        let tabs = ["overview", "projects", "forge", "work", "chat", "options"];
        assert!(tabs.is_sorted_by_key(|tab| at(tab)));
        assert!(DASHBOARD.contains(r#"FORGE_TABS = ["overview", "projects", "forge"]"#));
        assert!(DASHBOARD.contains(r#"PROJECT_TABS = ["work", "chat", "options"]"#));
        let view = DASHBOARD.split_once(r#"id="chat" role="tabpanel""#).unwrap().1;
        let view = view.split_once(r#"id="projects" role="tabpanel""#).unwrap().0;
        for id in [
            "chatSide",
            "chatNew",
            "chatSearch",
            "chatArchived",
            "chatList",
            "chatSideToggle",
            "chatTitle",
            "chatScroll",
            "chatLog",
            "chatJump",
            "chatLive",
            "chatForm",
            "chatEditWarn",
            "chatAttachBtn",
            "chatFile",
            "chatFileList",
            "chatInput",
            "chatModel",
            "chatStop",
            "chatSend",
            "err-chats",
            "err-chat",
        ] {
            let attr = format!("id=\"{id}\"");
            assert!(view.contains(&attr), "the chat tab lacks {id}");
            assert_eq!(DASHBOARD.matches(&attr).count(), 1, "{id}");
        }
        // Read-only unless the user chooses otherwise.
        assert!(view.contains(r#"value="plan" checked> Plan mode (read-only)"#) && view.contains("Allow edits"));
        assert!(view.contains(r#"id="chatLive" aria-live="polite""#) && view.contains(r#"role="combobox""#));
        // Phones get the conversation list as a drawer.
        assert!(DASHBOARD.contains(".view.chat.drawer-open .chat-side"));
        assert!(function("chatDrawer").contains(r#"$("chatMain").inert = open"#));
    }

    #[test]
    fn dashboard_chat_renders_messages_without_trusting_them() {
        assert!(!DASHBOARD.contains("<script src"), "no external libraries");
        assert!(function("mdHref").contains(r"/^(https?:\/\/|mailto:|#(chat|work)(\/|$))/i"));
        assert!(function("mdLink").contains(r#"href="${esc(href)}""#));
        assert!(function("mdInline").contains("!mdHref(url) ? esc(all)"));
        assert!(function("mdCode").contains("<code>${esc(code)}</code>"));
        assert!(function("mdCode").contains(r#"data-chat="copy""#));
        for block in ["<table>", "<blockquote>", "<h${level}>"] {
            assert!(function("mdBlocks").contains(block), "{block}");
        }
        assert!(function("toolCard").contains("esc(text)") && function("toolCard").contains("#work/task/${task}"));
        assert!(function("toolSummary").contains("`Created task ${id}`"));
    }

    #[test]
    fn dashboard_chat_streams_and_keeps_its_state() {
        // EventSource cannot send the token.
        let stream = function("startStream");
        assert!(stream.contains(r#"headers["Authorization"]"#) && stream.contains("X-ForgeTrain-Project"));
        assert!(!DASHBOARD.contains("new EventSource"));
        assert!(function("chatIdFromHash").contains(r"#chat\/"));
        assert!(function("refresh").contains("loadChat();"));
        assert!(function("selectProject").contains("chatReset();"));
        // Only changed blocks are redrawn, and the view follows the answer only while at its end.
        assert!(function("patchBlocks").contains("if (old?._html === html) return;"));
        assert!(function("chatScrollSync").contains("if (chat.stick) el.scrollTop = el.scrollHeight;"));
        assert!(function("chatScrolled").contains("sessionStorage.setItem"));
        assert!(function("chatSaveDraft").contains("localStorage.setItem"));
        let sends = function("sendsOn");
        assert!(sends.contains("!ev.shiftKey && !ev.isComposing") && sends.contains("chatTouch.matches"));
        for action in ["regenerate", "edit", "fork", "pin", "rename", "archive", "delete", "copy", "unattach"] {
            assert!(function("chatAction").contains(&format!("\"{action}\"")), "{action}");
        }
        assert!(function("chatStop").contains(r#"chatPath(id, "stop")"#));
        assert!(function("setupChat").contains("confirm(`Allow edits"));
    }

    #[test]
    fn dashboard_control_borders_have_enough_contrast() {
        // Relative luminance and contrast ratio as WCAG defines them.
        let luminance = |hex: &str| {
            let channel = |at: usize| {
                let v = f64::from(u8::from_str_radix(&hex[at..at + 2], 16).unwrap()) / 255.0;
                if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
        };
        // Each token is defined for the light theme, then for the dark one.
        let token = |name: &str, theme: usize| {
            let at = DASHBOARD.match_indices(&format!("--{name}: #")).nth(theme).unwrap().0;
            let value = &DASHBOARD[at + name.len() + 5..];
            luminance(&value[..6])
        };
        for theme in [0, 1] {
            for surface in ["bg", "panel", "field"] {
                let (a, b) = (token("control", theme), token(surface, theme));
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(ratio >= 3.0, "theme {theme}, on --{surface}: {ratio:.2}");
            }
        }
        for control in ["button { font: inherit;", "select { font: inherit;", "input[type=text], input[type=password]"]
        {
            let rule = DASHBOARD.split_once(control).unwrap().1.split_once('}').unwrap().0;
            assert!(rule.contains("var(--control)"), "{control}");
        }
    }

    /// The style sheet without comments and without the contents of its `@media` blocks.
    fn styles_outside_media_queries() -> String {
        let css = DASHBOARD.split_once("<style>").unwrap().1.split_once("</style>").unwrap().0;
        let mut rest = css;
        let mut plain = String::new();
        while let Some((before, comment)) = rest.split_once("/*") {
            plain.push_str(before);
            rest = comment.split_once("*/").unwrap().1;
        }
        plain.push_str(rest);
        let mut rest = plain.as_str();
        let mut outside = String::new();
        while let Some(at) = rest.find("@media") {
            outside.push_str(&rest[..at]);
            let mut depth = 0;
            let end = rest[at..]
                .find(|c: char| {
                    depth += match c {
                        '{' => 1,
                        '}' => -1,
                        _ => 0,
                    };
                    c == '}' && depth == 0
                })
                .expect("an unclosed @media block");
            rest = &rest[at + end + 1..];
        }
        outside + rest
    }

    #[test]
    fn dashboard_layout_is_responsive() {
        let meta = DASHBOARD.split_once(r#"<meta name="viewport" content=""#).expect("no viewport meta").1;
        let meta = meta.split_once('"').unwrap().0;
        for part in ["width=device-width", "initial-scale=1", "viewport-fit=cover"] {
            assert!(meta.contains(part), "{meta}");
        }
        // Zooming stays possible.
        assert!(!meta.contains("user-scalable") && !meta.contains("maximum-scale"), "{meta}");
        assert!(DASHBOARD.contains("--bp-phone: 600px; --bp-tablet: 1024px; --bp-wide: 1600px;"));
        for query in [
            "@media (max-width: 600px) {",
            "@media (min-width: 601px) and (max-width: 1024px) {",
            "@media (max-width: 1024px) {",
            "@media (min-width: 1600px) {",
            "@media (pointer: coarse) {",
            "@media (prefers-reduced-motion: reduce) {",
            "@media (prefers-color-scheme: dark) {",
        ] {
            assert!(DASHBOARD.contains(query), "no {query}");
        }
        // Every width query uses one of those breakpoints.
        for (at, _) in DASHBOARD.match_indices("-width: ").filter(|(at, _)| {
            let line = DASHBOARD[..*at].rsplit('\n').next().unwrap();
            line.starts_with("@media")
        }) {
            let value = DASHBOARD[at + "-width: ".len()..].split_once(')').unwrap().0;
            assert!(["600px", "601px", "1024px", "1600px"].contains(&value), "breakpoint {value}");
        }
        assert!(DASHBOARD.contains(r#"matchMedia("(max-width: 1024px)")"#), "the chat drawer follows the style sheet");

        // Outside media queries, no top-level layout container is fixed wider than a phone.
        const CONTAINERS: &[&str] =
            &["html", "body", "header", ".tabbar", "main", ".view", ".column", "section", "dialog", ".notices"];
        let css = styles_outside_media_queries();
        let mut checked = 0;
        for rule in css.split('}') {
            let Some((selector, declarations)) = rule.split_once('{') else { continue };
            let top_level = selector.split(',').any(|s| {
                let first = s.trim();
                CONTAINERS
                    .iter()
                    .any(|c| first.strip_prefix(c).is_some_and(|r| r.is_empty() || r.starts_with(['.', ':', '['])))
                    || (first.starts_with('#') && first.ends_with("Dlg"))
            });
            if !top_level {
                continue;
            }
            checked += 1;
            for declaration in declarations.split(';') {
                let Some((property, value)) = declaration.split_once(':') else { continue };
                let (property, value) = (property.trim(), value.trim());
                // `min(..)` and `clamp(..)` shrink with the window; `max-width` only limits.
                if !["width", "min-width", "flex-basis", "flex", "grid-template-columns"].contains(&property)
                    || value.starts_with("min(")
                    || value.starts_with("clamp(")
                {
                    continue;
                }
                for number in value.split("px").filter_map(|v| v.rsplit([' ', '(', ',']).next()?.parse::<f64>().ok()) {
                    assert!(number <= 600.0, "{}: {property}: {value}", selector.trim());
                }
            }
        }
        assert!(checked >= 10, "only {checked} layout rules found");
    }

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
