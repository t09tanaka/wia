//! `wia serve`: the three-pane dashboard and its JSON / WebSocket API.
//!
//! The page itself is `assets/index.html`, embedded in the binary. Set
//! `WIA_UI_FILE` to a path to serve that file from disk instead, so UI edits
//! show up on reload without a rebuild.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};

use crate::error::WiaError;
use crate::model::{Action, LogLevel, LogSource};
use crate::session::{ConfigureRequest, DiffParams, LogQuery, Session};

pub const INDEX_HTML: &str = include_str!("../assets/index.html");

#[derive(Clone)]
struct AppState {
    session: Arc<Session>,
    shutdown: watch::Receiver<bool>,
}

/// An error turned into `{"error": "..."}` with a fitting status code.
struct ApiError(StatusCode, String);

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        let status = match e.downcast_ref::<WiaError>() {
            Some(WiaError::InvalidInput(_)) | Some(WiaError::UnknownPane(_)) => StatusCode::BAD_REQUEST,
            Some(WiaError::PaneUnavailable { .. }) => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError(status, format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type ApiResult = Result<Response, ApiError>;

fn ok<T: serde::Serialize>(v: T) -> ApiResult {
    Ok(Json(v).into_response())
}

/// The router for `session`. `shutdown` turning true closes open WebSockets.
pub fn router(session: Arc<Session>, shutdown: watch::Receiver<bool>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/health", get(health))
        .route("/api/panes", get(panes))
        .route("/api/devices", get(devices))
        .route("/api/configure", post(configure))
        .route("/api/navigate", post(navigate))
        .route("/api/act", post(act))
        .route("/api/reload", post(reload))
        .route("/api/hot-reload", post(hot_reload))
        .route("/api/inspect", post(inspect))
        .route("/api/capture", post(capture))
        .route("/api/captures/{file}", get(capture_png))
        .route("/api/diff", post(diff))
        .route("/api/ui-tree", post(ui_tree))
        .route("/api/logs", get(get_logs).delete(clear_logs))
        .route("/ws", get(ws))
        .with_state(AppState { session, shutdown })
}

/// Serve until `shutdown` resolves, then stop the panes.
pub async fn serve(
    session: Arc<Session>,
    listener: TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let (tx, rx) = watch::channel(false);
    let app = router(session.clone(), rx);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            let _ = tx.send(true);
        })
        .await?;
    session.shutdown().await;
    Ok(())
}

/// Bind `host:port` (port 0 picks a free one).
pub async fn bind(host: &str, port: u16) -> anyhow::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind((host, port)).await.map_err(|e| anyhow::anyhow!("binding {host}:{port}: {e}"))?;
    let addr = listener.local_addr()?;
    Ok((listener, addr))
}

async fn index() -> Response {
    if let Some(path) = std::env::var_os("WIA_UI_FILE") {
        match tokio::fs::read_to_string(&path).await {
            Ok(html) => return Html(html).into_response(),
            Err(e) => tracing::warn!("WIA_UI_FILE {}: {e}", std::path::Path::new(&path).display()),
        }
    }
    Html(INDEX_HTML).into_response()
}

async fn health(State(s): State<AppState>) -> ApiResult {
    ok(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "preset": s.session.preset(),
        "panes": s.session.pane_ids(),
        "uptime_ms": s.session.uptime_ms(),
    }))
}

async fn panes(State(s): State<AppState>) -> ApiResult {
    ok(s.session.state().await?)
}

async fn devices(State(s): State<AppState>) -> ApiResult {
    ok(s.session.devices().await)
}

async fn configure(State(s): State<AppState>, Json(req): Json<ConfigureRequest>) -> ApiResult {
    ok(s.session.configure(&req).await?)
}

#[derive(Debug, Deserialize)]
struct NavigateBody {
    url_or_path: String,
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    capture: bool,
}

async fn navigate(State(s): State<AppState>, Json(b): Json<NavigateBody>) -> ApiResult {
    ok(s.session.navigate(&b.url_or_path, &b.pane_ids, b.capture).await?)
}

#[derive(Debug, Deserialize)]
struct ActBody {
    action: Action,
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    capture: bool,
}

async fn act(State(s): State<AppState>, Json(b): Json<ActBody>) -> ApiResult {
    ok(s.session.act(&b.action, &b.pane_ids, b.capture).await?)
}

#[derive(Debug, Default, Deserialize)]
struct PanesBody {
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    capture: bool,
}

/// Accept an empty body as `{}` for the bodiless buttons.
fn body_or_default<T: for<'de> Deserialize<'de> + Default>(raw: &str) -> Result<T, ApiError> {
    if raw.trim().is_empty() {
        return Ok(T::default());
    }
    serde_json::from_str(raw).map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))
}

async fn reload(State(s): State<AppState>, raw: String) -> ApiResult {
    let b: PanesBody = body_or_default(&raw)?;
    ok(s.session.act(&Action::Reload, &b.pane_ids, b.capture).await?)
}

async fn hot_reload(State(s): State<AppState>, raw: String) -> ApiResult {
    let b: PanesBody = body_or_default(&raw)?;
    ok(s.session.act(&Action::HotReload, &b.pane_ids, b.capture).await?)
}

#[derive(Debug, Default, Deserialize)]
struct InspectBody {
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    max_lines: Option<usize>,
}

async fn inspect(State(s): State<AppState>, raw: String) -> ApiResult {
    let b: InspectBody = body_or_default(&raw)?;
    ok(s.session.inspect(&b.pane_ids, b.max_lines.unwrap_or(80)).await?)
}

#[derive(Debug, Default, Deserialize)]
struct CaptureBody {
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    name: Option<String>,
}

async fn capture(State(s): State<AppState>, raw: String) -> ApiResult {
    let b: CaptureBody = body_or_default(&raw)?;
    ok(s.session.capture(&b.pane_ids, b.name.as_deref()).await?)
}

async fn capture_png(State(s): State<AppState>, Path(file): Path<String>) -> Response {
    let id = file.strip_suffix(".png").unwrap_or(&file);
    match s.session.capture_png(id) {
        Some(png) => (
            [(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "private, max-age=31536000, immutable")],
            png.as_ref().clone(),
        )
            .into_response(),
        None => ApiError(StatusCode::NOT_FOUND, format!("no capture `{id}`")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct DiffBody {
    left: String,
    right: String,
    #[serde(flatten)]
    params: DiffParams,
    #[serde(default)]
    include_roles: bool,
}

async fn diff(State(s): State<AppState>, Json(b): Json<DiffBody>) -> ApiResult {
    ok(s.session.diff_both(&b.left, &b.right, &b.params, b.include_roles).await?)
}

async fn ui_tree(State(s): State<AppState>, raw: String) -> ApiResult {
    let b: InspectBody = body_or_default(&raw)?;
    ok(s.session.ui_trees(&b.pane_ids).await?)
}

/// `GET /api/logs?pane_ids=a,b&levels=error,warn&query=re&since_secs=60&limit=200`
#[derive(Debug, Default, Deserialize)]
struct LogParams {
    #[serde(default)]
    pane_ids: Option<String>,
    #[serde(default)]
    levels: Option<String>,
    #[serde(default)]
    sources: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    since_secs: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

fn csv(s: &Option<String>) -> Vec<String> {
    s.as_deref().unwrap_or("").split(',').map(str::trim).filter(|p| !p.is_empty()).map(String::from).collect()
}

impl LogParams {
    fn to_query(&self) -> Result<LogQuery, ApiError> {
        let bad = |e: String| ApiError(StatusCode::BAD_REQUEST, e);
        let levels =
            csv(&self.levels).iter().map(|l| l.parse::<LogLevel>()).collect::<Result<Vec<_>, _>>().map_err(bad)?;
        let sources = csv(&self.sources)
            .iter()
            .map(|s| {
                serde_json::from_value::<LogSource>(json!(s.to_ascii_lowercase()))
                    .map_err(|_| format!("unknown source {s}"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(bad)?;
        Ok(LogQuery {
            pane_ids: csv(&self.pane_ids),
            levels,
            sources,
            query: self.query.clone(),
            since_secs: self.since_secs,
            limit: self.limit,
        })
    }
}

async fn get_logs(State(s): State<AppState>, Query(p): Query<LogParams>) -> ApiResult {
    let q = p.to_query()?;
    ok(json!({ "entries": s.session.query_logs(&q)? }))
}

async fn clear_logs(State(s): State<AppState>) -> ApiResult {
    s.session.clear_logs();
    ok(json!({ "ok": true }))
}

async fn ws(State(s): State<AppState>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| stream_events(socket, s))
}

/// Push `{"type":"log",...}` for each new log line and the session's state
/// events (`state`, `reconfiguring`, `action`, `capture`, `logs_cleared`).
/// A slow client gets `{"type":"lagged","skipped":n}` instead of stalling the server.
async fn stream_events(mut socket: WebSocket, s: AppState) {
    let mut logs = s.session.logs().subscribe();
    let mut events = s.session.subscribe();
    let mut shutdown = s.shutdown.clone();
    let hello = match s.session.state().await {
        Ok(state) => json!({ "type": "hello", "state": state }),
        Err(e) => json!({ "type": "hello", "error": format!("{e:#}") }),
    };
    if socket.send(Message::text(hello.to_string())).await.is_err() {
        return;
    }
    loop {
        let msg = tokio::select! {
            _ = async {
                // A dropped sender means nobody will ask us to stop.
                if shutdown.wait_for(|v| *v).await.is_err() {
                    std::future::pending::<()>().await;
                }
            } => break,
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => continue,
            },
            r = logs.recv() => match r {
                Ok(entry) => {
                    let mut v = serde_json::to_value(&entry).unwrap_or_default();
                    v["type"] = json!("log");
                    v
                }
                Err(broadcast::error::RecvError::Lagged(n)) => json!({ "type": "lagged", "skipped": n }),
                Err(broadcast::error::RecvError::Closed) => break,
            },
            r = events.recv() => match r {
                Ok(ev) => serde_json::to_value(&ev).unwrap_or_default(),
                Err(broadcast::error::RecvError::Lagged(n)) => json!({ "type": "lagged", "skipped": n }),
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        if socket.send(Message::text(msg.to_string())).await.is_err() {
            break;
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}
