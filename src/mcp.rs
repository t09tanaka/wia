//! `wia mcp`: a Model Context Protocol server over stdio.
//!
//! One JSON-RPC 2.0 message per line on stdin, one per line on stdout.
//! stdout carries nothing else; logs go to stderr. Requests run
//! concurrently against one long-lived [`Session`], so the browser and log
//! streams are reused between tool calls.

use std::sync::Arc;

use base64::Engine;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::model::{Action, Scenario, ScenarioStep};
use crate::session::{CaptureRef, ConfigureRequest, DiffParams, LogQuery, Session};

/// Protocol revisions this server speaks, newest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const SERVER_INSTRUCTIONS: &str = "wia drives several panes (web viewports, iOS Simulator, Android emulator, \
Flutter) at once. Prefer the render-free tools first: navigate_all, act_all, inspect_fast and diff_structure \
take milliseconds and need no screenshots. Use capture_all and diff_panes only when the pixels matter. \
Paths given to navigate_all are joined onto each pane's url_base. Call list_targets to see the panes.";

fn pane_ids_schema() -> Value {
    json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "Pane ids to target (default: every pane). See list_targets."
    })
}

fn action_schema() -> Value {
    json!({
        "type": "object",
        "description": "What to do. `type` picks the action; the other fields belong to it.",
        "properties": {
            "type": {
                "type": "string",
                "enum": ["tap_ratio", "tap_target", "type_text", "scroll", "reload", "hot_reload", "wait_ms", "navigate"]
            },
            "x_pct": { "type": "number", "minimum": 0, "maximum": 100, "description": "tap_ratio: X in percent of the screen width" },
            "y_pct": { "type": "number", "minimum": 0, "maximum": 100, "description": "tap_ratio: Y in percent of the screen height" },
            "selector_or_text": { "type": "string", "description": "tap_target: CSS selector, accessibility / resource id, or visible text" },
            "text": { "type": "string", "description": "type_text: text typed into the focused element" },
            "dx": { "type": "number", "description": "scroll: horizontal delta (CSS px / points)" },
            "dy": { "type": "number", "description": "scroll: vertical delta (positive scrolls down)" },
            "ms": { "type": "integer", "minimum": 0, "description": "wait_ms: milliseconds to wait" },
            "url_or_path": { "type": "string", "description": "navigate: URL or path" }
        },
        "required": ["type"]
    })
}

fn diff_param_props() -> Value {
    json!({
        "crop_top_pct": { "type": "number", "minimum": 0, "maximum": 99, "description": "Percent of the height ignored at the top (status / URL bars)" },
        "crop_bottom_pct": { "type": "number", "minimum": 0, "maximum": 99, "description": "Percent of the height ignored at the bottom (home indicator / nav bar)" },
        "tolerance": { "type": "integer", "minimum": 0, "maximum": 255, "description": "Max per-channel difference still counted as equal (default 12)" },
        "normalize_size": { "type": "boolean", "description": "Scale the right image to the left image's size first (default true)" }
    })
}

/// The tool catalogue returned by `tools/list`.
pub fn tool_definitions() -> Vec<Value> {
    let mut diff_props = diff_param_props();
    diff_props["left"] = json!({ "type": "string", "description": "Left pane id" });
    diff_props["right"] = json!({ "type": "string", "description": "Right pane id" });
    diff_props["include_base64"] =
        json!({ "type": "boolean", "description": "Also return the red-highlight diff image inline (default false)" });
    vec![
        json!({
            "name": "list_targets",
            "description": "List what this machine can drive (Chrome, booted iOS simulators, Android devices and AVDs) and the current panes with their status, viewport and no_render setting.",
            "inputSchema": {
                "type": "object",
                "properties": { "include_devices": { "type": "boolean", "description": "Probe local devices too (default true; takes up to a second)" } }
            }
        }),
        json!({
            "name": "configure_panes",
            "description": "Restart the panes with a preset (`fast`: three render-free Chrome viewports; `default`: web + iOS Simulator + Android emulator) or a custom pane list, optionally forcing no_render on or off. The last navigation is replayed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "preset": { "type": "string", "enum": ["fast", "default"] },
                    "panes": {
                        "type": "array",
                        "description": "Custom panes instead of a preset",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "label": { "type": "string" },
                                "kind": { "type": "string", "enum": ["web", "ios_sim", "android_emu", "flutter_vm"] },
                                "url_base": { "type": "string" },
                                "no_render": { "type": "boolean" },
                                "device_id": { "type": "string" },
                                "flutter_vm_uri": { "type": "string" },
                                "app_id": { "type": "string" },
                                "viewport": {
                                    "type": "object",
                                    "properties": {
                                        "width": { "type": "integer" },
                                        "height": { "type": "integer" },
                                        "device_scale_factor": { "type": "number" },
                                        "mobile": { "type": "boolean" },
                                        "user_agent": { "type": "string" }
                                    },
                                    "required": ["width", "height"]
                                }
                            },
                            "required": ["id", "kind"]
                        }
                    },
                    "no_render": { "type": "boolean", "description": "Block images / media / fonts and disable animations on every pane" }
                }
            }
        }),
        json!({
            "name": "inspect_fast",
            "description": "Render-free snapshot of each pane: current URL, condensed UI tree (one `role: name` line per element) and recent error logs, with elapsed ms. No screenshots; the fastest way to see what is on screen.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_ids": pane_ids_schema(),
                    "max_lines": { "type": "integer", "minimum": 1, "description": "UI tree lines per pane (default 60)" }
                }
            }
        }),
        json!({
            "name": "diff_structure",
            "description": "Compare two panes' UI trees by visible text and labels, without rendering. Returns only_in_left, only_in_right, common_count and similarity_ratio (0–1).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "left": { "type": "string", "description": "Left pane id" },
                    "right": { "type": "string", "description": "Right pane id" },
                    "include_roles": { "type": "boolean", "description": "Also compare normalised roles such as button / link (default false)" }
                },
                "required": ["left", "right"]
            }
        }),
        json!({
            "name": "navigate_all",
            "description": "Open a URL or path on every pane (or pane_ids) at once. Paths are joined onto each pane's url_base. Returns per-pane results and error logs that appeared meanwhile; no screenshot unless capture is true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url_or_path": { "type": "string" },
                    "pane_ids": pane_ids_schema(),
                    "capture": { "type": "boolean", "description": "Screenshot every pane afterwards (default false)" }
                },
                "required": ["url_or_path"]
            }
        }),
        json!({
            "name": "act_all",
            "description": "Run one action on every pane (or pane_ids) at once: tap_ratio, tap_target, type_text, scroll, reload, hot_reload or wait_ms. Returns per-pane results and new error logs; no screenshot unless capture is true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": action_schema(),
                    "pane_ids": pane_ids_schema(),
                    "capture": { "type": "boolean", "description": "Screenshot every pane afterwards (default false)" }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "capture_all",
            "description": "Screenshot every pane (or pane_ids) at the same moment. Returns file paths, sizes and elapsed ms; with include_base64 the images are returned inline as well.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_ids": pane_ids_schema(),
                    "name": { "type": "string", "description": "File name prefix" },
                    "include_base64": { "type": "boolean", "description": "Return the PNGs as image content (default false)" }
                }
            }
        }),
        json!({
            "name": "diff_panes",
            "description": "Pixel diff of two panes captured at the same moment. Returns the differing percentage and pixel count and the path of a PNG with the differences in red.",
            "inputSchema": { "type": "object", "properties": diff_props, "required": ["left", "right"] }
        }),
        json!({
            "name": "get_logs",
            "description": "Buffered console / network / simulator / logcat / Flutter / start_cmd (proc) log lines, oldest first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_ids": pane_ids_schema(),
                    "levels": { "type": "array", "items": { "type": "string", "enum": ["error", "warn", "info", "debug"] }, "description": "Levels to keep (default all)" },
                    "query": { "type": "string", "description": "Case-insensitive regular expression on the message" },
                    "since_secs": { "type": "integer", "minimum": 0, "description": "Only lines from the last N seconds" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Newest N lines (default 200)" }
                }
            }
        }),
        json!({
            "name": "clear_logs",
            "description": "Empty every pane's log buffer.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "ui_tree",
            "description": "Full UI tree (id, role, label, text, bounds, children) of every pane or pane_ids. Larger than inspect_fast; use it when you need element ids or bounds.",
            "inputSchema": { "type": "object", "properties": { "pane_ids": pane_ids_schema() } }
        }),
        json!({
            "name": "run_scenario",
            "description": "Run steps in order and return a report. Steps: {step:\"act\", action:{...}, panes?}, {step:\"capture\", name}, {step:\"diff_pixels\", left, right, max_diff_pct?}, {step:\"diff_structure\", left, right, min_similarity?}, {step:\"expect_text\", text, panes?}, {step:\"expect_no_errors\", panes?}. Failing steps are recorded and the run continues.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "panes": pane_ids_schema(),
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "step": { "type": "string", "enum": ["act", "capture", "diff_pixels", "diff_structure", "expect_text", "expect_no_errors"] },
                                "action": action_schema()
                            },
                            "required": ["step"]
                        }
                    }
                },
                "required": ["steps"]
            }
        }),
    ]
}

/// A tool failure reported to the model (`isError: true`), not as a protocol error.
struct ToolError(String);

impl From<anyhow::Error> for ToolError {
    fn from(e: anyhow::Error) -> Self {
        ToolError(format!("{e:#}"))
    }
}

fn args<T: DeserializeOwned>(v: &Value) -> Result<T, ToolError> {
    let v = if v.is_null() { json!({}) } else { v.clone() };
    serde_json::from_value(v).map_err(|e| ToolError(format!("invalid arguments: {e}")))
}

fn text_result(v: &impl serde::Serialize) -> Value {
    let text = serde_json::to_string(v).unwrap_or_else(|e| format!("{{\"error\":\"serialising result: {e}\"}}"));
    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
}

fn with_images(mut result: Value, images: Vec<Value>) -> Value {
    if let Some(content) = result["content"].as_array_mut() {
        content.extend(images);
    }
    result
}

#[derive(Deserialize)]
struct PanesArg {
    #[serde(default)]
    pane_ids: Vec<String>,
}

#[derive(Deserialize)]
struct ListTargetsArgs {
    #[serde(default = "yes")]
    include_devices: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct InspectArgs {
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    max_lines: Option<usize>,
}

#[derive(Deserialize)]
struct StructureArgs {
    left: String,
    right: String,
    #[serde(default)]
    include_roles: bool,
}

#[derive(Deserialize)]
struct NavigateArgs {
    url_or_path: String,
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    capture: bool,
}

#[derive(Deserialize)]
struct ActArgs {
    action: Action,
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    capture: bool,
}

#[derive(Deserialize)]
struct CaptureArgs {
    #[serde(default)]
    pane_ids: Vec<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    include_base64: bool,
}

#[derive(Deserialize)]
struct DiffArgs {
    left: String,
    right: String,
    #[serde(flatten)]
    params: DiffParams,
    #[serde(default)]
    include_base64: bool,
}

#[derive(Deserialize)]
struct ScenarioArgs {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    panes: Vec<String>,
    steps: Vec<ScenarioStep>,
}

pub struct McpServer {
    session: Arc<Session>,
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

impl McpServer {
    pub fn new(session: Arc<Session>) -> Self {
        Self { session }
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Handle one raw line: a message or a batch. `None` when nothing is to be sent back.
    pub async fn handle_line(&self, line: &str) -> Option<Value> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Some(rpc_error(Value::Null, PARSE_ERROR, format!("parse error: {e}"))),
        };
        match msg {
            Value::Array(items) if items.is_empty() => Some(rpc_error(Value::Null, INVALID_REQUEST, "empty batch")),
            Value::Array(items) => {
                let replies: Vec<Value> =
                    futures_util::future::join_all(items.into_iter().map(|m| self.handle_message(m)))
                        .await
                        .into_iter()
                        .flatten()
                        .collect();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            m => self.handle_message(m).await,
        }
    }

    /// Handle one JSON-RPC message. Notifications and responses get no reply.
    pub async fn handle_message(&self, msg: Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(rpc_error(Value::Null, INVALID_REQUEST, "expected a JSON-RPC object"));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // A response to a request we never send, or garbage.
            return if obj.contains_key("result") || obj.contains_key("error") {
                None
            } else {
                Some(rpc_error(id.unwrap_or(Value::Null), INVALID_REQUEST, "missing `method`"))
            };
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return id.map(|id| rpc_error(id, INVALID_REQUEST, "`jsonrpc` must be \"2.0\""));
        }
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            // Notifications: `notifications/initialized`, `notifications/cancelled`, …
            tracing::debug!(method, "notification");
            return None;
        };
        let reply = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => self.tools_call(&params).await,
            "resources/list" => Ok(json!({ "resources": [] })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            other => Err((METHOD_NOT_FOUND, format!("method not found: {other}"))),
        };
        Some(match reply {
            Ok(result) => rpc_result(id, result),
            Err((code, message)) => rpc_error(id, code, message),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params["protocolVersion"].as_str().unwrap_or_default();
        let version = SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .find(|v| **v == requested)
            .copied()
            .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "wia", "version": env!("CARGO_PKG_VERSION") },
            "instructions": SERVER_INSTRUCTIONS,
        })
    }

    async fn tools_call(&self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(name) = params["name"].as_str() else {
            return Err((INVALID_PARAMS, "tools/call needs `name`".into()));
        };
        if !tool_definitions().iter().any(|t| t["name"] == name) {
            return Err((INVALID_PARAMS, format!("unknown tool: {name}")));
        }
        let arguments = &params["arguments"];
        Ok(match self.call_tool(name, arguments).await {
            Ok(v) => v,
            Err(ToolError(msg)) => json!({ "content": [{ "type": "text", "text": msg }], "isError": true }),
        })
    }

    fn image_blocks(&self, captures: &[&CaptureRef]) -> Vec<Value> {
        let b64 = base64::engine::general_purpose::STANDARD;
        captures
            .iter()
            .filter_map(|c| self.session.capture_png(&c.id))
            .map(|png| json!({ "type": "image", "data": b64.encode(png.as_slice()), "mimeType": "image/png" }))
            .collect()
    }

    async fn call_tool(&self, name: &str, a: &Value) -> Result<Value, ToolError> {
        let s = &self.session;
        Ok(match name {
            "list_targets" => {
                let ListTargetsArgs { include_devices } = args(a)?;
                let state = s.state().await?;
                let devices = if include_devices { Some(s.devices().await) } else { None };
                text_result(&json!({ "panes": state, "devices": devices }))
            }
            "configure_panes" => {
                let req: ConfigureRequest = args(a)?;
                text_result(&s.configure(&req).await?)
            }
            "inspect_fast" => {
                let InspectArgs { pane_ids, max_lines } = args(a)?;
                text_result(&s.inspect(&pane_ids, max_lines.unwrap_or(60)).await?)
            }
            "diff_structure" => {
                let StructureArgs { left, right, include_roles } = args(a)?;
                text_result(&s.diff_structure(&left, &right, include_roles).await?)
            }
            "navigate_all" => {
                let NavigateArgs { url_or_path, pane_ids, capture } = args(a)?;
                text_result(&s.navigate(&url_or_path, &pane_ids, capture).await?)
            }
            "act_all" => {
                let ActArgs { action, pane_ids, capture } = args(a)?;
                text_result(&s.act(&action, &pane_ids, capture).await?)
            }
            "capture_all" => {
                let CaptureArgs { pane_ids, name, include_base64 } = args(a)?;
                let report = s.capture(&pane_ids, name.as_deref()).await?;
                let images = if include_base64 {
                    self.image_blocks(&report.captures.iter().collect::<Vec<_>>())
                } else {
                    vec![]
                };
                with_images(text_result(&report), images)
            }
            "diff_panes" => {
                let DiffArgs { left, right, params, include_base64 } = args(a)?;
                let report = s.diff_pixels(&left, &right, &params).await?;
                let images = if include_base64 { self.image_blocks(&[&report.highlight]) } else { vec![] };
                with_images(text_result(&report), images)
            }
            "get_logs" => {
                let mut q: LogQuery = args(a)?;
                q.limit = Some(q.limit.unwrap_or(200));
                let entries = s.query_logs(&q)?;
                text_result(&json!({ "count": entries.len(), "entries": entries }))
            }
            "clear_logs" => {
                s.clear_logs();
                text_result(&json!({ "ok": true }))
            }
            "ui_tree" => {
                let PanesArg { pane_ids } = args(a)?;
                text_result(&s.ui_trees(&pane_ids).await?)
            }
            "run_scenario" => {
                let ScenarioArgs { name, panes, steps } = args(a)?;
                let scenario =
                    Scenario { name: name.unwrap_or_else(|| "mcp".into()), description: String::new(), panes, steps };
                text_result(&s.run_scenario(&scenario).await?)
            }
            other => return Err(ToolError(format!("unknown tool: {other}"))),
        })
    }
}

/// Serve MCP on `input` / `output` until `input` reaches EOF, then stop the panes.
pub async fn serve<R, W>(server: Arc<McpServer>, input: R, output: W) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut output = output;
        while let Some(v) = rx.recv().await {
            let mut line = serde_json::to_string(&v).unwrap_or_default();
            line.push('\n');
            if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    let mut lines = BufReader::new(input).lines();
    let mut tasks = JoinSet::new();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let server = server.clone();
        let tx = tx.clone();
        tasks.spawn(async move {
            if let Some(reply) = server.handle_line(&line).await {
                let _ = tx.send(reply);
            }
        });
        // Reap finished requests so the set does not grow without bound.
        while tasks.try_join_next().is_some() {}
    }
    while tasks.join_next().await.is_some() {}
    drop(tx);
    let _ = writer.await;
    server.session.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PaneConfig, WiaConfig};
    use crate::model::{LogEntry, LogLevel, LogSource, PaneKind};

    fn server() -> McpServer {
        let mut cfg = WiaConfig::default();
        let mut f = PaneConfig::new("flutter", PaneKind::FlutterVm);
        f.flutter_vm_uri = Some("ws://127.0.0.1:9/x=/ws".into());
        cfg.panes = vec![f];
        McpServer::new(Session::new(cfg, "config"))
    }

    async fn call(s: &McpServer, msg: Value) -> Value {
        s.handle_message(msg).await.expect("a reply")
    }

    async fn tool(s: &McpServer, name: &str, arguments: Value) -> Value {
        let r =
            call(s, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}}))
                .await;
        r["result"].clone()
    }

    fn tool_json(result: &Value) -> Value {
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn twelve_tools_with_object_schemas() {
        let tools = tool_definitions();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "list_targets",
                "configure_panes",
                "inspect_fast",
                "diff_structure",
                "navigate_all",
                "act_all",
                "capture_all",
                "diff_panes",
                "get_logs",
                "clear_logs",
                "ui_tree",
                "run_scenario"
            ]
        );
        for t in &tools {
            assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
            assert!(t["description"].as_str().unwrap().len() > 20);
            for req in t["inputSchema"]["required"].as_array().into_iter().flatten() {
                let req = req.as_str().unwrap();
                assert!(t["inputSchema"]["properties"].get(req).is_some(), "{}: required {req} undeclared", t["name"]);
            }
        }
    }

    #[tokio::test]
    async fn initialize_negotiates_the_version() {
        let s = server();
        for (asked, got) in [("2024-11-05", "2024-11-05"), ("2025-03-26", "2025-03-26"), ("1999-01-01", "2025-06-18")] {
            let r = call(
                &s,
                json!({"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":asked,"capabilities":{},"clientInfo":{"name":"t","version":"0"}}}),
            )
            .await;
            assert_eq!(r["id"], "a");
            assert_eq!(r["result"]["protocolVersion"], got);
            assert_eq!(r["result"]["serverInfo"]["name"], "wia");
            assert!(r["result"]["capabilities"]["tools"].is_object());
        }
    }

    #[tokio::test]
    async fn protocol_edges() {
        let s = server();
        assert!(s.handle_message(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await.is_none());
        assert!(s.handle_message(json!({"jsonrpc":"2.0","id":5,"result":{}})).await.is_none());
        let r = call(&s, json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await;
        assert_eq!(r["result"], json!({}));
        let r = call(&s, json!({"jsonrpc":"2.0","id":3,"method":"nope"})).await;
        assert_eq!(r["error"]["code"], METHOD_NOT_FOUND);
        let r = call(&s, json!({"jsonrpc":"1.0","id":4,"method":"ping"})).await;
        assert_eq!(r["error"]["code"], INVALID_REQUEST);
        let r = s.handle_line("{not json").await.unwrap();
        assert_eq!((r["error"]["code"].as_i64(), &r["id"]), (Some(PARSE_ERROR), &Value::Null));
        let r = s
            .handle_line(
                r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
            )
            .await
            .unwrap();
        assert_eq!(r.as_array().unwrap().len(), 1);
        let r = call(&s, json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"zzz"}})).await;
        assert_eq!(r["error"]["code"], INVALID_PARAMS);
        let r = call(&s, json!({"jsonrpc":"2.0","id":7,"method":"tools/list"})).await;
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 12);
    }

    #[tokio::test]
    async fn tools_report_failures_as_is_error() {
        let s = server();
        let r = tool(&s, "diff_structure", json!({"left":"flutter"})).await;
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("invalid arguments"));
        let r =
            tool(&s, "act_all", json!({"action":{"type":"tap_ratio","x_pct":10,"y_pct":10},"pane_ids":["nope"]})).await;
        assert_eq!(r["isError"], true);
        let r = tool(&s, "get_logs", json!({"query":"("})).await;
        assert_eq!(r["isError"], true);
        let r = tool(&s, "configure_panes", json!({"preset":"bogus"})).await;
        assert_eq!(r["isError"], true);
    }

    #[tokio::test]
    async fn tools_work_on_unavailable_panes() {
        let s = server();
        let r = tool(&s, "list_targets", json!({"include_devices": false})).await;
        assert_eq!(r["isError"], false);
        let v = tool_json(&r);
        assert_eq!(v["panes"]["panes"][0]["status"], "unavailable");
        assert!(v["devices"].is_null());

        let v = tool_json(&tool(&s, "inspect_fast", json!({})).await);
        assert_eq!(v["panes"][0]["status"], "unavailable");

        let v = tool_json(&tool(&s, "act_all", json!({"action":{"type":"wait_ms","ms":1}})).await);
        assert_eq!(v["ok"], false);

        s.session().logs().push(LogEntry::now("flutter", LogLevel::Error, LogSource::Flutter, "kaboom"));
        s.session().logs().push(LogEntry::now("flutter", LogLevel::Info, LogSource::Flutter, "fine"));
        let v = tool_json(&tool(&s, "get_logs", json!({"levels":["error"]})).await);
        assert_eq!(v["count"], 1);
        assert_eq!(v["entries"][0]["message"], "kaboom");
        assert_eq!(tool(&s, "clear_logs", json!({})).await["isError"], false);
        assert_eq!(tool_json(&tool(&s, "get_logs", Value::Null).await)["count"], 0);

        let v = tool_json(&tool(&s, "ui_tree", json!({})).await);
        assert!(v[0]["error"].is_string());
        let v = tool_json(&tool(&s, "capture_all", json!({"include_base64": true})).await);
        assert_eq!(v["errors"].as_array().unwrap().len(), 1);
        let v = tool_json(
            &tool(&s, "run_scenario", json!({"steps":[{"step":"expect_no_errors"},{"step":"expect_text","text":"x"}]}))
                .await,
        );
        assert_eq!(v["steps"][0]["ok"], true);
        assert_eq!(v["steps"][1]["ok"], false);
        assert_eq!(v["passed"], false);
        s.session().shutdown().await;
    }

    #[tokio::test]
    async fn serve_answers_each_line_and_stops_on_eof() {
        let s = Arc::new(server());
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n"
        );
        let (out_w, mut out_r) = tokio::io::duplex(1 << 20);
        serve(s, input.as_bytes(), out_w).await.unwrap();
        let mut buf = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut out_r, &mut buf).await.unwrap();
        let replies: Vec<Value> = buf.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(replies.len(), 2);
        let mut ids: Vec<i64> = replies.iter().map(|r| r["id"].as_i64().unwrap()).collect();
        ids.sort();
        assert_eq!(ids, [1, 2]);
    }
}
