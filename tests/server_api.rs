//! `wia serve` API: a real HTTP server on a free port, driven with reqwest and a WebSocket client.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use wia::config::{PaneConfig, WiaConfig};
use wia::model::{LogEntry, LogLevel, LogSource, PaneKind, Viewport};
use wia::session::Session;

mod common;

struct Running {
    base: String,
    session: Arc<Session>,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

async fn start(cfg: WiaConfig) -> Running {
    let session = Session::new(cfg, "config");
    let (listener, addr) = wia::server::bind("127.0.0.1", 0).await.unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(wia::server::serve(session.clone(), listener, async move {
        let _ = rx.await;
    }));
    Running { base: format!("http://{addr}"), session, stop: Some(tx), task }
}

impl Running {
    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(20), self.task).await.expect("server stops").unwrap().unwrap();
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(60)).build().unwrap()
}

async fn get(base: &str, path: &str) -> (u16, Value) {
    let r = client().get(format!("{base}{path}")).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn post(base: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut req = client().post(format!("{base}{path}"));
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Next text message of type `ty`, skipping others.
async fn next_of(ws: &mut Ws, ty: &str) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("ws message").unwrap().unwrap();
        if let Message::Text(t) = msg {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == ty {
                return v;
            }
        }
    }
}

fn unreachable_flutter() -> WiaConfig {
    let mut cfg = WiaConfig::default();
    let mut f = PaneConfig::new("flutter", PaneKind::FlutterVm);
    f.flutter_vm_uri = Some("ws://127.0.0.1:9/x=/ws".into());
    cfg.panes = vec![f];
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_without_a_browser() {
    let srv = start(unreachable_flutter()).await;
    let b = srv.base.clone();

    let html = client().get(format!("{b}/")).send().await.unwrap();
    assert_eq!(html.status().as_u16(), 200);
    assert!(html.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    assert!(html.text().await.unwrap().contains("<title>"));

    let (s, v) = get(&b, "/api/health").await;
    assert_eq!((s, v["ok"].as_bool(), v["panes"].clone()), (200, Some(true), json!(["flutter"])));

    let (s, v) = get(&b, "/api/panes").await;
    assert_eq!(s, 200);
    assert_eq!(v["panes"][0]["status"], "unavailable");
    assert!(v["panes"][0]["error"].is_string());

    let (s, v) = get(&b, "/api/devices").await;
    assert_eq!(s, 200);
    assert!(v.get("chrome").is_some());

    let (s, v) = post(&b, "/api/configure", Some(json!({ "preset": "bogus" }))).await;
    assert_eq!(s, 400, "{v}");
    assert!(v["error"].as_str().unwrap().contains("bogus"));

    let (s, v) = post(&b, "/api/act", Some(json!({ "action": { "type": "wait_ms", "ms": 1 } }))).await;
    assert_eq!((s, &v["ok"]), (200, &json!(false)), "{v}");
    let (s, _) = post(&b, "/api/act", Some(json!({ "action": { "type": "reload" }, "pane_ids": ["nope"] }))).await;
    assert_eq!(s, 400);
    let (s, _) = post(&b, "/api/act", Some(json!({ "action": { "type": "fly" } }))).await;
    assert_eq!(s, 422);
    let (s, v) = post(&b, "/api/reload", None).await;
    assert_eq!((s, v["action"].as_str()), (200, Some("reload")));
    let (s, v) = post(&b, "/api/hot-reload", Some(json!({}))).await;
    assert_eq!((s, v["action"].as_str()), (200, Some("hot_reload")));
    let (s, _) = post(&b, "/api/reload", Some(json!("not an object"))).await;
    assert_eq!(s, 400);
    let (s, v) = post(&b, "/api/inspect", None).await;
    assert_eq!((s, &v["panes"][0]["status"]), (200, &json!("unavailable")));
    let (s, v) = post(&b, "/api/capture", None).await;
    assert_eq!((s, v["errors"].as_array().unwrap().len()), (200, 1));
    let (s, v) = post(&b, "/api/diff", Some(json!({ "left": "flutter", "right": "flutter" }))).await;
    assert_eq!(s, 200);
    assert!(v["pixel"].is_null() && v["pixel_error"].is_string() && v["structure_error"].is_string());
    let (s, _) = post(&b, "/api/diff", Some(json!({ "left": "flutter", "right": "zzz" }))).await;
    assert_eq!(s, 400);
    let (s, _) =
        post(&b, "/api/diff", Some(json!({ "left": "flutter", "right": "flutter", "crop_top_pct": 150 }))).await;
    assert_eq!(s, 400);
    let (s, _) = get(&b, "/api/captures/0123abcd.png").await;
    assert_eq!(s, 404);
    let (s, _) = get(&b, "/api/logs?levels=loud").await;
    assert_eq!(s, 400);

    // Logs: buffered query plus the live stream.
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{}/ws", b.replacen("http", "ws", 1))).await.unwrap();
    let hello = next_of(&mut ws, "hello").await;
    assert_eq!(hello["state"]["panes"][0]["id"], "flutter");
    srv.session.logs().push(LogEntry::now("flutter", LogLevel::Warn, LogSource::Flutter, "Low memory"));
    srv.session.logs().push(LogEntry::now("flutter", LogLevel::Info, LogSource::Flutter, "tick"));
    let live = next_of(&mut ws, "log").await;
    assert_eq!((live["message"].as_str(), live["level"].as_str()), (Some("Low memory"), Some("warn")));
    let (_, v) = get(&b, "/api/logs?levels=warn,error&query=memory&pane_ids=flutter").await;
    assert_eq!(v["entries"].as_array().unwrap().len(), 1);
    let (_, v) = get(&b, "/api/logs?limit=1").await;
    assert_eq!(v["entries"][0]["message"], "tick");
    let r = client().delete(format!("{b}/api/logs")).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200);
    next_of(&mut ws, "logs_cleared").await;
    let (_, v) = get(&b, "/api/logs").await;
    assert_eq!(v["entries"].as_array().unwrap().len(), 0);

    // Stopping the server closes the WebSocket instead of hanging on it.
    srv.stop().await;
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(m)) = ws.next().await {
            if m.is_close() {
                break;
            }
        }
    })
    .await;
    assert!(end.is_ok(), "websocket not closed on shutdown");
}

const PAGE: &str = r#"<!doctype html><html><head><title>api</title>
<style>body{margin:0;background:#fff}@media (max-width:600px){.wide{display:none}}</style></head>
<body><h1>Dashboard test</h1><p class="wide">Wide only</p><button onclick="console.warn('tapped')">Tap me</button>
<script>console.error('api page error')</script></body></html>"#;

fn web(id: &str, base: &str, width: u32) -> PaneConfig {
    let mut p = PaneConfig::new(id, PaneKind::Web);
    p.url_base = Some(base.to_string());
    p.no_render = true;
    p.viewport = Some(Viewport { width, height: 500, device_scale_factor: 1.0, mobile: false, user_agent: None });
    p
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_with_chrome_panes() {
    if let Err(e) = wia::drivers::web::resolve_chrome_bin(None) {
        eprintln!("skipping chrome API test: {e}");
        return;
    }
    let site = common::serve(PAGE, 0).await;
    let artifacts = tempfile::tempdir().unwrap();
    let cfg = WiaConfig {
        artifacts_dir: artifacts.path().to_path_buf(),
        panes: vec![web("wide", &site, 900), web("narrow", &site, 400)],
        ..Default::default()
    };
    let srv = start(cfg).await;
    let b = srv.base.clone();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{}/ws", b.replacen("http", "ws", 1))).await.unwrap();
    next_of(&mut ws, "hello").await;

    let (s, v) = post(&b, "/api/navigate", Some(json!({ "url_or_path": "/", "capture": true }))).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["ok"], true, "{v}");
    assert!(v["new_errors"].to_string().contains("api page error"), "{v}");
    assert_eq!(v["capture"]["captures"].as_array().unwrap().len(), 2);
    let ev = next_of(&mut ws, "action").await;
    assert_eq!(ev["report"]["action"], "navigate");

    let (s, v) = post(&b, "/api/capture", Some(json!({ "pane_ids": ["narrow"] }))).await;
    assert_eq!(s, 200);
    let shot = &v["captures"][0];
    assert_eq!((shot["width"].as_u64(), shot["height"].as_u64()), (Some(400), Some(500)));
    let png = client().get(format!("{b}{}", shot["url"].as_str().unwrap())).send().await.unwrap();
    assert_eq!(png.headers()["content-type"], "image/png");
    assert!(png.bytes().await.unwrap().starts_with(b"\x89PNG"));
    let (_, panes) = get(&b, "/api/panes").await;
    assert_eq!(panes["panes"][1]["last_capture"]["id"], shot["id"]);

    let (s, v) =
        post(&b, "/api/act", Some(json!({ "action": { "type": "tap_target", "selector_or_text": "Tap me" } }))).await;
    assert_eq!((s, &v["ok"]), (200, &json!(true)), "{v}");
    let (s, v) = post(&b, "/api/act", Some(json!({ "action": { "type": "tap_ratio", "x_pct": 5, "y_pct": 5 } }))).await;
    assert_eq!((s, &v["ok"]), (200, &json!(true)), "{v}");

    let (s, v) = post(&b, "/api/diff", Some(json!({ "left": "wide", "right": "narrow", "tolerance": 8 }))).await;
    assert_eq!(s, 200, "{v}");
    let pct = v["pixel"]["diff_pct"].as_f64().unwrap();
    assert!(pct > 0.0, "different widths differ: {v}");
    assert_eq!(v["structure"]["only_in_left"], json!(["wide only"]));
    let hl = client().get(format!("{b}{}", v["pixel"]["highlight"]["url"].as_str().unwrap())).send().await.unwrap();
    assert_eq!(hl.status().as_u16(), 200);

    let (s, v) = post(&b, "/api/inspect", Some(json!({ "pane_ids": ["wide"], "max_lines": 5 }))).await;
    assert_eq!(s, 200);
    assert!(v["panes"][0]["ui_summary_lines"].to_string().contains("Dashboard test"));
    let (s, v) = post(&b, "/api/ui-tree", Some(json!({ "pane_ids": ["narrow"] }))).await;
    assert_eq!(s, 200);
    assert!(v[0]["node_count"].as_u64().unwrap() > 2);
    let (_, v) = get(&b, "/api/logs?levels=warn&query=tapped").await;
    assert!(!v["entries"].as_array().unwrap().is_empty(), "the tap's console.warn arrives as a log");

    let (s, v) = post(&b, "/api/configure", Some(json!({ "no_render": false }))).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["no_render"], false);
    assert!(v["panes"][0]["last_capture"].is_null(), "old captures belong to the old panes");
    next_of(&mut ws, "state").await;
    srv.stop().await;
}
