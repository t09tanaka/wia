//! Chrome / Chromium over the DevTools protocol, spoken directly over a WebSocket.

use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use chrono::DateTime;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::flutter::FlutterBridge;
use super::{pct_to_point, TargetDriver};
use crate::config::{ChromeConfig, PaneConfig};
use crate::error::WiaError;
use crate::logs::LogSink;
use crate::model::{LogEntry, LogLevel, LogSource, PaneKind, UiNode};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const MAC_CHROME: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

/// URL patterns blocked in `no_render` mode.
pub const NO_RENDER_BLOCK_PATTERNS: &[&str] = &[
    "*.png",
    "*.jpg",
    "*.jpeg",
    "*.webp",
    "*.gif",
    "*.svg",
    "*.avif",
    "*.ico",
    "*.bmp",
    "*.woff",
    "*.woff2",
    "*.ttf",
    "*.otf",
    "*.eot",
    "*.mp4",
    "*.webm",
    "*.mov",
    "*.m4v",
    "*.mp3",
    "*.wav",
    "*.ogg",
    "*.png?*",
    "*.jpg?*",
    "*.jpeg?*",
    "*.webp?*",
    "*.gif?*",
    "*.svg?*",
    "*.avif?*",
    "*.woff?*",
    "*.woff2?*",
    "*.ttf?*",
    "*.otf?*",
    "*.mp4?*",
    "*.webm?*",
];

/// Injected into every document in `no_render` mode.
const NO_ANIMATION_SCRIPT: &str = r#"(() => {
  const css = '*,*::before,*::after{animation:none!important;transition:none!important;scroll-behavior:auto!important;caret-color:transparent!important}';
  const add = () => {
    if (document.getElementById('__wia_no_anim')) return;
    const s = document.createElement('style');
    s.id = '__wia_no_anim';
    s.textContent = css;
    (document.head || document.documentElement).appendChild(s);
  };
  if (document.documentElement) add(); else document.addEventListener('DOMContentLoaded', add);
})();"#;

// ---------------------------------------------------------------------------
// Browser discovery and launch arguments (pure).

/// Candidate browser binaries, in priority order.
pub fn chrome_candidates(config_bin: Option<&Path>, env_bin: Option<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    out.extend(config_bin.map(Path::to_path_buf));
    out.extend(env_bin.filter(|p| !p.as_os_str().is_empty()));
    out.push(PathBuf::from(MAC_CHROME));
    for name in ["chromium", "google-chrome", "google-chrome-stable", "chromium-browser"] {
        out.extend(super::process::which(name));
    }
    out
}

pub fn resolve_chrome_bin(config_bin: Option<&Path>) -> Result<PathBuf> {
    let candidates = chrome_candidates(config_bin, std::env::var_os("WIA_CHROME_BIN").map(PathBuf::from));
    candidates.into_iter().find(|p| super::process::is_executable(p)).ok_or_else(|| {
        anyhow!("no Chrome / Chromium found: set WIA_CHROME_BIN, chrome.bin in wia.toml, or install chromium")
    })
}

pub fn chrome_launch_args(port: u16, user_data_dir: &Path, headless: bool, extra: &[String]) -> Vec<String> {
    let mut args = Vec::new();
    if headless {
        args.push("--headless=new".to_string());
    }
    args.extend(
        [
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--mute-audio",
            // Every pane is a page the user is "looking at": never throttle it.
            "--disable-renderer-backgrounding",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--remote-allow-origins=*",
        ]
        .map(String::from),
    );
    args.push(format!("--remote-debugging-port={port}"));
    args.push("--remote-debugging-address=127.0.0.1".to_string());
    args.push(format!("--user-data-dir={}", user_data_dir.display()));
    args.extend(extra.iter().cloned());
    args.push("about:blank".to_string());
    args
}

fn free_port() -> Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0").context("finding a free port")?;
    Ok(l.local_addr()?.port())
}

/// `http://host:port` from an http(s) or ws(s) DevTools URL.
pub fn http_base_of(url: &str) -> Result<String> {
    let u = url::Url::parse(url).with_context(|| format!("invalid CDP url {url}"))?;
    let scheme = match u.scheme() {
        "ws" | "http" => "http",
        "wss" | "https" => "https",
        s => bail!("unsupported CDP url scheme {s}"),
    };
    let host = u.host_str().ok_or_else(|| anyhow!("CDP url has no host"))?;
    let port = u.port_or_known_default().ok_or_else(|| anyhow!("CDP url has no port"))?;
    Ok(format!("{scheme}://{host}:{port}"))
}

// ---------------------------------------------------------------------------
// CDP connection.

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type Pending = Arc<StdMutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>>>;

/// One WebSocket to one DevTools endpoint: a reader task routes replies by id
/// and fans events out on a broadcast channel.
pub struct Cdp {
    url: String,
    /// Add `"jsonrpc": "2.0"` to requests (Dart VM Service).
    jsonrpc2: bool,
    writer: Mutex<WsSink>,
    pending: Pending,
    next_id: AtomicU64,
    events: broadcast::Sender<CdpEvent>,
    reader: JoinHandle<()>,
}

impl Cdp {
    pub async fn connect(ws_url: &str) -> Result<Arc<Self>> {
        Self::connect_inner(ws_url, false).await
    }

    /// Same transport, JSON-RPC 2.0 framing (used for the Dart VM Service).
    pub async fn connect_jsonrpc(ws_url: &str) -> Result<Arc<Self>> {
        Self::connect_inner(ws_url, true).await
    }

    async fn connect_inner(ws_url: &str, jsonrpc2: bool) -> Result<Arc<Self>> {
        let config = WebSocketConfig::default().max_message_size(Some(512 << 20)).max_frame_size(Some(512 << 20));
        let (ws, _) = tokio::time::timeout(
            CALL_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(ws_url, Some(config), true),
        )
        .await
        .map_err(|_| WiaError::Timeout {
            what: format!("connecting to {ws_url}"),
            ms: CALL_TIMEOUT.as_millis() as u64,
        })?
        .with_context(|| format!("connecting to {ws_url}"))?;
        let (writer, mut read) = ws.split();
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let (events, _) = broadcast::channel(4096);
        let reader = {
            let pending = pending.clone();
            let events = events.clone();
            tokio::spawn(async move {
                while let Some(msg) = read.next().await {
                    let text = match msg {
                        Ok(Message::Text(t)) => t.as_str().to_owned(),
                        Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).into_owned(),
                        Ok(Message::Close(_)) | Err(_) => break,
                        Ok(_) => continue,
                    };
                    let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                    if let Some(id) = v.get("id").and_then(Value::as_u64) {
                        let tx = pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                        if let Some(tx) = tx {
                            let r = match v.get("error") {
                                Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()
                                    + e.get("data")
                                        .and_then(Value::as_str)
                                        .map(|d| format!(": {d}"))
                                        .as_deref()
                                        .unwrap_or("")),
                                None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            let _ = tx.send(r);
                        }
                    } else if let Some(m) = v.get("method").and_then(Value::as_str) {
                        let _ = events.send(CdpEvent {
                            method: m.to_string(),
                            params: v.get("params").cloned().unwrap_or(Value::Null),
                        });
                    }
                }
                // Fail everything still waiting.
                pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
            })
        };
        Ok(Arc::new(Self {
            url: ws_url.to_string(),
            jsonrpc2,
            writer: Mutex::new(writer),
            pending,
            next_id: AtomicU64::new(1),
            events,
            reader,
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_with_timeout(method, params, CALL_TIMEOUT).await
    }

    pub async fn call_with_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if self.jsonrpc2 {
            msg["jsonrpc"] = json!("2.0");
        }
        let msg = msg.to_string();
        if let Err(e) = self.writer.lock().await.send(Message::Text(msg.into())).await {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(anyhow!("sending {method} to {}: {e}", self.url));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(message))) => Err(WiaError::Cdp { method: method.to_string(), message }.into()),
            Ok(Err(_)) => Err(anyhow!("DevTools connection closed during {method}")),
            Err(_) => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                Err(WiaError::Timeout { what: method.to_string(), ms: timeout.as_millis() as u64 }.into())
            }
        }
    }

    pub async fn close(&self) {
        let _ = self.writer.lock().await.close().await;
        self.reader.abort();
    }
}

impl Drop for Cdp {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Wait until `pred` matches an event or `timeout` passes.
async fn wait_event(
    rx: &mut broadcast::Receiver<CdpEvent>,
    timeout: Duration,
    what: &str,
    pred: impl Fn(&CdpEvent) -> bool,
) -> Result<CdpEvent> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(ev)) if pred(&ev) => return Ok(ev),
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                bail!("DevTools connection closed while waiting for {what}")
            }
            Err(_) => return Err(WiaError::Timeout { what: what.to_string(), ms: timeout.as_millis() as u64 }.into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Browser host: one per orchestrator, shared by every web pane.

pub struct ChromeHost {
    http_base: String,
    browser: Arc<Cdp>,
    child: StdMutex<Option<std::process::Child>>,
    /// Temporary profile removed on shutdown (non-persistent launches only).
    temp_profile: Option<PathBuf>,
    persistent: bool,
    state_lock: Mutex<()>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
struct PersistentState {
    /// pane id -> target id
    tabs: HashMap<String, String>,
    pid: Option<u32>,
}

fn wia_cache_dir() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("wia")
}

fn persistent_state_path(port: u16) -> PathBuf {
    wia_cache_dir().join(format!("chrome-{port}.json"))
}

fn read_state(port: u16) -> PersistentState {
    std::fs::read_to_string(persistent_state_path(port))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_state(port: u16, state: &PersistentState) {
    let path = persistent_state_path(port);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, serde_json::to_vec_pretty(state).unwrap_or_default());
}

async fn fetch_version(http_base: &str, timeout: Duration) -> Result<Value> {
    let client = reqwest::Client::builder().timeout(timeout).no_proxy().build()?;
    Ok(client.get(format!("{http_base}/json/version")).send().await?.error_for_status()?.json().await?)
}

async fn fetch_targets(http_base: &str) -> Result<Vec<Value>> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).no_proxy().build()?;
    Ok(client.get(format!("{http_base}/json/list")).send().await?.error_for_status()?.json().await?)
}

impl ChromeHost {
    /// Attach, reuse the persistent browser, or launch a fresh one, per `cfg`.
    pub async fn start(cfg: &ChromeConfig) -> Result<Arc<Self>> {
        if let Some(url) = &cfg.cdp_url {
            return Self::attach(&http_base_of(url)?, false).await;
        }
        if cfg.persistent {
            let base = format!("http://127.0.0.1:{}", cfg.persistent_port);
            if fetch_version(&base, Duration::from_millis(500)).await.is_ok() {
                return Self::attach(&base, true).await;
            }
            let profile = wia_cache_dir().join(format!("chrome-profile-{}", cfg.persistent_port));
            std::fs::create_dir_all(&profile)?;
            let child = Self::spawn(cfg, cfg.persistent_port, &profile, true)?;
            let pid = child.id();
            let host = Self::wait_ready(base, child, None, true).await?;
            write_state(cfg.persistent_port, &PersistentState { tabs: HashMap::new(), pid: Some(pid) });
            return Ok(host);
        }
        let port = free_port()?;
        let profile = std::env::temp_dir().join(format!("wia-chrome-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&profile)?;
        let child = match Self::spawn(cfg, port, &profile, false) {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(e);
            }
        };
        Self::wait_ready(format!("http://127.0.0.1:{port}"), child, Some(profile), false).await
    }

    fn spawn(cfg: &ChromeConfig, port: u16, profile: &Path, detach: bool) -> Result<std::process::Child> {
        let bin = resolve_chrome_bin(cfg.bin.as_deref())?;
        let mut cmd = std::process::Command::new(&bin);
        cmd.args(chrome_launch_args(port, profile, cfg.headless, &cfg.extra_args))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        if detach {
            // Survive Ctrl-C in the terminal that started it.
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(not(unix))]
        let _ = detach;
        tracing::debug!(bin = %bin.display(), port, "launching browser");
        cmd.spawn().with_context(|| format!("launching {}", bin.display()))
    }

    async fn wait_ready(
        http_base: String,
        mut child: std::process::Child,
        temp_profile: Option<PathBuf>,
        persistent: bool,
    ) -> Result<Arc<Self>> {
        let start = Instant::now();
        let version = loop {
            if let Ok(v) = fetch_version(&http_base, Duration::from_millis(500)).await {
                break v;
            }
            if let Ok(Some(status)) = child.try_wait() {
                if let Some(p) = &temp_profile {
                    let _ = std::fs::remove_dir_all(p);
                }
                bail!("browser exited during startup ({status})");
            }
            if start.elapsed() > STARTUP_TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(p) = &temp_profile {
                    let _ = std::fs::remove_dir_all(p);
                }
                return Err(WiaError::Timeout {
                    what: "browser DevTools endpoint".into(),
                    ms: STARTUP_TIMEOUT.as_millis() as u64,
                }
                .into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let ws = version["webSocketDebuggerUrl"].as_str().ok_or_else(|| anyhow!("no webSocketDebuggerUrl"))?;
        let browser = Cdp::connect(ws).await?;
        tracing::debug!(ms = start.elapsed().as_millis() as u64, "browser ready");
        Ok(Arc::new(Self {
            http_base,
            browser,
            child: StdMutex::new(if persistent { None } else { Some(child) }),
            temp_profile,
            persistent,
            state_lock: Mutex::new(()),
        }))
    }

    async fn attach(http_base: &str, persistent: bool) -> Result<Arc<Self>> {
        let version = fetch_version(http_base, Duration::from_secs(5))
            .await
            .with_context(|| format!("no DevTools endpoint at {http_base}"))?;
        let ws = version["webSocketDebuggerUrl"].as_str().ok_or_else(|| anyhow!("no webSocketDebuggerUrl"))?;
        let browser = Cdp::connect(ws).await?;
        Ok(Arc::new(Self {
            http_base: http_base.to_string(),
            browser,
            child: StdMutex::new(None),
            temp_profile: None,
            persistent,
            state_lock: Mutex::new(()),
        }))
    }

    pub fn http_base(&self) -> &str {
        &self.http_base
    }

    /// The temporary profile of a browser this host launched (removed on shutdown).
    pub fn temp_profile(&self) -> Option<&Path> {
        self.temp_profile.as_deref()
    }

    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    fn port(&self) -> u16 {
        url::Url::parse(&self.http_base).ok().and_then(|u| u.port()).unwrap_or(0)
    }

    pub fn page_ws_url(&self, target_id: &str) -> String {
        let base = self.http_base.replacen("http", "ws", 1);
        format!("{base}/devtools/page/{target_id}")
    }

    /// A page target for `pane_id`. Persistent hosts reuse the pane's tab from
    /// a previous run when it still exists. Returns (target id, reused).
    pub async fn page_for(&self, pane_id: &str) -> Result<(String, bool)> {
        if self.persistent {
            let _g = self.state_lock.lock().await;
            let port = self.port();
            let mut state = read_state(port);
            if let Some(id) = state.tabs.get(pane_id) {
                let alive = fetch_targets(&self.http_base)
                    .await
                    .unwrap_or_default()
                    .iter()
                    .any(|t| t["id"].as_str() == Some(id) && t["type"].as_str() == Some("page"));
                if alive {
                    return Ok((id.clone(), true));
                }
            }
            let id = self.create_page().await?;
            state.tabs.insert(pane_id.to_string(), id.clone());
            write_state(port, &state);
            return Ok((id, false));
        }
        Ok((self.create_page().await?, false))
    }

    async fn create_page(&self) -> Result<String> {
        // One window per pane: a background tab in a shared window does not
        // acknowledge input events until a multi-second timeout.
        let r = self.browser.call("Target.createTarget", json!({ "url": "about:blank", "newWindow": true })).await?;
        r["targetId"].as_str().map(String::from).ok_or_else(|| anyhow!("Target.createTarget returned no targetId"))
    }

    pub async fn close_page(&self, target_id: &str) {
        let _ = self
            .browser
            .call_with_timeout("Target.closeTarget", json!({ "targetId": target_id }), Duration::from_secs(5))
            .await;
    }

    /// Close an owned browser and remove its temporary profile.
    /// A persistent or attached browser is left running.
    pub async fn shutdown(&self) {
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = self.browser.call_with_timeout("Browser.close", json!({}), Duration::from_secs(3)).await;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    _ if Instant::now() > deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    _ => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        }
        self.browser.close().await;
        if let Some(p) = &self.temp_profile {
            let _ = std::fs::remove_dir_all(p);
        }
    }

    /// Stop the persistent browser on `port`, if one is running.
    pub async fn stop_persistent(port: u16) -> Result<bool> {
        let base = format!("http://127.0.0.1:{port}");
        let running = fetch_version(&base, Duration::from_millis(500)).await.is_ok();
        if running {
            let host = Self::attach(&base, true).await?;
            let _ = host.browser.call_with_timeout("Browser.close", json!({}), Duration::from_secs(3)).await;
            host.browser.close().await;
            // Return only once the port is free, so the next run launches a fresh browser
            // instead of attaching to one that is shutting down.
            let deadline = Instant::now() + Duration::from_secs(10);
            while fetch_version(&base, Duration::from_millis(300)).await.is_ok() {
                if Instant::now() > deadline {
                    bail!("persistent browser on port {port} did not exit");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let _ = std::fs::remove_file(persistent_state_path(port));
        Ok(running)
    }
}

impl Drop for ChromeHost {
    fn drop(&mut self) {
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(p) = &self.temp_profile {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

// ---------------------------------------------------------------------------
// Event -> LogEntry mapping (pure).

fn remote_object_text(o: &Value) -> String {
    match o.get("value") {
        Some(Value::String(s)) => s.clone(),
        Some(v) if !v.is_null() => v.to_string(),
        _ => o
            .get("description")
            .or_else(|| o.get("unserializableValue"))
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| o.get("type").and_then(Value::as_str).unwrap_or("").to_string()),
    }
}

/// Map a CDP event to a log entry. `request_urls` remembers request ids so
/// failures can name their URL.
pub fn cdp_event_to_log(pane_id: &str, ev: &CdpEvent, request_urls: &mut HashMap<String, String>) -> Option<LogEntry> {
    let p = &ev.params;
    let (level, source, message) = match ev.method.as_str() {
        "Runtime.consoleAPICalled" => {
            let level = match p["type"].as_str().unwrap_or("log") {
                "error" | "assert" => LogLevel::Error,
                "warning" => LogLevel::Warn,
                "debug" | "trace" => LogLevel::Debug,
                _ => LogLevel::Info,
            };
            let msg = p["args"]
                .as_array()
                .map(|a| a.iter().map(remote_object_text).collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            (level, LogSource::Console, msg)
        }
        "Log.entryAdded" => {
            let e = &p["entry"];
            let level = e["level"].as_str().and_then(|l| l.parse().ok()).unwrap_or(LogLevel::Info);
            let mut msg = e["text"].as_str().unwrap_or("").to_string();
            if let Some(url) = e["url"].as_str().filter(|u| !u.is_empty()) {
                msg.push_str(&format!(" ({url})"));
            }
            let source = if e["source"].as_str() == Some("network") { LogSource::Network } else { LogSource::Console };
            (level, source, msg)
        }
        "Runtime.exceptionThrown" => {
            let d = &p["exceptionDetails"];
            let msg = d["exception"]["description"]
                .as_str()
                .or_else(|| d["text"].as_str())
                .unwrap_or("uncaught exception")
                .to_string();
            (LogLevel::Error, LogSource::Console, msg)
        }
        "Network.requestWillBeSent" => {
            if let (Some(id), Some(url)) = (p["requestId"].as_str(), p["request"]["url"].as_str()) {
                if request_urls.len() > 5000 {
                    request_urls.clear();
                }
                request_urls.insert(id.to_string(), url.to_string());
            }
            return None;
        }
        "Network.loadingFailed" => {
            let id = p["requestId"].as_str().unwrap_or("");
            let url = request_urls.remove(id).unwrap_or_default();
            let err = p["errorText"].as_str().unwrap_or("failed");
            if let Some(reason) = p["blockedReason"].as_str() {
                // Expected in no_render mode: keep it out of the error stream.
                (LogLevel::Debug, LogSource::Network, format!("blocked ({reason}) {url}"))
            } else if p["canceled"].as_bool() == Some(true) {
                (LogLevel::Debug, LogSource::Network, format!("canceled {url}"))
            } else {
                (LogLevel::Error, LogSource::Network, format!("{err} {url}"))
            }
        }
        "Network.responseReceived" => {
            let r = &p["response"];
            let status = r["status"].as_u64().unwrap_or(0);
            if status < 400 {
                return None;
            }
            let level = if status >= 500 { LogLevel::Error } else { LogLevel::Warn };
            let msg =
                format!("{} {} {}", status, r["statusText"].as_str().unwrap_or(""), r["url"].as_str().unwrap_or(""));
            (level, LogSource::Network, msg.split_whitespace().collect::<Vec<_>>().join(" "))
        }
        "Network.loadingFinished" => {
            if let Some(id) = p["requestId"].as_str() {
                request_urls.remove(id);
            }
            return None;
        }
        _ => return None,
    };
    let mut entry = LogEntry::now(pane_id, level, source, message);
    // Console / log / exception events carry wall-clock ms; keep them so entries
    // replayed when attaching to an existing tab keep their original time.
    let epoch_ms = p["timestamp"].as_f64().or_else(|| p["entry"]["timestamp"].as_f64());
    if let Some(ts) = epoch_ms.filter(|ms| *ms > 1e12).and_then(|ms| DateTime::from_timestamp_millis(ms as i64)) {
        entry.timestamp = ts;
    }
    Some(entry)
}

// ---------------------------------------------------------------------------
// In-page scripts.

const UI_TREE_JS: &str = r#"(() => {
  const MAX = 4000; let count = 0;
  const LEAF = new Set(['button', 'link', 'heading', 'textbox', 'combobox', 'checkbox', 'radio', 'img', 'option', 'tab', 'menuitem', 'switch']);
  const roleOf = (el) => {
    const r = el.getAttribute('role'); if (r) return r;
    const t = el.tagName.toLowerCase();
    if (t === 'a' && el.hasAttribute('href')) return 'link';
    if (t === 'button' || t === 'summary') return 'button';
    if (t === 'input') {
      const ty = (el.type || 'text').toLowerCase();
      if (['button', 'submit', 'reset', 'image'].includes(ty)) return 'button';
      if (ty === 'checkbox') return 'checkbox';
      if (ty === 'radio') return 'radio';
      if (ty === 'hidden') return '';
      return 'textbox';
    }
    if (t === 'textarea') return 'textbox';
    if (t === 'select') return 'combobox';
    if (t === 'img') return 'img';
    if (/^h[1-6]$/.test(t)) return 'heading';
    const map = { nav: 'navigation', main: 'main', header: 'banner', footer: 'contentinfo', form: 'form', ul: 'list', ol: 'list', li: 'listitem', table: 'table', dialog: 'dialog' };
    return map[t] || '';
  };
  const clean = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const labelOf = (el) => clean(el.getAttribute('aria-label') || el.getAttribute('alt') || el.getAttribute('title') || el.getAttribute('placeholder') || (el.labels && el.labels[0] && el.labels[0].innerText) || '');
  const ownText = (el) => { let s = ''; for (const n of el.childNodes) if (n.nodeType === 3) s += n.textContent; return clean(s); };
  const SKIP = new Set(['script', 'style', 'noscript', 'template', 'head', 'meta', 'link', 'path', 'defs']);
  const walk = (el, path) => {
    if (count >= MAX || !(el instanceof Element)) return [];
    const tag = el.tagName.toLowerCase();
    if (SKIP.has(tag)) return [];
    const st = getComputedStyle(el);
    if (st.display === 'none' || st.visibility === 'hidden') return [];
    const rect = el.getBoundingClientRect();
    const passThrough = st.display === 'contents';
    if (!passThrough && tag !== 'body' && (rect.width === 0 || rect.height === 0) && el.children.length === 0) return [];
    const role = roleOf(el);
    const label = labelOf(el);
    let text = ownText(el);
    if (tag === 'input' || tag === 'textarea') text = el.type === 'password' ? '' : clean(el.value);
    if (tag === 'select') text = clean(el.selectedOptions[0] && el.selectedOptions[0].text);
    let kids = [];
    if (LEAF.has(role)) {
      if (!text && tag !== 'input' && tag !== 'textarea' && tag !== 'select') text = clean(el.innerText).slice(0, 200);
    } else {
      let i = 0;
      for (const c of el.children) kids.push(...walk(c, path + '.' + (i++)));
      if (el.shadowRoot) for (const c of el.shadowRoot.children) kids.push(...walk(c, path + '.s' + (i++)));
    }
    if (tag === 'svg' && !label) return [];
    if (!role && !label && !text) return kids;
    count++;
    return [{ id: el.id ? '#' + el.id : path, role: role || 'text', label, text,
      bounds: { x: rect.x, y: rect.y, width: rect.width, height: rect.height }, children: kids }];
  };
  const children = document.body ? walk(document.body, '0') : [];
  return { id: 'document', role: 'document', label: clean(document.title), text: '',
    bounds: { x: 0, y: 0, width: innerWidth, height: innerHeight }, children, truncated: count >= MAX };
})()"#;

fn find_target_js(query: &str) -> String {
    let q = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"((q) => {{
  const vis = (e) => {{ const r = e.getBoundingClientRect(); const s = getComputedStyle(e); return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none'; }};
  let el = null;
  try {{ el = document.querySelector(q); }} catch (e) {{}}
  if (el && !vis(el)) el = null;
  if (!el) {{
    const norm = (s) => (s || '').replace(/\s+/g, ' ').trim().toLowerCase();
    const nq = norm(q);
    const all = Array.from(document.querySelectorAll('body *')).filter((e) => !['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE'].includes(e.tagName) && vis(e));
    const name = (e) => norm(e.getAttribute('aria-label') || e.getAttribute('placeholder') || e.getAttribute('title') || e.getAttribute('alt') || e.id);
    const txt = (e) => norm(e.innerText || e.value);
    const area = (e) => {{ const r = e.getBoundingClientRect(); return r.width * r.height; }};
    const pick = (pred) => all.filter(pred).sort((a, b) => area(a) - area(b))[0] || null;
    el = pick((e) => name(e) === nq || txt(e) === nq) || pick((e) => name(e).includes(nq) || txt(e).includes(nq));
    if (el) {{ const c = el.closest('a,button,[role=button],[role=link],input,label,select,textarea,summary,[onclick],[tabindex]'); if (c && vis(c)) el = c; }}
  }}
  if (!el) return null;
  el.scrollIntoView({{ block: 'center', inline: 'center' }});
  const r = el.getBoundingClientRect();
  return {{ x: r.x + r.width / 2, y: r.y + r.height / 2, tag: el.tagName.toLowerCase() }};
}})({q})"#
    )
}

// ---------------------------------------------------------------------------
// The driver.

pub struct WebDriver {
    pane: PaneConfig,
    host: Arc<ChromeHost>,
    target_id: String,
    cdp: Arc<Cdp>,
    log_task: JoinHandle<()>,
    flutter: Option<Arc<FlutterBridge>>,
}

impl WebDriver {
    pub async fn start(pane: PaneConfig, host: Arc<ChromeHost>, sink: LogSink) -> Result<Self> {
        let (target_id, reused) = host.page_for(&pane.id).await?;
        let cdp = Cdp::connect(&host.page_ws_url(&target_id)).await?;
        let log_task = {
            let mut rx = cdp.subscribe();
            let pane_id = pane.id.clone();
            let sink = sink.clone();
            tokio::spawn(async move {
                let mut urls = HashMap::new();
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if let Some(entry) = cdp_event_to_log(&pane_id, &ev, &mut urls) {
                                sink.push(entry);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            sink.push(LogEntry::now(
                                &pane_id,
                                LogLevel::Warn,
                                LogSource::Console,
                                format!("{n} events dropped"),
                            ));
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        };
        for domain in ["Page.enable", "Runtime.enable", "Log.enable", "Network.enable"] {
            cdp.call(domain, json!({})).await?;
        }
        if let Some(vp) = &pane.viewport {
            cdp.call(
                "Emulation.setDeviceMetricsOverride",
                json!({ "width": vp.width, "height": vp.height, "deviceScaleFactor": vp.device_scale_factor, "mobile": vp.mobile }),
            )
            .await?;
            if let Some(ua) = &vp.user_agent {
                cdp.call("Emulation.setUserAgentOverride", json!({ "userAgent": ua })).await?;
            }
        }
        if pane.no_render {
            cdp.call("Network.setBlockedURLs", json!({ "urls": NO_RENDER_BLOCK_PATTERNS })).await?;
            cdp.call("Page.addScriptToEvaluateOnNewDocument", json!({ "source": NO_ANIMATION_SCRIPT })).await?;
            cdp.call(
                "Emulation.setEmulatedMedia",
                json!({ "features": [{ "name": "prefers-reduced-motion", "value": "reduce" }] }),
            )
            .await?;
            let _ =
                cdp.call("Runtime.evaluate", json!({ "expression": NO_ANIMATION_SCRIPT, "returnByValue": true })).await;
        }
        let flutter = match &pane.flutter_vm_uri {
            Some(uri) => Some(Arc::new(FlutterBridge::connect(uri, &pane.id, sink).await?)),
            None => None,
        };
        tracing::debug!(pane = %pane.id, target = %target_id, reused, "web pane ready");
        Ok(Self { pane, host, target_id, cdp, log_task, flutter })
    }

    pub fn cdp(&self) -> &Arc<Cdp> {
        &self.cdp
    }

    /// Evaluate a JS expression and return its JSON value.
    pub async fn eval(&self, expression: &str) -> Result<Value> {
        let r = self
            .cdp
            .call("Runtime.evaluate", json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }))
            .await?;
        if let Some(d) = r.get("exceptionDetails") {
            let msg = d["exception"]["description"].as_str().or_else(|| d["text"].as_str()).unwrap_or("exception");
            bail!("page script failed: {msg}");
        }
        Ok(r["result"]["value"].clone())
    }

    async fn click_at(&self, x: f64, y: f64) -> Result<()> {
        self.cdp.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y })).await?;
        for ty in ["mousePressed", "mouseReleased"] {
            self.cdp
                .call(
                    "Input.dispatchMouseEvent",
                    json!({ "type": ty, "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }),
                )
                .await?;
        }
        Ok(())
    }

    async fn viewport_size(&self) -> Result<(f64, f64)> {
        let v = self.eval("[innerWidth, innerHeight]").await?;
        Ok((v[0].as_f64().unwrap_or(0.0), v[1].as_f64().unwrap_or(0.0)))
    }

    async fn wait_load_after<F, Fut>(&self, op: &str, f: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>>>,
    {
        let mut rx = self.cdp.subscribe();
        let r = f().await?;
        if let Some(r) = r {
            if let Some(err) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
                bail!("{op} failed: {err}");
            }
            if r.get("loaderId").is_none() {
                // Same-document navigation (fragment / history API): nothing to wait for.
                return Ok(());
            }
        }
        wait_event(&mut rx, LOAD_TIMEOUT, &format!("{op} load"), |e| e.method == "Page.loadEventFired").await?;
        Ok(())
    }
}

#[async_trait]
impl TargetDriver for WebDriver {
    fn pane_id(&self) -> &str {
        &self.pane.id
    }

    fn kind(&self) -> PaneKind {
        PaneKind::Web
    }

    async fn navigate(&self, url: &str) -> Result<()> {
        let cdp = self.cdp.clone();
        let url = url.to_string();
        self.wait_load_after(
            "navigate",
            || async move { Ok(Some(cdp.call("Page.navigate", json!({ "url": url })).await?)) },
        )
        .await
    }

    async fn tap_ratio(&self, x_pct: f64, y_pct: f64) -> Result<()> {
        let (w, h) = self.viewport_size().await?;
        let (x, y) = pct_to_point(x_pct, y_pct, w, h);
        self.click_at(x, y).await
    }

    async fn tap_target(&self, selector_or_text: &str) -> Result<()> {
        let hit = self.eval(&find_target_js(selector_or_text)).await?;
        if hit.is_null() {
            return Err(WiaError::TargetNotFound(selector_or_text.to_string()).into());
        }
        let (x, y) = (hit["x"].as_f64().unwrap_or(0.0), hit["y"].as_f64().unwrap_or(0.0));
        self.click_at(x, y).await
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        self.cdp.call("Input.insertText", json!({ "text": text })).await?;
        Ok(())
    }

    async fn scroll(&self, dx: f64, dy: f64) -> Result<()> {
        let (w, h) = self.viewport_size().await?;
        self.cdp
            .call(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseWheel", "x": w / 2.0, "y": h / 2.0, "deltaX": dx, "deltaY": dy }),
            )
            .await?;
        Ok(())
    }

    async fn reload(&self) -> Result<()> {
        let cdp = self.cdp.clone();
        self.wait_load_after("reload", || async move {
            cdp.call("Page.reload", json!({ "ignoreCache": false })).await?;
            Ok(None)
        })
        .await
    }

    async fn hot_reload(&self) -> Result<()> {
        match &self.flutter {
            Some(f) => f.hot_reload().await,
            // Plain web apps have no hot reload; a reload is the closest equivalent.
            None => self.reload().await,
        }
    }

    async fn screenshot(&self) -> Result<Vec<u8>> {
        let r = self.cdp.call("Page.captureScreenshot", json!({ "format": "png" })).await?;
        let data = r["data"].as_str().ok_or_else(|| anyhow!("captureScreenshot returned no data"))?;
        Ok(base64::engine::general_purpose::STANDARD.decode(data)?)
    }

    async fn ui_tree(&self) -> Result<UiNode> {
        let v = self.eval(UI_TREE_JS).await?;
        Ok(serde_json::from_value(v)?)
    }

    async fn current_url(&self) -> Result<Option<String>> {
        Ok(self.eval("location.href").await?.as_str().map(String::from))
    }

    async fn shutdown(&self) {
        self.log_task.abort();
        if let Some(f) = &self.flutter {
            f.shutdown().await;
        }
        self.cdp.close().await;
        if !self.host.is_persistent() {
            self.host.close_page(&self.target_id).await;
        }
    }
}

impl Drop for WebDriver {
    fn drop(&mut self) {
        self.log_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(method: &str, params: Value) -> CdpEvent {
        CdpEvent { method: method.into(), params }
    }

    #[test]
    fn launch_args_are_isolated_and_headless() {
        let args = chrome_launch_args(9555, Path::new("/tmp/p"), true, &["--lang=en".into()]);
        assert_eq!(args[0], "--headless=new");
        for want in [
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--remote-debugging-port=9555",
            "--user-data-dir=/tmp/p",
            "--lang=en",
        ] {
            assert!(args.iter().any(|a| a == want), "missing {want}");
        }
        assert_eq!(args.last().unwrap(), "about:blank");
        assert!(!chrome_launch_args(1, Path::new("/p"), false, &[]).iter().any(|a| a.starts_with("--headless")));
    }

    #[test]
    fn candidates_respect_priority() {
        let c = chrome_candidates(Some(Path::new("/cfg/chrome")), Some(PathBuf::from("/env/chrome")));
        assert_eq!(c[0], PathBuf::from("/cfg/chrome"));
        assert_eq!(c[1], PathBuf::from("/env/chrome"));
        assert_eq!(c[2], PathBuf::from(MAC_CHROME));
        let c = chrome_candidates(None, Some(PathBuf::new()));
        assert_eq!(c[0], PathBuf::from(MAC_CHROME));
    }

    #[test]
    fn http_base_from_any_devtools_url() {
        assert_eq!(http_base_of("http://127.0.0.1:9222").unwrap(), "http://127.0.0.1:9222");
        assert_eq!(http_base_of("ws://127.0.0.1:9222/devtools/browser/abc").unwrap(), "http://127.0.0.1:9222");
        assert!(http_base_of("ftp://x:1").is_err());
    }

    #[test]
    fn console_and_exceptions_become_logs() {
        let mut urls = HashMap::new();
        let e = cdp_event_to_log(
            "w",
            &ev(
                "Runtime.consoleAPICalled",
                json!({ "type": "error", "args": [{ "type": "string", "value": "boom" }, { "type": "number", "value": 3 }, { "type": "object", "description": "Object" }] }),
            ),
            &mut urls,
        )
        .unwrap();
        assert_eq!((e.level, e.source, e.message.as_str()), (LogLevel::Error, LogSource::Console, "boom 3 Object"));

        let e =
            cdp_event_to_log("w", &ev("Runtime.consoleAPICalled", json!({ "type": "warning", "args": [] })), &mut urls)
                .unwrap();
        assert_eq!(e.level, LogLevel::Warn);

        // Wall-clock timestamps from the event win over "now".
        let e = cdp_event_to_log(
            "w",
            &ev("Runtime.consoleAPICalled", json!({ "type": "log", "args": [], "timestamp": 1_800_000_000_123.4 })),
            &mut urls,
        )
        .unwrap();
        assert_eq!(e.timestamp.timestamp_millis(), 1_800_000_000_123);
        let e = cdp_event_to_log(
            "w",
            &ev(
                "Log.entryAdded",
                json!({ "entry": { "level": "info", "text": "t", "timestamp": 1_800_000_000_500.0 } }),
            ),
            &mut urls,
        )
        .unwrap();
        assert_eq!(e.timestamp.timestamp_millis(), 1_800_000_000_500);

        let e = cdp_event_to_log(
            "w",
            &ev(
                "Runtime.exceptionThrown",
                json!({ "exceptionDetails": { "text": "Uncaught", "exception": { "description": "TypeError: x" } } }),
            ),
            &mut urls,
        )
        .unwrap();
        assert_eq!((e.level, e.message.as_str()), (LogLevel::Error, "TypeError: x"));

        let e = cdp_event_to_log(
            "w",
            &ev("Log.entryAdded", json!({ "entry": { "level": "warning", "text": "deprecated", "source": "other", "url": "http://x/a.js" } })),
            &mut urls,
        )
        .unwrap();
        assert_eq!((e.level, e.message.as_str()), (LogLevel::Warn, "deprecated (http://x/a.js)"));
    }

    #[test]
    fn network_failures_and_http_errors_become_logs() {
        let mut urls = HashMap::new();
        assert!(cdp_event_to_log(
            "w",
            &ev("Network.requestWillBeSent", json!({ "requestId": "1", "request": { "url": "http://x/api" } })),
            &mut urls
        )
        .is_none());
        let e = cdp_event_to_log(
            "w",
            &ev("Network.loadingFailed", json!({ "requestId": "1", "errorText": "net::ERR_CONNECTION_REFUSED" })),
            &mut urls,
        )
        .unwrap();
        assert_eq!(
            (e.level, e.source, e.message.as_str()),
            (LogLevel::Error, LogSource::Network, "net::ERR_CONNECTION_REFUSED http://x/api")
        );

        cdp_event_to_log(
            "w",
            &ev("Network.requestWillBeSent", json!({ "requestId": "2", "request": { "url": "http://x/a.png" } })),
            &mut urls,
        );
        let e = cdp_event_to_log(
            "w",
            &ev(
                "Network.loadingFailed",
                json!({ "requestId": "2", "errorText": "net::ERR_BLOCKED_BY_CLIENT", "blockedReason": "inspector" }),
            ),
            &mut urls,
        )
        .unwrap();
        assert_eq!(e.level, LogLevel::Debug);
        assert!(e.message.contains("a.png"));

        let r = |status: u64| {
            ev(
                "Network.responseReceived",
                json!({ "response": { "status": status, "statusText": "X", "url": "http://x/y" } }),
            )
        };
        assert!(cdp_event_to_log("w", &r(200), &mut urls).is_none());
        assert_eq!(cdp_event_to_log("w", &r(404), &mut urls).unwrap().level, LogLevel::Warn);
        let e = cdp_event_to_log("w", &r(503), &mut urls).unwrap();
        assert_eq!((e.level, e.message.as_str()), (LogLevel::Error, "503 X http://x/y"));
        assert!(cdp_event_to_log("w", &ev("Page.loadEventFired", json!({})), &mut urls).is_none());
    }

    #[test]
    fn find_script_embeds_query_safely() {
        let js = find_target_js("it's \"quoted\" </script>");
        assert!(js.contains(r#"("it's \"quoted\" </script>")"#));
    }
}
