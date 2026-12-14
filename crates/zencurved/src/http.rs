//! HTTP API (docs/api.md), SSE stream and the embedded web UI.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
    REFERRER_POLICY, RETRY_AFTER, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, patch, post};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use zc_core::{CoreId, UnixMillis};
use zc_store::{SessionId, Store};
use zc_tuner::{ConfigError, CoreAction, Level, Tuner, TunerConfig};

use crate::api;
use crate::auth::{self, PairRequest, Signed};
use crate::shared::{Activity, ApiError, Owner, OwnerMsg, PowerAction, Shared, lock};

mod assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

type AppState = State<Arc<Shared>>;
type ApiResult = Result<Response, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut body = json!({ "error": self.message });
        if let Some(code) = self.code {
            body["code"] = json!(code);
        }
        if let Some(n) = self.last_counter {
            body["last_counter"] = json!(n);
        }
        let mut resp = (status, Json(body)).into_response();
        if let Some(s) = self.retry_after {
            resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(s));
        }
        resp
    }
}

const CSP: &str = "default-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// docs/api.md "Response headers": on every response.
async fn security_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    resp
}

/// How long a control request waits for the orchestrator (a cancelled test tears down
/// within seconds).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// Connections served at once; more wait in the kernel's accept queue (an unauthenticated
/// LAN client must not exhaust the daemon's file descriptors).
const MAX_CONNECTIONS: usize = 96;
/// A client must send each request's headers within this, idle keep-alive included.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections from one address at once: one LAN host cannot take every slot.
const MAX_PER_PEER: usize = 16;
/// Open event streams. They never end by themselves, so they get their own, smaller cap
/// (N2): control requests always find a connection slot.
const MAX_STREAMS: usize = 32;
/// Event streams from one address: below `MAX_PER_PEER`, so that host's own control
/// requests still get through.
const MAX_STREAMS_PER_PEER: usize = 8;
/// What a refused stream is told to wait.
const STREAM_RETRY_S: u64 = 5;

/// The client's address (set per connection).
#[derive(Debug, Clone, Copy)]
struct Peer(IpAddr);

#[derive(Debug, Default)]
struct Slots {
    connections: HashMap<IpAddr, usize>,
    streams: usize,
    peer_streams: HashMap<IpAddr, usize>,
}

static SLOTS: LazyLock<Mutex<Slots>> = LazyLock::new(Mutex::default);

fn release(map: &mut HashMap<IpAddr, usize>, ip: IpAddr) {
    if let Some(n) = map.get_mut(&ip) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            map.remove(&ip);
        }
    }
}

/// One of `MAX_PER_PEER` connections of an address, released on drop.
#[derive(Debug)]
struct ConnectionSlot(IpAddr);

impl ConnectionSlot {
    fn take(ip: IpAddr) -> Option<Self> {
        let mut s = lock(&SLOTS);
        let n = s.connections.entry(ip).or_insert(0);
        if *n >= MAX_PER_PEER {
            return None;
        }
        *n += 1;
        Some(Self(ip))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        release(&mut lock(&SLOTS).connections, self.0);
    }
}

/// An open event stream, released on drop.
#[derive(Debug)]
struct StreamSlot(Option<IpAddr>);

impl StreamSlot {
    fn take(peer: Option<IpAddr>) -> Option<Self> {
        let mut s = lock(&SLOTS);
        let per_peer = peer.map_or(0, |ip| s.peer_streams.get(&ip).copied().unwrap_or(0));
        if s.streams >= MAX_STREAMS || per_peer >= MAX_STREAMS_PER_PEER {
            return None;
        }
        s.streams += 1;
        if let Some(ip) = peer {
            *s.peer_streams.entry(ip).or_insert(0) += 1;
        }
        Some(Self(peer))
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut s = lock(&SLOTS);
        s.streams = s.streams.saturating_sub(1);
        if let Some(ip) = self.0 {
            release(&mut s.peer_streams, ip);
        }
    }
}

/// Serves `app` on `listener`: at most `MAX_CONNECTIONS` at a time, `MAX_PER_PEER` per
/// client address (more are closed at once).
pub async fn serve(listener: tokio::net::TcpListener, app: Router) -> std::io::Result<()> {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok(permit) = Arc::clone(&slots).acquire_owned().await else {
            return Ok(());
        };
        let (stream, ip) = match listener.accept().await {
            Ok((stream, addr)) => (stream, addr.ip()),
            Err(e) => {
                // EMFILE and friends: back off instead of spinning.
                tracing::warn!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(peer_slot) = ConnectionSlot::take(ip) else {
            tracing::debug!("{ip}: {MAX_PER_PEER} connections already, closing");
            continue;
        };
        let app = app.clone();
        let service =
            hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                req.extensions_mut().insert(Peer(ip));
                let mut app = app.clone();
                async move { tower_service::Service::call(&mut app, req.map(Body::new)).await }
            });
        tokio::spawn(async move {
            let _peer_slot = peer_slot;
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
        .route("/api/session/cores/{core}", post(core_action))
        .route("/api/session/options", post(options))
        .route("/api/power", post(power))
        .route("/api/pair", post(pair))
        .route("/api/devices", get(devices))
        .route("/api/devices/pairing", post(register_code))
        .route(
            "/api/devices/{id}",
            patch(rename_device).delete(revoke_device),
        )
        .fallback(static_file)
        .layer(axum::middleware::map_response(security_headers))
        .with_state(shared)
}

fn json_ok(v: impl serde::Serialize) -> ApiResult {
    Ok(Json(v).into_response())
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(500, e.to_string())
}

/// The one auth path of every signed endpoint (docs/api.md, Signed requests): unknown
/// device and stale counter before the body is read, then the signature over the target
/// exactly as received, then the counter on disk. Only then may the caller act.
async fn signed(shared: &Shared, req: Request) -> Result<(Signed, Bytes), ApiError> {
    let (parts, body) = req.into_parts();
    let header = parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let claim = shared.auth.claim(header)?;
    let body = read_body(body).await?;
    let target = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path(), |p| p.as_str());
    let device = shared
        .auth
        .accept(claim, header, parts.method.as_str(), target, &body)?;
    Ok((device, body))
}

/// A narrative line that belongs to no session (pairing, revocation).
fn note(shared: &Shared, message: &str) {
    tracing::info!("{message}");
    let Some(store) = &shared.store else {
        return;
    };
    match lock(store).append_event(None, Level::Info, None, message, UnixMillis::now()) {
        Ok(_) => shared.bump_events(),
        Err(e) => tracing::warn!("logging \"{message}\": {e}"),
    }
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| ApiError::new(400, format!("bad request body: {e}")))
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

async fn session(
    State(shared): AppState,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::new(400, "session id must be a number"))?;
    let core = match q.get("core") {
        None => None,
        Some(c) => Some(CoreId(
            c.trim()
                .parse()
                .map_err(|_| ApiError::new(400, "core must be a number"))?,
        )),
    };
    let detail = store(&shared)?
        .session(SessionId(id))
        .map_err(internal)?
        .ok_or_else(|| ApiError::new(404, format!("no session {id}")))?;
    json_ok(api::session_detail(&shared, detail, core))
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

/// The body, at most `MAX_BODY`.
async fn read_body(body: Body) -> Result<Bytes, ApiError> {
    axum::body::to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| ApiError::new(413, format!("request body larger than {MAX_BODY} bytes")))
}

async fn put_config(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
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

async fn start(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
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

async fn pause(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    // Also catches a test starting right now; consumed when the orchestrator handles it.
    shared.request_cancel();
    command(&shared, Owner::Pause).await
}

async fn resume(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    if running(&shared) {
        return Err(ApiError::new(
            409,
            "the session is not paused or quarantined",
        ));
    }
    command(&shared, Owner::Resume).await
}

async fn stop(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    shared.request_cancel();
    command(&shared, Owner::Stop).await
}

async fn core_action(State(shared): AppState, Path(core): Path<String>, req: Request) -> ApiResult {
    let (by, body) = signed(&shared, req).await?;
    let core = core
        .parse::<u16>()
        .ok()
        .map(CoreId)
        .filter(|c| shared.topo.cores.iter().any(|t| t.id == *c))
        .ok_or_else(|| ApiError::new(404, format!("no core {core}")))?;
    let action: CoreAction = parse_json(&body)?;
    // The test on this core runs on the orchestrator thread: cancel it so the command is
    // read now (the action re-plans it, as pause and resume do).
    let in_test = {
        let view = lock(&shared.view);
        view.activity == Activity::Running
            && view
                .session
                .as_ref()
                .and_then(|s| s.tuner.as_ref())
                .and_then(|t| t.outstanding.as_ref())
                .is_some_and(|r| r.stressed.contains(&core))
    };
    if in_test {
        shared.request_cancel();
    }
    command(
        &shared,
        Owner::Core {
            core,
            action,
            by: by.name,
        },
    )
    .await
}

#[derive(Deserialize)]
struct OptionsBody {
    poweroff_when_done: bool,
}

async fn options(State(shared): AppState, req: Request) -> ApiResult {
    let (by, body) = signed(&shared, req).await?;
    let body: OptionsBody = parse_json(&body)?;
    command(
        &shared,
        Owner::Options {
            poweroff_when_done: body.poweroff_when_done,
            by: by.name,
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PowerBody {
    Reboot,
    Poweroff,
}

#[derive(Deserialize)]
struct PowerRequest {
    action: PowerBody,
}

async fn power(State(shared): AppState, req: Request) -> ApiResult {
    let (by, body) = signed(&shared, req).await?;
    let action = match parse_json::<PowerRequest>(&body)?.action {
        PowerBody::Reboot => PowerAction::Reboot,
        PowerBody::Poweroff => PowerAction::Poweroff,
    };
    if shared.fatal().is_none() && lock(&shared.view).activity == Activity::Starting {
        return Err(ApiError::new(409, "the daemon is still starting"));
    }
    if shared
        .power_busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(ApiError::new(409, "a power action is already under way"));
    }
    // Step 1 pauses a running session: its test ends now.
    shared.request_cancel();
    if !shared.send(OwnerMsg {
        cmd: Owner::Power {
            action,
            by: by.name,
        },
        reply: None,
    }) {
        shared.power_busy.store(false, Ordering::SeqCst);
        return Err(ApiError::new(
            412,
            shared
                .fatal()
                .unwrap_or_else(|| "the orchestrator is gone".into()),
        ));
    }
    Ok((StatusCode::ACCEPTED, Json(json!({}))).into_response())
}

async fn pair(State(shared): AppState, body: Body) -> ApiResult {
    let body = read_body(body).await?;
    let req: PairRequest = parse_json(&body)?;
    let paired = shared.auth.pair(&req, Instant::now())?;
    note(&shared, &format!("Device paired: {}", paired.name));
    if shared.simulate {
        // The console code was used and replaced.
        crate::console::announce(&shared);
    }
    shared.bump();
    json_ok(paired)
}

async fn devices(State(shared): AppState, req: Request) -> ApiResult {
    let (by, _) = signed(&shared, req).await?;
    json_ok(json!({
        "devices": shared.auth.list(&by.device_id),
        "max": auth::MAX_DEVICES,
    }))
}

#[derive(Deserialize)]
struct RenameBody {
    name: String,
}

async fn rename_device(State(shared): AppState, Path(id): Path<String>, req: Request) -> ApiResult {
    let (by, body) = signed(&shared, req).await?;
    let body: RenameBody = parse_json(&body)?;
    json_ok(shared.auth.rename(&id, &body.name, &by.device_id)?)
}

async fn revoke_device(State(shared): AppState, Path(id): Path<String>, req: Request) -> ApiResult {
    let (by, _) = signed(&shared, req).await?;
    let name = shared.auth.revoke(&id)?;
    let message = if id == by.device_id {
        format!("Device {name} unpaired itself")
    } else {
        format!("Device {name} removed by {}", by.name)
    };
    note(&shared, &message);
    shared.bump();
    json_ok(json!({}))
}

#[derive(Deserialize)]
struct WrappedBody {
    wrapped: String,
}

async fn register_code(State(shared): AppState, req: Request) -> ApiResult {
    let (by, body) = signed(&shared, req).await?;
    let body: WrappedBody = parse_json(&body)?;
    let (pairing_id, expires_at) = shared.auth.register(&by, &body.wrapped, Instant::now())?;
    note(
        &shared,
        &format!("{} opened pairing for another device (5 minutes)", by.name),
    );
    json_ok(json!({ "pairing_id": pairing_id, "expires_at": expires_at }))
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

async fn stream(State(shared): AppState, req: Request) -> Response {
    let peer = req.extensions().get::<Peer>().map(|p| p.0);
    let Some(slot) = StreamSlot::take(peer) else {
        // Closed after the answer: a refused stream must not keep holding a connection.
        let mut resp = ApiError::new(503, "too many open event streams")
            .with_retry_after(STREAM_RETRY_S)
            .into_response();
        resp.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
        return resp;
    };
    let last = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok());
    let (tx, rx) = mpsc::channel::<Event>(64);
    tokio::spawn(async move {
        let _slot = slot;
        pump(shared, last, tx).await;
    });
    sse(rx).into_response()
}

fn sse(rx: mpsc::Receiver<Event>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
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

/// docs/api.md "Static files". build.rs embeds only these extensions.
fn content_type(path: &str) -> Option<&'static str> {
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
    Some(match ext {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "webmanifest" => "application/manifest+json",
        _ => return None,
    })
}

async fn static_file(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "api" || path.starts_with("api/") {
        return ApiError::new(404, "no such endpoint").into_response();
    }
    let key = if path.is_empty() { "index.html" } else { path };
    let found = assets::ASSETS
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(k, bytes)| Some((content_type(k)?, *bytes)));
    match found {
        Some((ct, bytes)) => {
            ([(CONTENT_TYPE, ct), (CACHE_CONTROL, "no-cache")], bytes).into_response()
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}
