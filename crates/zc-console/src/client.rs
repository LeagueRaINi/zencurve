//! The daemon's HTTP API (docs/api.md), one request per connection with hyper: over its
//! local socket (the machine's console: no pairing, no signatures) or, for development,
//! over TCP (reads only: controls there need a paired device and are refused).

use std::path::PathBuf;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;

/// Reads answer at once; controls wait for the daemon (a cancelled test tears down within
/// seconds, the daemon itself gives up after 120 s).
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(130);
/// Larger answers are refused (an event page of 1000 lines is about 200 KiB).
const MAX_RESPONSE: usize = 8 << 20;

#[derive(Debug, Clone)]
pub enum Target {
    Socket(PathBuf),
    /// `host:port`.
    Tcp(String),
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Socket(p) => write!(f, "{}", p.display()),
            Target::Tcp(a) => write!(f, "http://{a}/"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    /// No connection, or no complete answer.
    Down(String),
    /// The daemon answered with an error: its sentence.
    Refused { status: u16, message: String },
    /// An answer this console cannot read.
    Bad(String),
}

impl Fail {
    /// The endpoint does not exist on this daemon (an older build).
    pub fn missing(&self) -> bool {
        matches!(
            self,
            Fail::Refused {
                status: 404 | 405,
                ..
            }
        )
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Down(e) | Fail::Bad(e) => f.write_str(e),
            Fail::Refused { message, .. } => f.write_str(message),
        }
    }
}

/// One per thread: it owns a single-threaded runtime for its requests.
#[derive(Debug)]
pub struct Client {
    pub target: Target,
    rt: tokio::runtime::Runtime,
}

impl Client {
    pub fn new(target: Target) -> std::io::Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self { target, rt })
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Fail> {
        let body = self.exchange("GET", path, None, READ_TIMEOUT)?;
        serde_json::from_slice(&body).map_err(|e| Fail::Bad(format!("GET {path}: {e}")))
    }

    /// A control request with a JSON body (none when empty).
    pub fn send(&self, method: &str, path: &str, body: &str) -> Result<(), Fail> {
        let body = (!body.is_empty()).then_some(body);
        self.exchange(method, path, body, CONTROL_TIMEOUT).map(drop)
    }

    /// The body of a 2xx answer; any other status is `Refused` with the daemon's sentence.
    fn exchange(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        timeout: Duration,
    ) -> Result<Bytes, Fail> {
        let down = |e: &dyn std::fmt::Display| Fail::Down(e.to_string());
        let mut req = hyper::Request::builder().method(method).uri(path).header(
            hyper::header::HOST,
            match &self.target {
                Target::Socket(_) => "localhost",
                Target::Tcp(a) => a.as_str(),
            },
        );
        if body.is_some() {
            req = req.header(hyper::header::CONTENT_TYPE, "application/json");
        }
        let req = req
            .body(Full::new(Bytes::from(body.unwrap_or_default().to_owned())))
            .map_err(|e| Fail::Bad(format!("{method} {path}: {e}")))?;
        let (status, bytes) = self.rt.block_on(async {
            tokio::time::timeout(timeout, async {
                let resp = match &self.target {
                    Target::Socket(p) => {
                        let io = tokio::net::UnixStream::connect(p)
                            .await
                            .map_err(|e| down(&e))?;
                        round_trip(TokioIo::new(io), req).await
                    }
                    Target::Tcp(a) => {
                        let io = tokio::net::TcpStream::connect(a.as_str())
                            .await
                            .map_err(|e| down(&e))?;
                        round_trip(TokioIo::new(io), req).await
                    }
                };
                resp.map_err(|e| down(&e))
            })
            .await
            .map_err(|_| down(&"no answer in time"))?
        })?;
        if status.is_success() {
            return Ok(bytes);
        }
        let message = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| {
                let text = String::from_utf8_lossy(&bytes).trim().to_owned();
                if text.is_empty() {
                    format!("The daemon answered {status}.")
                } else {
                    text
                }
            });
        Err(Fail::Refused {
            status: status.as_u16(),
            message,
        })
    }
}

async fn round_trip<I>(
    io: I,
    req: hyper::Request<Full<Bytes>>,
) -> Result<(hyper::StatusCode, Bytes), Box<dyn std::error::Error + Send + Sync>>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
    let driver = tokio::spawn(conn);
    let resp = sender.send_request(req).await?;
    let status = resp.status();
    let bytes = Limited::new(resp.into_body(), MAX_RESPONSE)
        .collect()
        .await?
        .to_bytes();
    drop(sender);
    driver.abort();
    Ok((status, bytes))
}
