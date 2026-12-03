use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::Request,
    extract::{
        ws::{Message, WebSocket},
        Query, State, WebSocketUpgrade,
    },
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::RwLock;
use tower_http::services::ServeDir;

use crate::config::{SettingsUpdate, SettingsView};
use crate::data_dir::DataLayout;
use crate::logs::{self, LogSource};
use crate::supervisor::{StatusIssue, Supervisor};

#[derive(Clone)]
pub struct AdminState {
    pub layout: DataLayout,
    pub settings: Arc<RwLock<crate::config::MinerSettings>>,
    pub supervisor: Arc<RwLock<Supervisor>>,
}

pub fn router(state: AdminState) -> Router {
    let static_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static");

    Router::new()
        .route("/", get(index))
        .route("/logs", get(logs_page))
        .route("/api/status", get(api_status))
        .route("/api/settings", get(api_get_settings).put(api_put_settings))
        .route("/api/mining/start", post(api_start))
        .route("/api/mining/stop", post(api_stop))
        .route("/api/node-status", get(api_node_status))
        .route("/api/logs/ws", get(api_logs_ws))
        .nest_service("/static", ServeDir::new(static_dir))
        .layer(middleware::from_fn(same_origin))
        .with_state(state)
}

/// Refuses a request that a web page other than the admin UI made, or that
/// reached this port under a name other than a loopback one. The API has no
/// authentication (README "Admin API"), and a browser lets any page send
/// requests to 127.0.0.1, so this is what keeps a page the operator opens
/// elsewhere from changing settings, starting or stopping mining, or reading
/// logs:
/// - The `Host` name must be `127.0.0.1`, `localhost` or `[::1]`, on any port
///   (an SSH tunnel may forward another one). A DNS-rebinding page reaches
///   127.0.0.1 under its own name.
/// - `Origin`, when present, must be this host. Browsers send it on
///   cross-origin requests, including bodyless POSTs and WebSocket upgrades
///   that CORS does not stop. A client that is not a browser (curl) sends
///   none and passes.
///
/// HTTP/2 carries the host in `:authority`, not `Host`; it is read from the
/// request URI when `Host` is absent.
async fn same_origin(req: Request, next: Next) -> Response {
    let origin = req.headers().get(header::ORIGIN).map(|v| v.to_str());
    let Some(host) = request_host(&req).filter(|host| is_loopback_host(host)) else {
        return forbidden("Host is not this machine's loopback address", &req);
    };
    if let Some(origin) = origin {
        let same =
            origin.is_ok_and(|origin| origin.eq_ignore_ascii_case(&format!("http://{host}")));
        if !same {
            return forbidden("request from another origin", &req);
        }
    }
    next.run(req).await
}

/// The host the request was sent to: `Host`, or the URI's authority (HTTP/2's
/// `:authority`) when there is no `Host`.
fn request_host(req: &Request) -> Option<&str> {
    req.headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
}

/// Whether a `Host` header names a loopback address: `127.0.0.1`,
/// `localhost` or `[::1]`, with or without a port.
fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            // Only IPv6 is written in brackets.
            Some(("::1", "")) => return true,
            Some(("::1", tail)) => return tail.strip_prefix(':').is_some_and(is_port),
            _ => return false,
        },
        None => match host.split_once(':') {
            Some((name, port)) if is_port(port) => name,
            Some(_) => return false,
            None => host,
        },
    };
    ["127.0.0.1", "localhost"]
        .iter()
        .any(|loopback| name.eq_ignore_ascii_case(loopback))
}

fn is_port(digits: &str) -> bool {
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Logs the refusal with the request's `Host` and `Origin` (neither is
/// secret), so an operator whose proxy or tunnel rewrites them can see why.
fn forbidden(reason: &str, req: &Request) -> Response {
    let header = |name| {
        req.headers()
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
    };
    tracing::warn!(
        host = ?header(header::HOST),
        origin = ?header(header::ORIGIN),
        "admin API refused {} {}: {reason}",
        req.method(),
        req.uri().path()
    );
    ApiError {
        status: StatusCode::FORBIDDEN,
        message: format!("admin API: {reason}"),
        code: None,
    }
    .into_response()
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

async fn logs_page() -> Html<&'static str> {
    Html(include_str!("../static/logs.html"))
}

async fn api_status(State(state): State<AdminState>) -> Json<serde_json::Value> {
    let mut supervisor = state.supervisor.write().await;
    let settings = state.settings.read().await;
    let mining = supervisor.status().await;
    let core_tn = supervisor.core_tn_status().await;
    Json(serde_json::json!({
        "mining": mining,
        "settings": SettingsView::from_settings(&settings, &state.layout),
        "core_tn": core_tn,
    }))
}

async fn api_get_settings(State(state): State<AdminState>) -> Json<SettingsView> {
    let settings = state.settings.read().await;
    Json(SettingsView::from_settings(&settings, &state.layout))
}

#[derive(Debug, Deserialize)]
struct PutSettingsBody {
    #[serde(flatten)]
    update: SettingsUpdate,
}

async fn api_put_settings(
    State(state): State<AdminState>,
    Json(body): Json<PutSettingsBody>,
) -> Result<Json<SettingsView>, ApiError> {
    let mut settings = state.settings.write().await;
    body.update.apply(&mut settings);
    settings
        .save(&state.layout)
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut supervisor = state.supervisor.write().await;
    supervisor.reload_settings(settings.clone());

    Ok(Json(SettingsView::from_settings(&settings, &state.layout)))
}

async fn api_start(State(state): State<AdminState>) -> Result<Json<serde_json::Value>, ApiError> {
    let mut supervisor = state.supervisor.write().await;
    let settings = state.settings.read().await;
    supervisor.reload_settings(settings.clone());
    drop(settings);

    match supervisor.start().await {
        Ok(status) => Ok(Json(serde_json::json!({ "ok": true, "status": status }))),
        Err(issue) => Err(ApiError::from_issue(issue)),
    }
}

async fn api_stop(State(state): State<AdminState>) -> Result<Json<serde_json::Value>, ApiError> {
    let mut supervisor = state.supervisor.write().await;
    let status = supervisor
        .stop()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "status": status })))
}

async fn api_node_status(
    State(state): State<AdminState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let supervisor = state.supervisor.read().await;
    let body = supervisor
        .node_status_json()
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(body))
}

#[derive(Debug, Deserialize)]
struct LogsWsQuery {
    source: Option<String>,
    lines: Option<usize>,
}

async fn api_logs_ws(
    ws: WebSocketUpgrade,
    Query(query): Query<LogsWsQuery>,
    State(state): State<AdminState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_logs_socket(socket, state, query))
}

async fn handle_logs_socket(socket: WebSocket, state: AdminState, query: LogsWsQuery) {
    let source = match LogSource::parse(query.source.as_deref().unwrap_or("core")) {
        Some(s) => s,
        None => {
            let (mut sink, _) = socket.split();
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "type": "error",
                        "message": "source must be 'core' or 'node'"
                    })
                    .to_string(),
                ))
                .await;
            return;
        }
    };

    let max_lines = logs::clamp_lines(query.lines);
    let path = logs::path_for(source, &state.layout);
    let (mut sink, mut stream) = socket.split();

    let tail = match logs::read_tail(&path, max_lines) {
        Ok(t) => t,
        Err(err) => {
            let _ = sink
                .send(Message::Text(
                    serde_json::json!({
                        "type": "error",
                        "message": format!("failed to read log: {err}")
                    })
                    .to_string(),
                ))
                .await;
            return;
        }
    };

    let hello = serde_json::json!({
        "type": "hello",
        "source": source.as_str(),
        "path": tail.path,
        "lines": tail.lines,
        "truncated": tail.truncated,
        "exists": tail.exists,
        "mtime_unix": tail.mtime_unix,
    });
    if sink.send(Message::Text(hello.to_string())).await.is_err() {
        return;
    }

    let mut offset = tail.follow_offset;
    let mut pending = String::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(400));

    loop {
        tokio::select! {
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(p))) => {
                        if sink.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            _ = ticker.tick() => {
                match logs::read_new_lines(&path, offset, &mut pending) {
                    Ok((lines, new_offset)) => {
                        offset = new_offset;
                        for line in lines {
                            let payload = serde_json::json!({
                                "type": "line",
                                "source": source.as_str(),
                                "line": line,
                            });
                            if sink.send(Message::Text(payload.to_string())).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        let payload = serde_json::json!({
                            "type": "error",
                            "message": format!("log follow error: {err}")
                        });
                        let _ = sink.send(Message::Text(payload.to_string())).await;
                        break;
                    }
                }
            }
        }
    }
}

struct ApiError {
    status: StatusCode,
    message: String,
    code: Option<String>,
}

impl ApiError {
    fn bad_request(message: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message,
            code: None,
        }
    }

    fn internal(message: String) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message,
            code: None,
        }
    }

    fn from_issue(issue: StatusIssue) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: issue.message,
            code: Some(issue.code),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({ "error": self.message });
        if let Some(code) = self.code {
            body["code"] = serde_json::json!(code);
        }
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A router with the admin API's guard over a handler that answers 200
    /// to every method, served on an ephemeral loopback port.
    async fn guarded_server() -> u16 {
        async fn ok() -> &'static str {
            "ok"
        }
        let app = Router::new()
            .route("/api/x", get(ok).put(ok).post(ok))
            .layer(middleware::from_fn(same_origin));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    async fn status(method: reqwest::Method, port: u16, headers: &[(&str, String)]) -> StatusCode {
        let mut req =
            reqwest::Client::new().request(method, format!("http://127.0.0.1:{port}/api/x"));
        for (name, value) in headers {
            req = req.header(*name, value);
        }
        StatusCode::from_u16(req.send().await.unwrap().status().as_u16()).unwrap()
    }

    // A page on another site reaches the API with its own Origin: refused for
    // every method, including a bodyless POST and a WebSocket upgrade, which
    // CORS does not stop.
    #[tokio::test]
    async fn another_origin_is_refused() {
        let port = guarded_server().await;
        let evil = ("origin", "https://evil.example".to_string());
        for method in [
            reqwest::Method::GET,
            reqwest::Method::PUT,
            reqwest::Method::POST,
        ] {
            assert_eq!(
                status(method.clone(), port, std::slice::from_ref(&evil)).await,
                StatusCode::FORBIDDEN,
                "{method}"
            );
        }
        let upgrade = [
            evil.clone(),
            ("connection", "Upgrade".to_string()),
            ("upgrade", "websocket".to_string()),
            ("sec-websocket-version", "13".to_string()),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==".to_string()),
        ];
        assert_eq!(
            status(reqwest::Method::GET, port, &upgrade).await,
            StatusCode::FORBIDDEN
        );
        // A plain-http page elsewhere, and another port on this machine (any
        // other local service's page), are other origins too.
        for origin in [
            "http://evil.example".to_string(),
            format!("http://evil.example:{port}"),
            format!("http://127.0.0.1:{}", port.wrapping_add(1)),
            format!("http://localhost:{port}"),
            format!("https://127.0.0.1:{port}"),
        ] {
            assert_eq!(
                status(reqwest::Method::PUT, port, &[("origin", origin.clone())]).await,
                StatusCode::FORBIDDEN,
                "{origin}"
            );
        }
        // A sandboxed frame or a file sends "null".
        let null = ("origin", "null".to_string());
        assert_eq!(
            status(reqwest::Method::POST, port, &[null]).await,
            StatusCode::FORBIDDEN
        );
    }

    // A DNS-rebinding page reaches 127.0.0.1 under its own name.
    #[tokio::test]
    async fn another_host_name_is_refused() {
        let port = guarded_server().await;
        let host = ("host", format!("evil.example:{port}"));
        assert_eq!(
            status(reqwest::Method::GET, port, &[host]).await,
            StatusCode::FORBIDDEN
        );
        let host = ("host", format!("evil.example:{port}"));
        let origin = ("origin", format!("http://evil.example:{port}"));
        assert_eq!(
            status(reqwest::Method::PUT, port, &[host, origin]).await,
            StatusCode::FORBIDDEN
        );
    }

    // The admin UI's own requests, a tunnel on another port, and a client that
    // sends no Origin (curl) pass.
    #[tokio::test]
    async fn the_admin_ui_and_curl_pass() {
        let port = guarded_server().await;
        let origin = ("origin", format!("http://127.0.0.1:{port}"));
        assert_eq!(
            status(reqwest::Method::PUT, port, &[origin]).await,
            StatusCode::OK
        );
        assert_eq!(
            status(reqwest::Method::POST, port, &[]).await,
            StatusCode::OK
        );
        let tunnel = [
            ("host", "localhost:8080".to_string()),
            ("origin", "http://localhost:8080".to_string()),
        ];
        assert_eq!(
            status(reqwest::Method::PUT, port, &tunnel).await,
            StatusCode::OK
        );
    }

    /// The admin router itself, with a supervisor that has no binaries,
    /// served on an ephemeral loopback port. The requests made against it do
    /// not touch the data directory, so it points at one that does not exist.
    async fn admin_server() -> u16 {
        let layout = DataLayout {
            root: std::env::temp_dir().join("wqc-miner-admin-test-unused"),
        };
        let settings = crate::config::MinerSettings::default();
        let supervisor =
            Supervisor::new(layout.clone(), settings.clone(), String::new(), None, None);
        let app = router(AdminState {
            layout,
            settings: Arc::new(RwLock::new(settings)),
            supervisor: Arc::new(RwLock::new(supervisor)),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    // The guard is on the admin router, not only on the test router above.
    #[tokio::test]
    async fn the_admin_router_is_guarded() {
        let port = admin_server().await;
        let get = |path: &'static str, origin: Option<String>| async move {
            let mut req = reqwest::Client::new().get(format!("http://127.0.0.1:{port}{path}"));
            if let Some(origin) = origin {
                req = req.header("origin", origin);
            }
            req.send().await.unwrap().status().as_u16()
        };
        for path in ["/", "/api/settings"] {
            assert_eq!(
                get(path, Some("https://evil.example".into())).await,
                403,
                "{path}"
            );
            assert_eq!(
                get(path, Some(format!("http://127.0.0.1:{port}"))).await,
                200,
                "{path}"
            );
            assert_eq!(get(path, None).await, 200, "{path}");
        }
    }

    #[test]
    fn host_from_header_or_http2_authority() {
        let req = |uri: &str, host: Option<&str>| {
            let mut req = axum::http::Request::builder().uri(uri);
            if let Some(host) = host {
                req = req.header("host", host);
            }
            req.body(axum::body::Body::empty()).unwrap()
        };
        assert_eq!(
            request_host(&req("/api/status", Some("127.0.0.1:3000"))),
            Some("127.0.0.1:3000")
        );
        // HTTP/2 sends no Host; the authority is in the URI.
        assert_eq!(
            request_host(&req("http://127.0.0.1:3000/api/status", None)),
            Some("127.0.0.1:3000")
        );
        assert_eq!(request_host(&req("/api/status", None)), None);
    }

    #[test]
    fn loopback_host_names() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:3000",
            "localhost:3000",
            "LOCALHOST",
            "[::1]",
            "[::1]:3000",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:3000",
            "127.0.0.1.evil.example",
            "localhost.evil.example:3000",
            "127.0.0.1:",
            "127.0.0.1:3000x",
            "::1",
            "[::1]x",
            "[127.0.0.1]",
            "[localhost]:3000",
            "0.0.0.0:3000",
            "",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }
}
