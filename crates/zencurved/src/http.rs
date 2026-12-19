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
    AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN,
    REFERRER_POLICY, RETRY_AFTER, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, patch, post};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use zc_core::CoreId;
use zc_store::{MachineId, SessionId, Store};
use zc_tuner::{ConfigError, ConfigIssue, CoreAction, Level, Tuner, TunerConfig};

use crate::api;
use crate::auth::{self, PairRequest, Signed};
use crate::shared::{Activity, ApiError, BY, Owner, OwnerMsg, PowerAction, Shared, lock};

pub(crate) mod assets {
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
        if let Some(n) = self.last_counter() {
            body["last_counter"] = json!(n);
        }
        if let Some(c) = self.clock() {
            body["clock"] = json!(c);
        }
        if let Some(errors) = self.errors() {
            body["errors"] = json!(errors);
        }
        let retry_after = self.retry_after();
        let mut resp = (status, Json(body)).into_response();
        if let Some(s) = retry_after {
            resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(s));
        }
        // An unread (stalled or oversized) body leaves the connection out of step: close it.
        if matches!(self.status, 408 | 413) {
            resp.headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
        }
        resp
    }
}

const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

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
/// A client must take some of a response within this (N4): one that asks and never reads
/// loses its connection, event streams included.
pub const WRITE_IDLE: Duration = Duration::from_secs(30);
/// Connections from one address at once. Together with the header, body and write-idle
/// timeouts a silent connection is closed within 30 s, so one address holds at most this
/// many slots, and only with connections it keeps using. Several addresses together can
/// still fill `MAX_CONNECTIONS`: the limits bound the daemon's resources, they are no
/// defence against a LAN that wants the UI unreachable.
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

/// The connection's I/O with a write-idle deadline: a write the peer has not taken any
/// byte of for `idle` fails with `TimedOut`, which ends the connection.
#[derive(Debug)]
struct WriteIdle<S> {
    inner: S,
    idle: Duration,
    /// Runs while a write is pending.
    stalled: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

impl<S> WriteIdle<S> {
    fn watch<T>(
        &mut self,
        cx: &mut std::task::Context<'_>,
        written: std::task::Poll<std::io::Result<T>>,
    ) -> std::task::Poll<std::io::Result<T>> {
        use std::task::Poll;
        if written.is_ready() {
            self.stalled = None;
            return written;
        }
        let idle = self.idle;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(idle)));
        match stalled.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(std::io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WriteIdle<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for WriteIdle<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let written = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        self.watch(cx, written)
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let written = std::pin::Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.watch(cx, written)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let flushed = std::pin::Pin::new(&mut self.inner).poll_flush(cx);
        self.watch(cx, flushed)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Serves `app` on `listener`: at most `MAX_CONNECTIONS` at a time, `MAX_PER_PEER` per
/// client address (more are closed at once). `write_idle`: `WRITE_IDLE`.
pub async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    write_idle: Duration,
) -> std::io::Result<()> {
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
            let io = WriteIdle {
                inner: stream,
                idle: write_idle,
                stalled: None,
            };
            let conn = builder.serve_connection(hyper_util::rt::TokioIo::new(io), service);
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
        .route("/api/machines", get(machines))
        .route("/api/machines/{id}", patch(rename_machine))
        .route("/api/machine", post(answer_machine))
        .route("/api/machine/stock-check", delete(forget_stock_check))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/session/start", post(start))
        .route("/api/session/pause", post(pause))
        .route("/api/session/resume", post(resume))
        .route("/api/session/check-performance", post(check_performance))
        .route("/api/session/validate-again", post(validate_again))
        .route("/api/check", post(start_check).delete(stop_check))
        .route("/api/curve-shaper/check", post(start_shaper_check))
        .route("/api/checks", get(checks))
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
        .route("/api/fans", get(get_fans).put(put_fans))
        .route("/api/fans/{id}/identify", post(identify_fan))
        .route("/api/fans/access", post(fan_access))
        .route("/api/diagnostics", get(diagnostics))
        .route("/api/telemetry", get(telemetry))
        .fallback(static_file)
        .layer(axum::middleware::from_fn_with_state(
            shared.clone(),
            host_check,
        ))
        .layer(axum::middleware::map_response(security_headers))
        .with_state(shared)
}

/// `Host` is an IP literal, the machine's hostname or `<hostname>.local` (a website reached
/// through DNS rebinding names its own host).
fn allowed_host(host: &str, hostname: Option<&str>) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => {
            return v6
                .split(']')
                .next()
                .is_some_and(|a| a.parse::<IpAddr>().is_ok());
        }
        None => match host.rsplit_once(':') {
            Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                name
            }
            Some(_) | None => host,
        },
    };
    name.parse::<IpAddr>().is_ok()
        || hostname.is_some_and(|h| {
            !h.is_empty()
                && (name.eq_ignore_ascii_case(h)
                    || name
                        .strip_suffix(".local")
                        .or_else(|| name.strip_suffix(".LOCAL"))
                        .is_some_and(|n| n.eq_ignore_ascii_case(h)))
        })
}

async fn host_check(
    State(shared): AppState,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    // The local socket is not reachable through DNS rebinding.
    if req.extensions().get::<crate::local::Local>().is_some() {
        return next.run(req).await;
    }
    let host = req
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()));
    if host.is_some_and(|h| allowed_host(h, shared.hostname.as_deref())) {
        return next.run(req).await;
    }
    ApiError::new(
        421,
        "use the address shown on the machine's screen (http://<IP address>/)",
    )
    .into_response()
}

fn json_ok(v: impl serde::Serialize) -> ApiResult {
    Ok(Json(v).into_response())
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(500, e.to_string())
}

/// The one auth path of every signed endpoint (docs/api.md, Signed requests).
async fn signed(shared: &Arc<Shared>, req: Request) -> Result<(Signed, Bytes), ApiError> {
    signed_with(shared, req, true).await
}

/// Unknown device, stale counter and stale clock before the body is read; then the
/// signature over the target exactly as received; then the counter on disk (off the
/// async workers). Only then may the caller act. `durable` false (pause, stop): a counter
/// that cannot be stored is held in memory instead of failing the request.
async fn signed_with(
    shared: &Arc<Shared>,
    req: Request,
    durable: bool,
) -> Result<(Signed, Bytes), ApiError> {
    let (parts, body) = req.into_parts();
    // The machine's own console (crate::local): no pairing, no signature.
    if parts.extensions.get::<crate::local::Local>().is_some() {
        return Ok((Signed::console(), read_body(body).await?));
    }
    let header = parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let claim = shared.auth.claim(header, shared.auth.now_ms())?;
    let body = read_body(body).await?;
    let target = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path(), |p| p.as_str())
        .to_owned();
    let method = parts.method.as_str().to_owned();
    let (s, b) = (Arc::clone(shared), body.clone());
    let device =
        tokio::task::spawn_blocking(move || s.auth.accept(claim, &method, &target, &b, durable))
            .await
            .map_err(internal)??;
    Ok((device, body))
}

/// A narrative line that belongs to no session.
fn note(shared: &Shared, message: &str) {
    shared.log_event(Level::Info, message);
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
    // Without the parameter: the session's own benchmark margin, so that what is
    // recommended by default is what the tuned benchmark was measured at.
    let asked: Option<u32> = match q.contains_key("margin") {
        true => Some(parse_query(&q, "margin", 0)?),
        false => None,
    };
    if asked.is_some_and(|m| m > 10) {
        return Err(ApiError::new(400, "margin must be 0-10"));
    }
    if q.contains_key("session") {
        // Any stored session, of any machine (history).
        let id: i64 = parse_query(&q, "session", 0)?;
        let (stored, failures) = {
            let store = store(&shared)?;
            let stored = store
                .session_results(SessionId(id))
                .map_err(internal)?
                .ok_or_else(|| ApiError::new(404, format!("no session {id}")))?;
            let failures = check_failures(&store, stored.summary.machine)?;
            (stored, failures)
        };
        let results = stored.results.ok_or_else(|| {
            ApiError::new(404, format!("session {id}: its saved state cannot be read"))
        })?;
        let against = api::Against {
            failures: &failures,
            since: stored.summary.created_at,
            direction: stored.direction,
            machine: stored.summary.machine,
            bios: &stored.summary.bios_version,
            max_positive: stored.max_positive_offset,
        };
        return json_ok(api::stored_results(
            id,
            stored.summary.machine,
            results,
            &stored.baselines,
            asked.unwrap_or(stored.default_margin),
            Some(against),
        ));
    }
    // This machine's latest: the loaded session.
    let view = lock(&shared.view).clone();
    let results = view
        .session
        .and_then(|s| api::results(&s, asked.unwrap_or(s.default_margin)))
        .ok_or_else(|| ApiError::new(404, "no session"))?;
    json_ok(results)
}

/// `machine`'s test-run failures: a session value one of them failed is not final.
fn check_failures(
    store: &Store,
    machine: MachineId,
) -> Result<Vec<(CoreId, crate::check::Contradiction)>, ApiError> {
    Ok(store
        .checks(machine, usize::MAX)
        .map_err(internal)?
        .iter()
        .flat_map(crate::check::failures)
        .collect())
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

async fn sessions(State(shared): AppState, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let machine = if q.contains_key("machine") {
        Some(MachineId(parse_query(&q, "machine", 0)?))
    } else {
        None
    };
    let store = store(&shared)?;
    let list = store.sessions(machine).map_err(internal)?;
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
    // (0: every test, for a whole session's marks.)
    let limit = match parse_query(&q, "limit", 200_usize)? {
        0 => usize::MAX,
        n => n,
    };
    let (detail, failures) = {
        let store = store(&shared)?;
        let detail = store
            .session(SessionId(id))
            .map_err(internal)?
            .ok_or_else(|| ApiError::new(404, format!("no session {id}")))?;
        let failures = check_failures(&store, detail.summary.machine)?;
        (detail, failures)
    };
    json_ok(api::session_detail(&shared, detail, core, limit, &failures))
}

async fn system(State(shared): AppState) -> ApiResult {
    json_ok(api::system(&shared))
}

async fn machines(State(shared): AppState) -> ApiResult {
    let current = shared.profile().map(|p| p.id);
    let list = store(&shared)?.machines().map_err(internal)?;
    let rows: Vec<Value> = list.iter().map(|m| api::machine_json(m, current)).collect();
    json_ok(json!({ "machines": rows }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineName {
    name: Option<String>,
}

async fn rename_machine(
    State(shared): AppState,
    Path(id): Path<String>,
    req: Request,
) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let id = MachineId(
        id.parse()
            .map_err(|_| ApiError::new(400, "machine id must be a number"))?,
    );
    let body: MachineName = parse_json(&body)?;
    let name = body
        .name
        .as_deref()
        .map(|n| auth::valid_name(n, 40))
        .transpose()?;
    let current = shared.profile().map(|p| p.id);
    let mut store = store(&shared)?;
    store.rename_machine(id, name.as_deref()).map_err(|e| {
        if matches!(e, zc_store::StoreError::UnknownMachine(_)) {
            ApiError::new(404, format!("no machine {}", id.0))
        } else {
            internal(e)
        }
    })?;
    let row = store
        .machine(id)
        .map_err(internal)?
        .ok_or_else(|| ApiError::new(404, format!("no machine {}", id.0)))?;
    drop(store);
    shared.bump();
    json_ok(api::machine_json(&row, current))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineAnswer {
    cpu: zc_store::CpuAnswer,
}

async fn answer_machine(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let body: MachineAnswer = parse_json(&body)?;
    // Answered here too: a running test holds the orchestrator for its duration.
    if !shared.profile().is_some_and(|p| p.undecided) {
        return Err(ApiError::new(409, "nothing is undecided"));
    }
    command(&shared, Owner::Machine(body.cpu)).await
}

/// `DELETE /api/machine/stock-check`: the next session checks this machine at stock
/// again. On the HTTP side's store connection: the orchestrator may be in a test.
async fn forget_stock_check(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    let profile = shared.profile().ok_or_else(|| {
        ApiError::new(
            412,
            shared
                .fatal()
                .unwrap_or_else(|| "no machine profile".into()),
        )
    })?;
    // Forgotten now, it would be back the moment that check passes. (Paused before it
    // passed, with nothing on record: nothing to forget, and nothing to refuse.)
    let owed = lock(&shared.view).session.as_ref().is_some_and(|s| {
        let running = s
            .tuner
            .as_ref()
            .is_some_and(|t| t.phase == zc_tuner::SessionPhase::Preflight);
        s.stock_check_owed && (running || lock(&shared.stock_check).is_some())
    });
    if owed {
        return Err(ApiError::new(
            409,
            "This session is still in its stock check, and the result is kept when it passes. Stop the session first, or ask again once the check has passed.",
        ));
    }
    store(&shared)?
        .clear_stock_check(profile.id)
        .map_err(internal)?;
    let had = lock(&shared.stock_check).take().is_some();
    if had {
        note(
            &shared,
            &format!("The stock check will run again with the next session (asked by {BY})."),
        );
    }
    shared.bump();
    json_ok(json!({}))
}

async fn get_config(State(shared): AppState) -> ApiResult {
    let config = lock(&shared.next_config).clone();
    json_ok(json!({ "config": config, "defaults": TunerConfig::default() }))
}

/// Every reason `cfg` would not start a session on this machine.
fn config_errors(shared: &Shared, cfg: &TunerConfig) -> Vec<ConfigIssue> {
    match shared.co_range {
        Some((lo, hi)) if !shared.topo.cores.is_empty() => {
            match Tuner::new(cfg.clone(), &shared.topo, lo..=hi, BTreeMap::new(), None) {
                Ok(_) => Vec::new(),
                Err(ConfigError::Invalid(errors)) => errors,
            }
        }
        Some(_) | None => cfg.validate(),
    }
}

fn invalid_config(errors: Vec<ConfigIssue>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "invalid config", "errors": errors })),
    )
        .into_response()
}

/// Largest accepted request body (a TunerConfig is a few KiB).
const MAX_BODY: usize = 64 << 10;
/// A body must be complete within this (a stalled one must not pin a connection).
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// The body, at most `MAX_BODY`, within `BODY_TIMEOUT`.
async fn read_body(body: Body) -> Result<Bytes, ApiError> {
    match tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, MAX_BODY)).await {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(_)) => Err(ApiError::new(
            413,
            format!("request body larger than {MAX_BODY} bytes"),
        )),
        Err(_) => Err(ApiError::new(
            408,
            "the request body did not arrive within 10 s",
        )),
    }
}

async fn put_config(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let text = std::str::from_utf8(&body).map_err(|_| ApiError::new(400, "body is not UTF-8"))?;
    if !matches!(serde_json::from_str::<Value>(text), Ok(Value::Object(_))) {
        return Ok(invalid_config(vec![ConfigIssue::general(
            "The body must be a JSON object.",
        )]));
    }
    let (cfg, warnings) = TunerConfig::from_json(text);
    let errors = config_errors(&shared, &cfg);
    if !errors.is_empty() {
        return Ok(invalid_config(errors));
    }
    let dir = shared.profile().map(|p| p.dir).ok_or_else(|| {
        ApiError::new(
            412,
            "no machine profile (the data store cannot be used): the config cannot be kept",
        )
    })?;
    crate::save_config(&dir, &cfg).map_err(internal)?;
    *lock(&shared.next_config) = cfg.clone();
    json_ok(json!({ "config": cfg, "warnings": warnings }))
}

/// Sends `cmd` to the orchestrator and waits for its answer.
async fn command(shared: &Shared, cmd: Owner) -> ApiResult {
    // A test run's step holds the orchestrator for minutes: refuse here, at once, what it
    // would refuse anyway.
    if !matches!(
        cmd,
        Owner::StopCheck | Owner::Power { .. } | Owner::FanStall { .. }
    ) && let Err(refused) = refuse_while_checking(shared)
    {
        // A cancel asked for on its behalf is nobody's now (the orchestrator, which
        // consumes it, never sees the command): left set, it would cancel the next test.
        if matches!(cmd, Owner::Pause | Owner::Stop | Owner::Core { .. }) {
            lock(&shared.cancel).requested = false;
        }
        return Err(refused);
    }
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

fn refuse_while_checking(shared: &Shared) -> Result<(), ApiError> {
    if lock(&shared.check).running() {
        return Err(ApiError::new(409, crate::shared::CHECK_RUNS));
    }
    Ok(())
}

/// `POST /api/check`: the owner's own test run (`check.rs`).
async fn start_check(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let ask = crate::check::parse(&body, &shared.topo, shared.co_range)?;
    refuse_while_checking(&shared)?;
    // A test runs on the orchestrator thread: answer without waiting for it.
    if running(&shared) {
        return Err(ApiError::new(
            409,
            "A tuning session is active (running, waiting, paused or quarantined): stop it, or let it complete, first.",
        ));
    }
    command(&shared, Owner::Check(ask)).await
}

/// `POST /api/curve-shaper/check`: the Curve Shaper check again (a test run, `check.rs`).
async fn start_shaper_check(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    refuse_while_checking(&shared)?;
    if running(&shared) {
        return Err(ApiError::new(
            409,
            "A tuning session is active (running, waiting, paused or quarantined): stop it, or let it complete, first.",
        ));
    }
    command(&shared, Owner::Check(crate::check::Ask::CurveShaper)).await
}

/// How long `GET /api/checks` reuses what every core held: an open endpoint must not let
/// LAN clients keep the SMU busy against the daemon's own offset writes.
const CURRENT_FOR: Duration = Duration::from_secs(1);

/// Every core's offset now (`None`: unreadable), read through the SMU at most once per
/// `CURRENT_FOR` and after every write, one read at a time: requests meanwhile get the
/// last one.
async fn current_offsets(shared: &Arc<Shared>) -> Result<Option<BTreeMap<CoreId, i32>>, ApiError> {
    let mut cached = shared.co_current.lock().await;
    let writes = crate::platform::co_writes();
    if let Some((at, read_after, current)) = &*cached
        && at.elapsed() < CURRENT_FOR
        && *read_after == writes
    {
        return Ok(current.clone());
    }
    // (A transaction with the SMU per core: off the async workers.)
    let reader = Arc::clone(shared);
    let current = tokio::task::spawn_blocking(move || {
        let co = reader.co.as_ref()?;
        crate::platform::read_all(co.0.as_ref(), &reader.topo)
            .ok()
            .map(|v| v.into_iter().collect::<BTreeMap<CoreId, i32>>())
    })
    .await
    .map_err(internal)?;
    *cached = Some((Instant::now(), writes, current.clone()));
    Ok(current)
}

/// `DELETE /api/check`: the running step ends now, every core gets its value from before.
async fn stop_check(State(shared): AppState, req: Request) -> ApiResult {
    signed_with(&shared, req, false).await?;
    {
        let mut check = lock(&shared.check);
        if !check.running() {
            return Err(ApiError::new(409, "No test run is under way."));
        }
        check.stop = Some("Stopped by the owner.".into());
    }
    shared.request_cancel();
    let reply = command(&shared, Owner::StopCheck).await;
    persist_after(&shared);
    reply
}

/// `GET /api/checks?limit=20`: this machine's test runs, newest first, and what every
/// core holds now.
async fn checks(State(shared): AppState, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    let limit = parse_query(&q, "limit", 20_usize)?.clamp(1, 100);
    // (Every run, for the FFT sizes Prime95 went through on this machine.)
    let all = match shared.profile() {
        Some(p) => store(&shared)?.checks(p.id, usize::MAX).map_err(internal)?,
        None => Vec::new(),
    };
    let sizes = crate::check::fft_sizes_seen(&all);
    let list = &all[..all.len().min(limit)];
    let current = current_offsets(&shared).await?;
    // (How long a recheck takes, for the UI to say so.)
    let presets = json!({
        "recheck": {
            "alone_minutes": crate::check::RECHECK_ALONE_MINUTES,
            "pair_minutes": crate::check::RECHECK_PAIR_MINUTES,
            "together_minutes": crate::check::RECHECK_TOGETHER_MINUTES,
            "control_minutes": crate::check::RECHECK_CONTROL_MINUTES,
            "full_pass_minutes": crate::check::RECHECK_FULL_PASS_MINUTES,
            "full_pass_cap_minutes": crate::check::recheck_full_pass_cap_minutes(),
        },
        "curve_shaper": {
            "phase_seconds": crate::check::SHAPER_PHASE_SECONDS,
            "offset": crate::check::SHAPER_OFFSET,
        },
    });
    let ranges: serde_json::Map<String, serde_json::Value> = crate::check::FFT_PRESETS
        .into_iter()
        .map(|p| {
            let (lo, hi) = zc_stress::backend::mprime::fft_range(p);
            (
                json!(p).as_str().unwrap_or_default().to_owned(),
                json!([lo, hi]),
            )
        })
        .collect();
    let limits = json!({
        // (A step that runs until one full pass stops at this at the latest per minute
        // per FFT size, unless its minutes or its nominal pass say longer.)
        "full_pass_cap_minutes": crate::check::FULL_PASS_CAP_MINUTES,
        "torture_minutes": { "min": 1, "max": crate::check::MAX_TORTURE_MINUTES },
        "fft_range_k": ranges,
        "fft_sizes_seen": sizes,
        "pass_minutes": crate::check::pass_lengths(),
    });
    json_ok(json!({ "current": current, "checks": list, "presets": presets, "limits": limits }))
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
    signed_with(&shared, req, false).await?;
    // (Not a test run's test: that one is stopped by `DELETE /api/check`.)
    refuse_while_checking(&shared)?;
    // Also catches a test starting right now; consumed when the orchestrator handles it.
    shared.request_cancel();
    let reply = command(&shared, Owner::Pause).await;
    persist_after(&shared);
    reply
}

/// Pause and stop acted with the counter in memory: now it goes to disk, best effort,
/// off the async workers (a hanging stick must not hold them up).
fn persist_after(shared: &Arc<Shared>) {
    let s = Arc::clone(shared);
    tokio::task::spawn_blocking(move || {
        if let Err(e) = s.auth.persist() {
            tracing::error!("the request counter could not be stored: {}", e.message);
        }
    });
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

async fn check_performance(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    // A test runs on the orchestrator thread: answer without waiting for it.
    if running(&shared) {
        return Err(ApiError::new(409, crate::shared::CHECK_NEEDS_COMPLETE));
    }
    command(&shared, Owner::CheckPerformance).await
}

async fn validate_again(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    // A test runs on the orchestrator thread: answer without waiting for it.
    if running(&shared) {
        return Err(ApiError::new(
            409,
            "The session is still open (running, waiting, paused or quarantined): stop it first.",
        ));
    }
    command(&shared, Owner::ValidateAgain).await
}

async fn stop(State(shared): AppState, req: Request) -> ApiResult {
    signed_with(&shared, req, false).await?;
    refuse_while_checking(&shared)?;
    shared.request_cancel();
    let reply = command(&shared, Owner::Stop).await;
    persist_after(&shared);
    reply
}

async fn core_action(State(shared): AppState, Path(core): Path<String>, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let core = core
        .parse::<u16>()
        .ok()
        .map(CoreId)
        .filter(|c| shared.topo.cores.iter().any(|t| t.id == *c))
        .ok_or_else(|| ApiError::new(404, format!("no core {core}")))?;
    let action: CoreAction = parse_json(&body)?;
    // N8: the test runs on the orchestrator thread. If the tuner says it involves this
    // core, cancel it so the command is read now (the action re-plans it). Registering
    // the core first lets the orchestrator cancel a test that starts right now itself.
    refuse_while_checking(&shared)?;
    lock(&shared.core_requests).push(core);
    if lock(&shared.view).involved.contains(&core) {
        shared.request_cancel();
    }
    command(&shared, Owner::Core { core, action }).await
}

#[derive(Deserialize)]
struct OptionsBody {
    poweroff_when_done: bool,
}

async fn options(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let body: OptionsBody = parse_json(&body)?;
    command(
        &shared,
        Owner::Options {
            poweroff_when_done: body.poweroff_when_done,
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PowerBody {
    Reboot,
    Poweroff,
    Firmware,
}

#[derive(Deserialize)]
struct PowerRequest {
    action: PowerBody,
}

async fn power(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let action = match parse_json::<PowerRequest>(&body)?.action {
        PowerBody::Reboot => PowerAction::Reboot,
        PowerBody::Poweroff => PowerAction::Poweroff,
        PowerBody::Firmware => PowerAction::Firmware,
    };
    if action == PowerAction::Firmware && !shared.firmware_setup {
        return Err(ApiError::new(
            409,
            "This PC's firmware cannot be asked to open its setup at the next start.",
        ));
    }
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
    // Step 0 stops a test run, step 1 pauses a running session: its test ends now.
    {
        let mut check = lock(&shared.check);
        if check.running() {
            check.stop = Some(format!(
                "Stopped for the {} requested from {BY}.",
                action.noun()
            ));
        }
    }
    shared.request_cancel();
    // The orchestrator, or without a store the keeper thread, runs it.
    if !shared.send(OwnerMsg {
        cmd: Owner::Power { action },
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

/// `Origin`, when sent, must name this host (no other website may pair).
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
    let host = headers.get(HOST).and_then(|h| h.to_str().ok());
    let named = origin.to_str().ok().and_then(|o| {
        o.strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"))
    });
    matches!((named, host), (Some(o), Some(h)) if o.eq_ignore_ascii_case(h))
}

async fn pair(State(shared): AppState, req: Request) -> ApiResult {
    let json = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(ApiError::new(415, "Content-Type must be application/json"));
    }
    if !same_origin(req.headers()) {
        return Err(ApiError::new(
            403,
            "pairing from another website is not allowed",
        ));
    }
    let body = read_body(req.into_body()).await?;
    let req: PairRequest = parse_json(&body)?;
    let s = Arc::clone(&shared);
    let paired = tokio::task::spawn_blocking(move || s.auth.pair(&req, Instant::now()))
        .await
        .map_err(internal)??;
    note(&shared, "A new device was paired.");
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
    let s = Arc::clone(&shared);
    let row = tokio::task::spawn_blocking(move || s.auth.rename(&id, &body.name, &by.device_id))
        .await
        .map_err(internal)??;
    json_ok(row)
}

async fn revoke_device(State(shared): AppState, Path(id): Path<String>, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    let s = Arc::clone(&shared);
    tokio::task::spawn_blocking(move || s.auth.revoke(&id))
        .await
        .map_err(internal)??;
    note(&shared, "A paired device was removed.");
    shared.bump();
    json_ok(json!({}))
}

async fn get_fans(State(shared): AppState) -> ApiResult {
    json_ok(shared.fans.view())
}

async fn put_fans(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let put: crate::fans::Put = parse_json(&body)?;
    for line in shared.fans.put(&put)? {
        note(&shared, &format!("{line} (from {BY})."));
    }
    shared.bump();
    json_ok(shared.fans.view())
}

async fn identify_fan(State(shared): AppState, Path(id): Path<String>, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    let name = shared.fans.identify(&id)?;
    note(
        &shared,
        &format!("{name}: identify, 100 % for 8 s (from {BY})."),
    );
    Ok((StatusCode::ACCEPTED, Json(json!({}))).into_response())
}

#[derive(Deserialize)]
struct AccessBody {
    allow: bool,
}

async fn fan_access(State(shared): AppState, req: Request) -> ApiResult {
    let (_, body) = signed(&shared, req).await?;
    let body: AccessBody = parse_json(&body)?;
    let s = Arc::clone(&shared);
    let access = tokio::task::spawn_blocking(move || s.fans.set_access(body.allow))
        .await
        .map_err(internal)??;
    note(
        &shared,
        &format!(
            "Fan control firmware access {} for the next boots (from {BY}).",
            if access.allowed { "allowed" } else { "denied" }
        ),
    );
    json_ok(access)
}

/// The diagnostics text must be there within this; its parts have deadlines of their own.
const DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(90);

/// The telemetry history (docs/api.md, GET /api/telemetry).
async fn telemetry(State(shared): AppState, Query(q): Query<HashMap<String, String>>) -> ApiResult {
    use crate::telemetry_history::{DEFAULT_POINTS, MAX_POINTS, millis};
    let to: i64 = parse_query(&q, "to", millis(zc_core::UnixMillis::now()))?;
    let from: i64 = parse_query(&q, "from", to.saturating_sub(10 * 60 * 1000))?;
    let points: usize = parse_query(&q, "points", DEFAULT_POINTS)?;
    if from > to {
        return Err(ApiError::new(400, "from must not be after to"));
    }
    if points == 0 {
        return Err(ApiError::new(400, "points must be at least 1"));
    }
    let Some(turn) = crate::telemetry_history::QueryTurn::take() else {
        return Err(
            ApiError::new(503, "The telemetry history is answering another request.")
                .with_retry_after(1),
        );
    };
    let s = shared.clone();
    let answer = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        s.history.query(from, to, points.min(MAX_POINTS))
    })
    .await
    .map_err(internal)?;
    json_ok(answer)
}

/// `GET /api/diagnostics`: signed, because the journal and the probe name hardware and
/// what happened on this PC. Built on a blocking worker, one at a time.
async fn diagnostics(State(shared): AppState, req: Request) -> ApiResult {
    signed(&shared, req).await?;
    let Some(turn) = crate::diagnostics::Turn::take() else {
        return Err(
            ApiError::new(503, "Diagnostics are already being collected.")
                .with_retry_after(STREAM_RETRY_S),
        );
    };
    let s = Arc::clone(&shared);
    // (A worker that outlives the deadline keeps its turn until it ends.)
    let job = tokio::task::spawn_blocking(move || crate::diagnostics::build(&s, &turn));
    match tokio::time::timeout(DIAGNOSTICS_TIMEOUT, job).await {
        Ok(Ok(text)) => Ok((
            [
                (CONTENT_TYPE, "text/plain; charset=utf-8"),
                (CACHE_CONTROL, "no-store"),
            ],
            text,
        )
            .into_response()),
        Ok(Err(e)) => Err(internal(e)),
        Err(_) => Err(ApiError::new(
            500,
            "Diagnostics were not collected in time; try again in a minute.",
        )),
    }
}

#[derive(Deserialize)]
struct WrappedBody {
    wrapped: String,
}

async fn register_code(State(shared): AppState, req: Request) -> ApiResult {
    let (by, body) = signed(&shared, req).await?;
    let body: WrappedBody = parse_json(&body)?;
    let (pairing_id, expires_at) = shared.auth.register(&by, &body.wrapped, Instant::now())?;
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
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    /// N4: a client that asks for a large response and never reads it is disconnected
    /// once nothing was taken for the write-idle time (30 s; shortened here), instead of
    /// holding its connection for as long as it likes.
    #[test]
    fn a_client_that_reads_nothing_of_a_response_is_disconnected() {
        // Far more than the socket buffers of both ends hold.
        const BODY: usize = 32 << 20;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/big", get(|| async { vec![0u8; BODY] }));
        rt.spawn(serve(listener, app, Duration::from_millis(500)));

        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client
            .write_all(b"GET /big HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        // Only now the client looks: what the kernel had buffered, then the end.
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut got = 0;
        let mut buf = vec![0u8; 1 << 16];
        let closed = loop {
            match client.read(&mut buf) {
                Ok(0) => break true,
                Ok(n) => got += n,
                Err(e) => break e.kind() == std::io::ErrorKind::ConnectionReset,
            }
        };
        assert!(closed, "the connection is still open after {got} bytes");
        assert!(got < BODY, "the whole response was still delivered");
    }
}
