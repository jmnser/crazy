//! The management HTTP server: status page, JSON API, logs, updates and metrics.
//!
//! Every request needs the access token, as `Authorization: Bearer <token>` or as the password
//! of HTTP Basic auth, so browsers can use the status page. The exception is pairing, which
//! sets the token of a device that has none.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State as AxumState};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use base64::Engine as _;
use crazy_core::api::{PairRequest, Status, UpdateResponse};
use http_body_util::BodyExt as _;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::logbuf;
use crate::pairing::{self, PairError};
use crate::shutdown::Kind;
use crate::state::State;
use crate::supervisor::Control;
use crate::update::{self, UpdateError};

type AppState = Arc<State>;

/// Serves the API until the process ends. Bind errors are retried, since the address may
/// only become available after DHCP.
pub(crate) async fn serve(state: AppState) {
    let addr = state.config.http.listen;
    let app = router(state);
    loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                info!("HTTP API on {addr}");
                let service = app
                    .clone()
                    .into_make_service_with_connect_info::<std::net::SocketAddr>();
                if let Err(e) = axum::serve(listener, service).await {
                    warn!("HTTP server: {e}");
                }
            }
            Err(e) => warn!("bind {addr}: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/status", get(status))
        .route("/api/logs", get(init_logs))
        .route("/api/services/{name}/logs", get(service_logs))
        .route("/api/services/{name}/{action}", post(control))
        .route(
            "/api/update",
            put(upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/update/activate", post(activate))
        .route("/api/reboot", post(reboot))
        .route("/api/poweroff", post(poweroff))
        .route("/metrics", get(metrics))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .route("/api/pair", post(pair).layer(DefaultBodyLimit::max(256)))
        .with_state(state)
}

async fn auth(AxumState(state): AxumState<AppState>, request: Request, next: Next) -> Response {
    let safe = matches!(*request.method(), Method::GET | Method::HEAD);
    if !safe && cross_origin(request.headers()) {
        return (StatusCode::FORBIDDEN, "cross-origin request refused\n").into_response();
    }
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(token_from_header);
    if token.is_some_and(|t| token_matches(&t, &state.token_sha256())) {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"crazyOS\", charset=\"UTF-8\"",
        )],
        "missing or wrong access token\n",
    )
        .into_response()
}

async fn pair(
    AxumState(state): AxumState<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    axum::Json(request): axum::Json<PairRequest>,
) -> Response {
    if cross_origin(&headers) {
        return (StatusCode::FORBIDDEN, "cross-origin request refused\n").into_response();
    }
    match pairing::pair(&state, peer.ip(), &request.code, &request.token_sha256) {
        Ok(()) => (StatusCode::OK, "paired\n").into_response(),
        Err(PairError::Paired) => (
            StatusCode::CONFLICT,
            "the device already has an access token\n",
        )
            .into_response(),
        Err(PairError::BadHash) => (
            StatusCode::BAD_REQUEST,
            "token_sha256 must be 64 hex digits\n",
        )
            .into_response(),
        Err(PairError::WrongCode) => {
            (StatusCode::FORBIDDEN, "wrong pairing code\n").into_response()
        }
        Err(PairError::TooSoon) => (
            StatusCode::TOO_MANY_REQUESTS,
            "wait after a wrong pairing code, usually at most a minute\n",
        )
            .into_response(),
    }
}

/// Whether a request comes from another site's page. Browsers resend cached Basic credentials
/// with forms that other sites submit, so state-changing requests must come from this origin.
fn cross_origin(headers: &HeaderMap) -> bool {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(site) = header("sec-fetch-site") {
        return !matches!(site, "same-origin" | "none");
    }
    match (header("origin"), header("host")) {
        (Some(origin), Some(host)) => origin.split_once("://").map(|(_, h)| h) != Some(host),
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Extracts the token from a Bearer or Basic `Authorization` header. The scheme name is
/// case-insensitive (RFC 9110).
fn token_from_header(value: &str) -> Option<String> {
    let (scheme, credentials) = value.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        return Some(credentials.trim().to_owned());
    }
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(credentials.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    text.split_once(':')
        .map(|(_, password)| password.to_owned())
}

/// Compares the token's hash in constant time.
fn token_matches(token: &str, expected_hex: &str) -> bool {
    let Ok(expected) = hex::decode(expected_hex) else {
        return false;
    };
    let actual = Sha256::digest(token.as_bytes());
    expected.len() == actual.len()
        && expected
            .iter()
            .zip(actual.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn snapshot(state: &State) -> Status {
    let boot = state.boot().clone();
    Status {
        hostname: state.hostname.clone(),
        board: state.config.board,
        version: state.config.version.clone(),
        kernel: nix::sys::utsname::uname()
            .map_or_default(|u| u.release().to_string_lossy().into_owned()),
        uptime_secs: state.started.elapsed().as_secs(),
        slot: boot.slot,
        trial: boot.trial,
        last_failed: boot.last_failed,
        addresses: state.addresses(),
        clock_synced: state.clock_synced(),
        services: state.services.iter().map(|s| s.status()).collect(),
    }
}

async fn status(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    axum::Json(snapshot(&state))
}

async fn init_logs(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    logbuf::text(&state.init_log)
}

async fn service_logs(AxumState(state): AxumState<AppState>, Path(name): Path<String>) -> Response {
    match state.service(&name) {
        Some(s) => logbuf::text(&s.log).into_response(),
        None => (StatusCode::NOT_FOUND, "no such service\n").into_response(),
    }
}

async fn control(
    AxumState(state): AxumState<AppState>,
    Path((name, action)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(service) = state.service(&name) else {
        return (StatusCode::NOT_FOUND, "no such service\n").into_response();
    };
    let control = match action.as_str() {
        "start" => Control::Start,
        "stop" => Control::Stop,
        "restart" => Control::Restart,
        _ => return (StatusCode::NOT_FOUND, "unknown action\n").into_response(),
    };
    info!("{action} {name} requested over HTTP");
    service.send(control);
    back_to_page(&headers, "ok\n")
}

/// Sends HTML form posts back to the status page and answers API clients with `body`.
fn back_to_page(headers: &HeaderMap, body: &'static str) -> Response {
    let from_form = headers.get(header::CONTENT_TYPE).is_some_and(|v| {
        v.as_bytes()
            .starts_with(b"application/x-www-form-urlencoded")
    });
    if from_form {
        Redirect::to("/").into_response()
    } else {
        body.into_response()
    }
}

fn update_error(e: UpdateError) -> Response {
    let (code, msg) = match e {
        UpdateError::Conflict(m) => (StatusCode::CONFLICT, m),
        UpdateError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
        UpdateError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
    };
    warn!("update failed: {msg}");
    (code, format!("{msg}\n")).into_response()
}

async fn upload(AxumState(state): AxumState<AppState>, headers: HeaderMap, body: Body) -> Response {
    let Some(sha256) = headers
        .get(crazy_core::HEADER_SHA256)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    else {
        return (StatusCode::BAD_REQUEST, "missing x-crazy-sha256 header\n").into_response();
    };
    let target = match update::target_slot(&state) {
        Ok(t) => t,
        Err(e) => return update_error(e),
    };
    info!("receiving update for slot {target}");

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    let worker_state = state.clone();
    let worker = tokio::task::spawn_blocking(move || {
        update::install(&worker_state, target, ChannelReader::new(rx), &sha256)
    });
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let item = match frame {
            Ok(frame) => match frame.into_data() {
                Ok(data) => Ok(data),
                Err(_) => continue,
            },
            Err(e) => Err(std::io::Error::other(e.to_string())),
        };
        let failed = item.is_err();
        if tx.send(item).await.is_err() || failed {
            break;
        }
    }
    drop(tx);
    match worker.await {
        Ok(Ok(_)) => axum::Json(UpdateResponse { slot: target }).into_response(),
        Ok(Err(e)) => update_error(e),
        Err(e) => update_error(UpdateError::Internal(format!("install task: {e}"))),
    }
}

/// Adapts a channel of body chunks to a blocking [`std::io::Read`].
struct ChannelReader {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    chunk: Bytes,
}

impl ChannelReader {
    const fn new(rx: mpsc::Receiver<Result<Bytes, std::io::Error>>) -> Self {
        Self {
            rx,
            chunk: Bytes::new(),
        }
    }
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.chunk.is_empty() {
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => self.chunk = chunk,
                Some(Err(e)) => return Err(e),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk.split_to(n));
        Ok(n)
    }
}

async fn activate(AxumState(state): AxumState<AppState>) -> Response {
    let result = tokio::task::spawn_blocking(move || update::activate(&state)).await;
    match result {
        Ok(Ok(slot)) => axum::Json(UpdateResponse { slot }).into_response(),
        Ok(Err(e)) => update_error(e),
        Err(e) => update_error(UpdateError::Internal(e.to_string())),
    }
}

async fn reboot(AxumState(state): AxumState<AppState>, headers: HeaderMap) -> Response {
    schedule_shutdown(state, Kind::Reboot);
    back_to_page(&headers, "rebooting\n")
}

async fn poweroff(AxumState(state): AxumState<AppState>, headers: HeaderMap) -> Response {
    schedule_shutdown(state, Kind::PowerOff);
    back_to_page(&headers, "powering off\n")
}

/// Shuts down after a short delay, so the response still reaches the client.
fn schedule_shutdown(state: AppState, kind: Kind) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        crate::shutdown::shutdown(&state, kind).await;
    });
}

async fn metrics(AxumState(state): AxumState<AppState>) -> impl IntoResponse {
    let status = snapshot(&state);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# TYPE crazy_uptime_seconds gauge\ncrazy_uptime_seconds {}",
        status.uptime_secs
    );
    let _ = writeln!(
        out,
        "# TYPE crazy_trial gauge\ncrazy_trial {}",
        u8::from(status.trial)
    );
    let _ = writeln!(
        out,
        "# TYPE crazy_clock_synced gauge\ncrazy_clock_synced {}",
        u8::from(status.clock_synced)
    );
    let _ = writeln!(out, "# TYPE crazy_service_up gauge");
    for s in &status.services {
        let up = u8::from(s.state == crazy_core::api::ServiceState::Running);
        let _ = writeln!(out, "crazy_service_up{{service=\"{}\"}} {up}", s.name);
    }
    let _ = writeln!(out, "# TYPE crazy_service_restarts_total counter");
    for s in &status.services {
        let _ = writeln!(
            out,
            "crazy_service_restarts_total{{service=\"{}\"}} {}",
            s.name, s.restarts
        );
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out)
}

async fn index(AxumState(state): AxumState<AppState>) -> Html<String> {
    Html(render_index(&snapshot(&state)))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_index(status: &Status) -> String {
    let mut rows = String::new();
    for s in &status.services {
        let name = escape(&s.name);
        let _ = write!(
            rows,
            "<tr><td><a href=\"/api/services/{name}/logs\">{name}</a></td><td>{:?}</td><td>{}</td>\
             <td>{}</td><td>{}</td><td>\
             <form method=post action=\"/api/services/{name}/restart\"><button>restart</button></form>\
             <form method=post action=\"/api/services/{name}/stop\"><button>stop</button></form>\
             <form method=post action=\"/api/services/{name}/start\"><button>start</button></form>\
             </td></tr>",
            s.state,
            s.pid.map_or_default(|p| p.to_string()),
            s.restarts,
            escape(s.last_exit.as_deref().unwrap_or("")),
        );
    }
    let slot = status
        .slot
        .map_or_else(|| "none".to_owned(), |s| s.to_string());
    let trial = if status.trial { " (trial)" } else { "" };
    let failed = status
        .last_failed
        .map_or_default(|s| format!("<p class=warn>Slot {s} failed its last trial boot.</p>"));
    format!(
        "<!doctype html><html lang=en><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width, initial-scale=1\">\
         <title>{host} · crazyOS</title>\
         <style>body{{font:15px system-ui,sans-serif;margin:1rem auto;max-width:60rem;padding:0 1rem}}\
         table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #ccc;padding:.4rem;text-align:left}}\
         form{{display:inline}}.warn{{color:#b00}}code{{background:#eee;padding:0 .2rem}}</style>\
         <h1>{host}</h1>\
         <p>crazyOS {version} on <code>{board}</code>, kernel <code>{kernel}</code>, up {uptime} s. \
         Slot <code>{slot}</code>{trial}. Addresses: {addrs}. Clock synced: {clock}.</p>{failed}\
         <table><tr><th>Service</th><th>State</th><th>PID</th><th>Restarts</th><th>Last exit</th><th></th></tr>{rows}</table>\
         <p><a href=\"/api/logs\">init log</a> · <a href=\"/api/status\">status JSON</a> · <a href=\"/metrics\">metrics</a></p>\
         <form method=post action=\"/api/reboot\"><button>reboot</button></form>",
        host = escape(&status.hostname),
        version = escape(&status.version),
        board = status.board,
        kernel = escape(&status.kernel),
        uptime = status.uptime_secs,
        addrs = escape(&status.addresses.join(", ")),
        clock = if status.clock_synced { "yes" } else { "no" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_bearer_and_basic_tokens() {
        let hash = hex::encode(Sha256::digest(b"s3cret"));
        assert!(token_matches(
            &token_from_header("Bearer s3cret").unwrap(),
            &hash
        ));
        let basic = base64::engine::general_purpose::STANDARD.encode("any:s3cret");
        assert!(token_matches(
            &token_from_header(&format!("Basic {basic}")).unwrap(),
            &hash
        ));
        assert!(!token_matches("wrong", &hash));
        assert!(!token_matches("s3cret", "not-hex"));
        // An image built without a token and not yet given one accepts nothing.
        assert!(!token_matches("", ""));
        assert_eq!(token_from_header("Digest x"), None);
        assert_eq!(
            token_from_header("bearer s3cret").as_deref(),
            Some("s3cret")
        );
        assert_eq!(
            token_from_header(&format!("BASIC {basic}")).as_deref(),
            Some("s3cret")
        );
    }

    #[test]
    fn refuses_cross_origin_requests() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (k, v) in pairs {
                map.insert(*k, v.parse().unwrap());
            }
            map
        };
        assert!(!cross_origin(&headers(&[])));
        assert!(!cross_origin(&headers(&[(
            "sec-fetch-site",
            "same-origin"
        )])));
        assert!(cross_origin(&headers(&[("sec-fetch-site", "cross-site")])));
        assert!(!cross_origin(&headers(&[
            ("origin", "http://kitchen"),
            ("host", "kitchen")
        ])));
        assert!(cross_origin(&headers(&[
            ("origin", "http://evil.example"),
            ("host", "kitchen")
        ])));
    }

    #[test]
    fn escapes_html() {
        assert_eq!(
            escape("<a href=\"x\">&"),
            "&lt;a href=&quot;x&quot;&gt;&amp;"
        );
    }

    #[test]
    fn channel_reader_reads_chunks() {
        use std::io::Read;
        let (tx, rx) = mpsc::channel(4);
        tx.try_send(Ok(Bytes::from_static(b"hello "))).unwrap();
        tx.try_send(Ok(Bytes::from_static(b"world"))).unwrap();
        drop(tx);
        let mut out = String::new();
        ChannelReader::new(rx).read_to_string(&mut out).unwrap();
        assert_eq!(out, "hello world");
    }
}
