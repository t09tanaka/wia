//! Flutter VM Service bridge (JSON-RPC 2.0 over WebSocket).
//!
//! Used directly by `flutter_vm` panes and as a helper by iOS / Android / web
//! panes that set `flutter_vm_uri`, for hot reload, semantics trees and logs.

use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use super::web::{Cdp, CdpEvent};
use super::TargetDriver;
use crate::error::WiaError;
use crate::logs::LogSink;
use crate::model::{Bounds, LogEntry, LogLevel, LogSource, PaneKind, UiNode};

/// Turn what `flutter run` prints (`http://127.0.0.1:PORT/TOKEN=/`, possibly a
/// DevTools link) into the VM Service WebSocket URL.
pub fn normalize_vm_uri(uri: &str) -> Result<String> {
    let mut u = url::Url::parse(uri.trim()).with_context(|| format!("invalid flutter_vm_uri {uri}"))?;
    // DevTools links carry the service URI in a `uri` query parameter.
    if let Some((_, inner)) = u.query_pairs().find(|(k, _)| k == "uri") {
        return normalize_vm_uri(&inner);
    }
    u.set_fragment(None);
    u.set_query(None);
    let scheme = match u.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        s => bail!("unsupported flutter_vm_uri scheme {s}"),
    };
    let mut path = u.path().to_string();
    if !path.ends_with('/') && !path.ends_with("/ws") {
        path.push('/');
    }
    if !path.ends_with("/ws") {
        path.push_str("ws");
    }
    let host = u.host_str().ok_or_else(|| anyhow!("flutter_vm_uri has no host"))?;
    let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!("{scheme}://{host}{port}{path}"))
}

/// Map semantics flags onto a role.
fn role_from_flags(flags: &[String]) -> &'static str {
    let has = |f: &str| flags.iter().any(|x| x == f);
    if has("isTextField") {
        "textbox"
    } else if has("isButton") {
        "button"
    } else if has("isLink") {
        "link"
    } else if has("isHeader") {
        "heading"
    } else if has("isImage") {
        "image"
    } else if has("hasCheckedState") || has("hasToggledState") {
        "checkbox"
    } else if has("isSlider") {
        "slider"
    } else {
        ""
    }
}

fn parse_rect(s: &str) -> Option<Bounds> {
    let inner = s.strip_prefix("Rect.fromLTRB(")?;
    let inner = &inner[..inner.find(')')?];
    let v: Vec<f64> = inner.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    (v.len() == 4).then(|| Bounds { x: v[0], y: v[1], width: v[2] - v[0], height: v[3] - v[1] })
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix('"').unwrap_or(s);
    let s = s.strip_suffix('"').unwrap_or(s);
    s.to_string()
}

/// Parse the text of `ext.flutter.debugDumpSemanticsTreeInTraversalOrder`.
///
/// Rects are relative to the parent; bounds here add the parent's origin and
/// ignore any further transform, so they are approximate.
pub fn parse_semantics_dump(text: &str) -> Result<UiNode> {
    if text.contains("Semantics not generated") {
        bail!("semantics are not enabled in the app (turn on an accessibility service, or wrap the app with `SemanticsBinding.instance.ensureSemantics()`)");
    }
    struct Raw {
        depth: usize,
        parent: Option<usize>,
        node: UiNode,
        flags: Vec<String>,
    }
    let mut nodes: Vec<Raw> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut pending: Option<(String, String)> = None; // multi-line quoted property
    for line in text.lines() {
        let content = line.trim_start_matches(|c: char| c.is_whitespace() || "│├└─┊╎┆".contains(c));
        if let Some(byte_pos) = line.find("SemanticsNode#") {
            let depth = line[..byte_pos].chars().count();
            let id_part = &line[byte_pos + "SemanticsNode#".len()..];
            let id: String = id_part.chars().take_while(|c| c.is_ascii_digit()).collect();
            while let Some(&top) = stack.last() {
                if nodes[top].depth >= depth {
                    stack.pop();
                } else {
                    break;
                }
            }
            let parent = stack.last().copied();
            nodes.push(Raw {
                depth,
                parent,
                node: UiNode { id: format!("semantics#{id}"), ..Default::default() },
                flags: Vec::new(),
            });
            stack.push(nodes.len() - 1);
            pending = None;
            continue;
        }
        let Some(cur) = nodes.last_mut() else { continue };
        if let Some((key, mut acc)) = pending.take() {
            if !acc.is_empty() {
                acc.push('\n');
            }
            acc.push_str(content);
            if acc.len() > 1 && acc.starts_with('"') && acc.ends_with('"') {
                set_prop(&mut cur.node, &key, &unquote(&acc));
            } else {
                pending = Some((key, acc));
            }
            continue;
        }
        if let Some(b) = parse_rect(content) {
            cur.node.bounds = b;
        } else if let Some((key, value)) = content.split_once(':') {
            let key = key.trim();
            let value = value.trim();
            match key {
                "label" | "value" | "hint" | "tooltip" => {
                    if value.is_empty() {
                        pending = Some((key.to_string(), String::new()));
                    } else if value.starts_with('"') && (value.len() == 1 || !value.ends_with('"')) {
                        pending = Some((key.to_string(), value.to_string()));
                    } else {
                        set_prop(&mut cur.node, key, &unquote(value));
                    }
                }
                "flags" => {
                    cur.flags = value.split(',').map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect()
                }
                _ => {}
            }
        }
    }
    if nodes.is_empty() {
        bail!("no SemanticsNode found in dump");
    }
    // Absolute-ish bounds and roles.
    for i in 0..nodes.len() {
        let (px, py) = match nodes[i].parent {
            Some(p) => (nodes[p].node.bounds.x, nodes[p].node.bounds.y),
            None => (0.0, 0.0),
        };
        let raw = &mut nodes[i];
        raw.node.bounds.x += px;
        raw.node.bounds.y += py;
        let role = role_from_flags(&raw.flags);
        raw.node.role = if !role.is_empty() {
            role.to_string()
        } else if !raw.node.label.is_empty() || !raw.node.text.is_empty() {
            "text".to_string()
        } else {
            "group".to_string()
        };
    }
    // Assemble children bottom-up (children always come after their parent).
    let mut built: Vec<Option<UiNode>> = nodes.iter().map(|r| Some(r.node.clone())).collect();
    for i in (1..nodes.len()).rev() {
        if let Some(p) = nodes[i].parent {
            let child = built[i].take().expect("child built once");
            built[p].as_mut().expect("parent present").children.insert(0, child);
        }
    }
    let roots: Vec<UiNode> = built.into_iter().flatten().collect();
    Ok(if roots.len() == 1 {
        roots.into_iter().next().expect("one root")
    } else {
        UiNode { id: "semantics".into(), role: "group".into(), children: roots, ..Default::default() }
    })
}

fn set_prop(n: &mut UiNode, key: &str, value: &str) {
    match key {
        "label" | "tooltip" if n.label.is_empty() => n.label = value.to_string(),
        "value" => n.text = value.to_string(),
        "hint" if n.label.is_empty() => n.label = value.to_string(),
        _ => {}
    }
}

/// Map a VM Service `streamNotify` event onto a log entry.
pub fn vm_event_to_log(pane_id: &str, params: &Value) -> Vec<LogEntry> {
    let stream = params["streamId"].as_str().unwrap_or("");
    let event = &params["event"];
    match stream {
        "Stdout" | "Stderr" => {
            let bytes = event["bytes"].as_str().unwrap_or("");
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(bytes) else { return Vec::new() };
            let level = if stream == "Stderr" { LogLevel::Error } else { LogLevel::Info };
            String::from_utf8_lossy(&raw)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| LogEntry::now(pane_id, level, LogSource::Flutter, l.trim_end()))
                .collect()
        }
        "Extension" => {
            let kind = event["extensionKind"].as_str().unwrap_or("");
            let data = &event["extensionData"];
            if kind == "Flutter.Error" {
                let msg = data["renderedErrorText"]
                    .as_str()
                    .or_else(|| data["description"].as_str())
                    .unwrap_or("Flutter error")
                    .trim()
                    .to_string();
                vec![LogEntry::now(pane_id, LogLevel::Error, LogSource::Flutter, msg)]
            } else if kind.is_empty() {
                Vec::new()
            } else {
                vec![LogEntry::now(pane_id, LogLevel::Debug, LogSource::Flutter, kind.to_string())]
            }
        }
        _ => Vec::new(),
    }
}

/// A live VM Service connection.
pub struct FlutterBridge {
    rpc: Arc<Cdp>,
    log_task: JoinHandle<()>,
    pane_id: String,
}

impl FlutterBridge {
    pub async fn connect(uri: &str, pane_id: &str, sink: LogSink) -> Result<Self> {
        let ws = normalize_vm_uri(uri)?;
        let rpc = Cdp::connect_jsonrpc(&ws).await.with_context(|| format!("connecting to Flutter VM Service {ws}"))?;
        let log_task = {
            let mut rx: broadcast::Receiver<CdpEvent> = rpc.subscribe();
            let pane = pane_id.to_string();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) if ev.method == "streamNotify" => {
                            for e in vm_event_to_log(&pane, &ev.params) {
                                sink.push(e);
                            }
                        }
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        };
        for stream in ["Stdout", "Stderr", "Extension"] {
            // 103 = already subscribed; anything else is worth a debug line only.
            if let Err(e) = rpc.call("streamListen", json!({ "streamId": stream })).await {
                tracing::debug!(%e, stream, "streamListen failed");
            }
        }
        Ok(Self { rpc, log_task, pane_id: pane_id.to_string() })
    }

    /// The UI isolate (the one running `main`), looked up fresh each time
    /// because hot restart replaces it.
    pub async fn main_isolate(&self) -> Result<String> {
        let vm = self.rpc.call("getVM", json!({})).await?;
        let isolates = vm["isolates"].as_array().cloned().unwrap_or_default();
        let pick = isolates
            .iter()
            .find(|i| i["name"].as_str().is_some_and(|n| n.contains("main")))
            .or_else(|| isolates.first())
            .ok_or_else(|| anyhow!("Flutter VM has no isolates"))?;
        pick["id"].as_str().map(String::from).ok_or_else(|| anyhow!("isolate without id"))
    }

    pub async fn hot_reload(&self) -> Result<()> {
        let isolate = self.main_isolate().await?;
        let report = self.rpc.call("reloadSources", json!({ "isolateId": isolate })).await?;
        if report["success"].as_bool() == Some(false) {
            let notices = report["notices"].to_string();
            bail!("hot reload rejected: {notices}");
        }
        self.rpc.call("ext.flutter.reassemble", json!({ "isolateId": isolate })).await?;
        Ok(())
    }

    pub async fn ui_tree(&self) -> Result<UiNode> {
        let isolate = self.main_isolate().await?;
        let r = self
            .rpc
            .call("ext.flutter.debugDumpSemanticsTreeInTraversalOrder", json!({ "isolateId": isolate }))
            .await?;
        let text = r["data"].as_str().ok_or_else(|| anyhow!("semantics dump returned no data"))?;
        parse_semantics_dump(text)
    }

    pub async fn shutdown(&self) {
        self.log_task.abort();
        self.rpc.close().await;
    }
}

impl Drop for FlutterBridge {
    fn drop(&mut self) {
        self.log_task.abort();
    }
}

/// A pane that is only a VM Service connection: hot reload, semantics and logs.
pub struct FlutterDriver {
    pane_id: String,
    bridge: FlutterBridge,
}

impl FlutterDriver {
    pub async fn start(pane_id: &str, uri: &str, sink: LogSink) -> Result<Self> {
        Ok(Self { pane_id: pane_id.to_string(), bridge: FlutterBridge::connect(uri, pane_id, sink).await? })
    }

    fn unsupported(&self, op: &str) -> anyhow::Error {
        WiaError::unsupported(
            &self.pane_id,
            op,
            "a flutter_vm pane has no device; use an ios_sim / android_emu pane with flutter_vm_uri",
        )
        .into()
    }
}

#[async_trait]
impl TargetDriver for FlutterDriver {
    fn pane_id(&self) -> &str {
        &self.pane_id
    }
    fn kind(&self) -> PaneKind {
        PaneKind::FlutterVm
    }
    async fn navigate(&self, _url: &str) -> Result<()> {
        Err(self.unsupported("navigate"))
    }
    async fn tap_ratio(&self, _x: f64, _y: f64) -> Result<()> {
        Err(self.unsupported("tap"))
    }
    async fn tap_target(&self, _t: &str) -> Result<()> {
        Err(self.unsupported("tap"))
    }
    async fn type_text(&self, _t: &str) -> Result<()> {
        Err(self.unsupported("type"))
    }
    async fn scroll(&self, _dx: f64, _dy: f64) -> Result<()> {
        Err(self.unsupported("scroll"))
    }
    async fn reload(&self) -> Result<()> {
        self.bridge.hot_reload().await
    }
    async fn hot_reload(&self) -> Result<()> {
        self.bridge.hot_reload().await
    }
    async fn screenshot(&self) -> Result<Vec<u8>> {
        Err(self.unsupported("screenshot"))
    }
    async fn ui_tree(&self) -> Result<UiNode> {
        self.bridge.ui_tree().await
    }
    async fn shutdown(&self) {
        self.bridge.shutdown().await;
    }
}

impl FlutterBridge {
    pub fn pane_id(&self) -> &str {
        &self.pane_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = r#"SemanticsNode#0
 │ Rect.fromLTRB(0.0, 0.0, 1179.0, 2556.0)
 │
 └─SemanticsNode#1
   │ Rect.fromLTRB(0.0, 0.0, 393.0, 852.0) scaled by 3.0x
   │ textDirection: ltr
   │
   └─SemanticsNode#2
     │ Rect.fromLTRB(0.0, 0.0, 393.0, 852.0)
     │ flags: scopesRoute
     │
     ├─SemanticsNode#5
     │   Rect.fromLTRB(16.0, 100.0, 200.0, 148.0)
     │   actions: tap
     │   flags: isButton, hasEnabledState, isEnabled, isFocusable
     │   label: "Sign in"
     │   textDirection: ltr
     │
     ├─SemanticsNode#6
     │   Rect.fromLTRB(16.0, 160.0, 377.0, 220.0)
     │   flags: isTextField, isFocusable
     │   label: "Email"
     │   value: "someone@example.com"
     │
     └─SemanticsNode#7
         Rect.fromLTRB(16.0, 240.0, 377.0, 300.0)
         label:
           "Welcome
           back"
"#;

    #[test]
    fn semantics_dump_becomes_tree() {
        let root = parse_semantics_dump(DUMP).unwrap();
        assert_eq!(root.id, "semantics#0");
        assert_eq!(root.count(), 6);
        let route = &root.children[0].children[0];
        assert_eq!(route.id, "semantics#2");
        assert_eq!(route.children.len(), 3);
        let button = &route.children[0];
        assert_eq!((button.role.as_str(), button.label.as_str()), ("button", "Sign in"));
        assert_eq!(
            (button.bounds.x, button.bounds.y, button.bounds.width, button.bounds.height),
            (16.0, 100.0, 184.0, 48.0)
        );
        let field = &route.children[1];
        assert_eq!(
            (field.role.as_str(), field.label.as_str(), field.text.as_str()),
            ("textbox", "Email", "someone@example.com")
        );
        let multi = &route.children[2];
        assert_eq!(multi.role, "text");
        assert!(multi.label.starts_with("Welcome") && multi.label.ends_with("back"));
        assert_eq!(root.find("sign in").unwrap().id, "semantics#5");
    }

    #[test]
    fn semantics_dump_errors() {
        assert!(parse_semantics_dump("Semantics not generated.\n").is_err());
        assert!(parse_semantics_dump("").is_err());
    }

    #[test]
    fn vm_uri_normalization() {
        assert_eq!(normalize_vm_uri("http://127.0.0.1:50300/abCD12=/").unwrap(), "ws://127.0.0.1:50300/abCD12=/ws");
        assert_eq!(normalize_vm_uri("http://127.0.0.1:50300/abCD12=").unwrap(), "ws://127.0.0.1:50300/abCD12=/ws");
        assert_eq!(normalize_vm_uri("ws://127.0.0.1:50300/abCD12=/ws").unwrap(), "ws://127.0.0.1:50300/abCD12=/ws");
        assert_eq!(
            normalize_vm_uri("http://127.0.0.1:9100?uri=http://127.0.0.1:50300/abCD12=/").unwrap(),
            "ws://127.0.0.1:50300/abCD12=/ws"
        );
        assert!(normalize_vm_uri("not a uri").is_err());
    }

    #[test]
    fn vm_stream_events_become_logs() {
        let out = base64::engine::general_purpose::STANDARD.encode("flutter: hello\n\nflutter: world\n");
        let logs = vm_event_to_log("app", &json!({ "streamId": "Stdout", "event": { "bytes": out } }));
        assert_eq!(logs.len(), 2);
        assert_eq!(
            (logs[0].level, logs[0].source, logs[0].message.as_str()),
            (LogLevel::Info, LogSource::Flutter, "flutter: hello")
        );
        let err = base64::engine::general_purpose::STANDARD.encode("boom\n");
        assert_eq!(
            vm_event_to_log("app", &json!({ "streamId": "Stderr", "event": { "bytes": err } }))[0].level,
            LogLevel::Error
        );
        let fe = vm_event_to_log(
            "app",
            &json!({ "streamId": "Extension", "event": { "extensionKind": "Flutter.Error", "extensionData": { "renderedErrorText": "RenderFlex overflowed" } } }),
        );
        assert_eq!((fe[0].level, fe[0].message.as_str()), (LogLevel::Error, "RenderFlex overflowed"));
        assert!(vm_event_to_log("app", &json!({ "streamId": "GC", "event": {} })).is_empty());
    }
}
