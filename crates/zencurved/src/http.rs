//! HTTP API (docs/api.md), SSE stream and the embedded web UI.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use futures_util::Stream;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use zc_store::{SessionId, Store};
use zc_tuner::{ConfigError, Tuner, TunerConfig};

use crate::api;
use crate::shared::{Activity, ApiError, Owner, OwnerMsg, Shared, lock};
use crate::token;

mod assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

type AppState = State<Arc<Shared>>;
type ApiResult = Result<Response, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(json!({ "error": self.message }))).into_response()
    }
}

/// How long a control request waits for the orchestrator (a cancelled test tears down
/// within seconds).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// Connections served at once; more wait in the kernel's accept queue (an unauthenticated
/// LAN client must not exhaust the daemon's file descriptors).
const MAX_CONNECTIONS: usize = 96;
/// A client must send each request's headers within this, idle keep-alive included.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// Serves `app` on `listener`, at most `MAX_CONNECTIONS` at a time.
pub async fn serve(listener: tokio::net::TcpListener, app: Router) -> std::io::Result<()> {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = Arc::clone(&slots).acquire_owned().await else {
            return Ok(());
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // EMFILE and friends: back off instead of spinning.
                tracing::warn!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let service = hyper_util::service::TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT);
            let conn = builder.serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            if let Err(e) = conn.await {
                tracing::debug!("connection: {e}");
            }
            drop(permit);
        });
    }
}

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/stream", get(stream))
        .route("/api/results", get(results))
        .route("/api/events", get(events))
        .route("/api/sessions", get(sessions))
        .route("/api/sessions/{id}", get(session))
        .route("/api/system", get(system))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/session/start", post(start))
        .route("/api/session/pause", post(pause))
        .route("/api/session/resume", post(resume))
        .route("/api/session/stop", post(stop))
        .fallback(static_file)
        .with_state(shared)
}

fn json_ok(v: impl serde::Serialize) -> ApiResult {
    Ok(Json(v).into_response())
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(500, e.to_string())
}

fn authorize(shared: &Shared, headers: &HeaderMap) -> Result<(), ApiError> {
    let given = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(token::bearer);
    match given {
        Some(t) if token::matches(&shared.token, t) => Ok(()),
        Some(_) | None => Err(ApiError::new(401, "token required")),
    }
}

async fn status(State(shared): AppState) -> ApiResult {
    json_ok(api::status(&shared))
}

fn parse_query<T: std::str::FromStr>(
    q: &HashMap<String, String>,
    key: &str,
    default: T,
) -> Result<T, ApiError> {
    match q.get(key) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse()
            .map_err(|_| ApiError::new(400, format!("{key} must be a number"))),
    }
}

async fn results(State(shared): AppState, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let margin: u32 = parse_query(&q, "margin", 2)?;
    if margin > 10 {
        return Err(ApiError::new(400, "margin must be 0-10"));
    }
    let view = lock(&shared.view).clone();
    let results = view
        .session
        .and_then(|s| api::results(&s, margin))
        .ok_or_else(|| ApiError::new(404, "no session"))?;
    json_ok(results)
}

/// The HTTP side's store connection; without one (state `error`) the reason.
fn store(shared: &Shared) -> Result<MutexGuard<'_, Store>, ApiError> {
    shared
        .store
        .as_ref()
        .map(lock)
        .ok_or_else(|| ApiError::new(500, shared.fatal().unwrap_or_else(|| "no store".into())))
}

async fn events(State(shared): AppState, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    if q.contains_key("tail") {
        // The newest `tail` lines. Event ids are contiguous (AUTOINCREMENT, never deleted).
        let n: u32 = parse_query(&q, "tail", 0)?.min(1000);
        let newest = event_tail(&shared);
        let page = if n == 0 {
            Vec::new()
        } else {
            store(&shared)?
                .events_page(newest.saturating_sub(i64::from(n)), n)
                .map_err(internal)?
        };
        return json_ok(json!({ "events": page, "next_after": newest }));
    }
    let after: i64 = parse_query(&q, "after", 0)?;
    let limit: u32 = parse_query(&q, "limit", 200)?;
    let page = store(&shared)?
        .events_page(after, limit.clamp(1, 1000))
        .map_err(internal)?;
    // Only ids of rows actually read may move the known tail (never a client's `after`).
    if let Some(e) = page.last() {
        shared.event_tail.fetch_max(e.id, Ordering::SeqCst);
    }
    let next_after = page.last().map_or(after, |e| e.id);
    json_ok(json!({ "events": page, "next_after": next_after }))
}

async fn sessions(State(shared): AppState) -> ApiResult {
    let store = store(&shared)?;
    let list = store.sessions().map_err(internal)?;
    let items: Vec<api::SessionListItem> = list
        .iter()
        .map(|s| {
            let status = store
                .session_snapshot(s.id)
                .ok()
                .flatten()
                .and_then(|snap| api::snapshot_status(&shared, snap));
            api::session_item(s, status.as_ref())
        })
        .collect();
    json_ok(json!({ "sessions": items }))
}

async fn session(State(shared): AppState, Path(id): Path<String>) -> ApiResult {
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::new(400, "session id must be a number"))?;
    let detail = store(&shared)?
        .session(SessionId(id))
        .map_err(internal)?
        .ok_or_else(|| ApiError::new(404, format!("no session {id}")))?;
    json_ok(api::session_detail(&shared, detail))
}

async fn system(State(shared): AppState) -> ApiResult {
    json_ok(api::system(&shared))
}

async fn get_config(State(shared): AppState) -> ApiResult {
    let config = lock(&shared.next_config).clone();
    json_ok(json!({ "config": config, "defaults": TunerConfig::default() }))
}

/// Every reason `cfg` would not start a session on this machine.
fn config_errors(shared: &Shared, cfg: &TunerConfig) -> Vec<String> {
    match shared.co_range {
        Some((lo, hi)) if !shared.topo.cores.is_empty() => {
            match Tuner::new(cfg.clone(), &shared.topo, lo..=hi, BTreeMap::new()) {
                Ok(_) => Vec::new(),
                Err(ConfigError::Invalid(errors)) => errors,
            }
        }
        Some(_) | None => cfg.validate(),
    }
}

fn invalid_config(errors: Vec<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "invalid config", "errors": errors })),
    )
        .into_response()
}

/// Largest accepted request body (a TunerConfig is a few KiB).
const MAX_BODY: usize = 64 << 10;

/// The body, read only after `authorize` (no unauthenticated buffering), at most
/// `MAX_BODY`.
async fn read_body(body: Body) -> Result<Bytes, ApiError> {
    axum::body::to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| ApiError::new(413, format!("request body larger than {MAX_BODY} bytes")))
}

async fn put_config(State(shared): AppState, headers: HeaderMap, body: Body) -> ApiResult {
    authorize(&shared, &headers)?;
    let body = read_body(body).await?;
    let text = std::str::from_utf8(&body).map_err(|_| ApiError::new(400, "body is not UTF-8"))?;
    if !matches!(serde_json::from_str::<Value>(text), Ok(Value::Object(_))) {
        return Ok(invalid_config(vec![
            "the body must be a JSON object".into(),
        ]));
    }
    let (cfg, dropped) = TunerConfig::from_json(text);
    let errors = config_errors(&shared, &cfg);
    if !errors.is_empty() {
        return Ok(invalid_config(errors));
    }
    crate::save_config(&shared.data_dir, &cfg).map_err(internal)?;
    *lock(&shared.next_config) = cfg.clone();
    let warnings: Vec<String> = dropped
        .iter()
        .map(|f| format!("{f}: unknown field or wrong type, default kept"))
        .collect();
    json_ok(json!({ "config": cfg, "warnings": warnings }))
}

/// Sends `cmd` to the orchestrator and waits for its answer.
async fn command(shared: &Shared, cmd: Owner) -> ApiResult {
    let (tx, rx) = oneshot::channel();
    if !shared.send(OwnerMsg {
        cmd,
        reply: Some(tx),
    }) {
        // No orchestrator: the daemon cannot operate (state `error`).
        return Err(match shared.fatal() {
            Some(reason) => ApiError::new(412, reason),
            None => ApiError::new(500, "the orchestrator is gone"),
        });
    }
    match tokio::time::timeout(COMMAND_TIMEOUT, rx).await {
        Ok(Ok(reply)) => reply.map(|v| Json(v).into_response()),
        Ok(Err(_)) => Err(ApiError::new(500, "the orchestrator dropped the request")),
        Err(_) => Err(ApiError::new(
            500,
            "the orchestrator did not answer in time",
        )),
    }
}

fn running(shared: &Shared) -> bool {
    lock(&shared.view).activity == Activity::Running
}

async fn start(State(shared): AppState, headers: HeaderMap, body: Body) -> ApiResult {
    authorize(&shared, &headers)?;
    let body = read_body(body).await?;
    let body: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::new(400, format!("bad JSON: {e}")))?
    };
    let cfg = match body.get("config") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let cfg: TunerConfig = serde_json::from_value(v.clone())
                .map_err(|e| ApiError::new(400, format!("invalid config: {e}")))?;
            let errors = config_errors(&shared, &cfg);
            if !errors.is_empty() {
                return Ok(invalid_config(errors));
            }
            Some(cfg)
        }
    };
    // A test runs on the orchestrator thread: answer without waiting for it.
    if running(&shared) {
        return Err(ApiError::new(
            409,
            "a session is active (running, waiting, paused or quarantined): stop it first",
        ));
    }
    command(&shared, Owner::Start(cfg)).await
}

async fn pause(State(shared): AppState, headers: HeaderMap) -> ApiResult {
    authorize(&shared, &headers)?;
    // Also catches a test starting right now; consumed when the orchestrator handles it.
    shared.request_cancel();
    command(&shared, Owner::Pause).await
}

async fn resume(State(shared): AppState, headers: HeaderMap) -> ApiResult {
    authorize(&shared, &headers)?;
    if running(&shared) {
        return Err(ApiError::new(
            409,
            "the session is not paused or quarantined",
        ));
    }
    command(&shared, Owner::Resume).await
}

async fn stop(State(shared): AppState, headers: HeaderMap) -> ApiResult {
    authorize(&shared, &headers)?;
    shared.request_cancel();
    command(&shared, Owner::Stop).await
}

/// The newest event id (new SSE clients start after it).
fn event_tail(shared: &Shared) -> i64 {
    let mut after = shared.event_tail.load(Ordering::SeqCst);
    let Ok(store) = store(shared) else {
        return after;
    };
    while let Ok(page) = store.events_page(after, 1000) {
        let Some(last) = page.last() else {
            break;
        };
        after = last.id;
        if page.len() < 1000 {
            break;
        }
    }
    drop(store);
    shared.event_tail.fetch_max(after, Ordering::SeqCst);
    after
}

async fn stream(
    State(shared): AppState,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let last = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok());
    let (tx, rx) = mpsc::channel::<Event>(64);
    tokio::spawn(pump(shared, last, tx));
    let stream =
        futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|e| (Ok(e), rx)) },
        );
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// One SSE client: `log` lines after `last` (or from now), `status` every second and on
/// every change (coalesced to at most five per second). Only ids actually sent move the
/// known tail; the client's `Last-Event-ID` never does.
async fn pump(shared: Arc<Shared>, last: Option<i64>, tx: mpsc::Sender<Event>) {
    let mut changed = shared.changed.subscribe();
    let mut new_events = shared.events.subscribe();
    let mut after = match last {
        Some(id) => id,
        None => event_tail(&shared),
    };
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // Without a store (state `error`) there are no lines, only status.
        while let Some(s) = &shared.store {
            let page = lock(s).events_page(after, 200);
            let page = match page {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("SSE events: {e}");
                    break;
                }
            };
            for e in &page {
                after = e.id;
                shared.event_tail.fetch_max(e.id, Ordering::SeqCst);
                let Ok(ev) = Event::default()
                    .event("log")
                    .id(e.id.to_string())
                    .json_data(e)
                else {
                    continue;
                };
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
            if page.len() < 200 {
                break;
            }
        }
        if let Ok(ev) = Event::default()
            .event("status")
            .json_data(api::status(&shared))
            && tx.send(ev).await.is_err()
        {
            return;
        }
        let by_change = tokio::select! {
            _ = tick.tick() => false,
            r = changed.changed() => { if r.is_err() { return; } true }
            r = new_events.changed() => { if r.is_err() { return; } true }
            () = tx.closed() => return,
        };
        if by_change {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
    match ext {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn static_file(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "api" || path.starts_with("api/") {
        return ApiError::new(404, "no such endpoint").into_response();
    }
    let key = if path.is_empty() { "index.html" } else { path };
    match assets::ASSETS.iter().find(|(k, _)| *k == key) {
        Some((k, bytes)) => (
            [(CONTENT_TYPE, content_type(k)), (CACHE_CONTROL, "no-cache")],
            *bytes,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}
