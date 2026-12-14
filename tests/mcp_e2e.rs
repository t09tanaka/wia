//! `wia mcp --preset fast` as a real process: JSON-RPC over its stdin / stdout
//! against a local page in three Chrome viewports. Skipped without Chrome.

use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

mod common;

const PAGE: &str = r#"<!doctype html><html><head><meta name="viewport" content="width=device-width">
<title>mcp e2e</title>
<style>@media (max-width:600px){.wide{display:none}}</style></head>
<body>
<h1>Checkout</h1>
<p class="wide">Desktop only banner</p>
<button id="pay" onclick="document.getElementById('out').textContent='paid'">Pay now</button>
<div id="out">waiting</div>
<script>console.error('e2e page error');</script>
</body></html>"#;

const READ_TIMEOUT: Duration = Duration::from_secs(60);

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: i64,
}

impl Client {
    async fn send(&mut self, msg: Value) {
        let mut line = msg.to_string();
        line.push('\n');
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }

    /// Next line of stdout; every line must be a JSON-RPC 2.0 message.
    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(READ_TIMEOUT, self.stdout.next_line())
            .await
            .expect("timed out waiting for the server")
            .unwrap()
            .expect("server closed stdout");
        let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("non JSON on stdout ({e}): {line}"));
        assert_eq!(v["jsonrpc"], "2.0", "{line}");
        v
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })).await;
        let reply = self.recv().await;
        assert_eq!(reply["id"], id, "{reply}");
        assert!(reply.get("error").is_none(), "{method} failed: {reply}");
        reply["result"].clone()
    }

    /// Call a tool, assert it succeeded and return (parsed JSON text, all content blocks).
    async fn tool(&mut self, name: &str, arguments: Value) -> (Value, Vec<Value>) {
        let t = Instant::now();
        let r = self.request("tools/call", json!({ "name": name, "arguments": arguments })).await;
        let content = r["content"].as_array().cloned().unwrap_or_default();
        let text = content[0]["text"].as_str().unwrap_or_default().to_string();
        assert_eq!(r["isError"], false, "{name}: {text}");
        eprintln!("[mcp-e2e] {name}: {} ms", t.elapsed().as_millis());
        (serde_json::from_str(&text).unwrap(), content)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_server_drives_three_panes() {
    if let Err(e) = wia::drivers::web::resolve_chrome_bin(None) {
        eprintln!("skipping mcp e2e test: {e}");
        return;
    }
    let base = common::serve(PAGE, 0).await;
    let workdir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_wia"))
        .args(["--preset", "fast", "mcp"])
        .current_dir(workdir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stdin = child.stdin.take();
    let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut c = Client { child, stdin, stdout, next_id: 0 };

    let t = Instant::now();
    let init = c
        .request(
            "initialize",
            json!({ "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "e2e", "version": "0" } }),
        )
        .await;
    assert_eq!(init["protocolVersion"], "2025-03-26");
    assert!(t.elapsed() < Duration::from_secs(5), "initialize must not wait for the browser");
    c.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;

    let tools = c.request("tools/list", json!({})).await;
    assert_eq!(tools["tools"].as_array().unwrap().len(), 12);

    let (targets, _) = c.tool("list_targets", json!({ "include_devices": false })).await;
    let ids: Vec<&str> =
        targets["panes"]["panes"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["desktop", "iphone", "pixel"]);
    assert_eq!(targets["panes"]["no_render"], true);

    let url = format!("{base}/");
    let (nav, _) = c.tool("navigate_all", json!({ "url_or_path": url })).await;
    assert_eq!(nav["ok"], true, "{nav}");
    assert_eq!(nav["outcomes"].as_array().unwrap().len(), 3);
    assert!(nav.get("capture").is_none(), "no screenshot by default");

    let (snap, _) = c.tool("inspect_fast", json!({})).await;
    for p in snap["panes"].as_array().unwrap() {
        assert_eq!(p["status"], "ready", "{p}");
        assert_eq!(p["current_url"], url.as_str());
        let lines = p["ui_summary_lines"].to_string();
        assert!(lines.contains("Checkout") && lines.contains("Pay now"), "{lines}");
    }

    let (sd, _) = c.tool("diff_structure", json!({ "left": "desktop", "right": "iphone" })).await;
    assert!(sd["only_in_left"].to_string().contains("desktop only banner"), "{sd}");
    assert_eq!(sd["only_in_right"].as_array().unwrap().len(), 0, "{sd}");
    let ratio = sd["similarity_ratio"].as_f64().unwrap();
    assert!(ratio > 0.5 && ratio < 1.0, "{ratio}");

    let (act, _) =
        c.tool("act_all", json!({ "action": { "type": "tap_target", "selector_or_text": "Pay now" } })).await;
    assert_eq!(act["ok"], true, "{act}");

    let (cap, content) = c.tool("capture_all", json!({ "include_base64": true })).await;
    let caps = cap["captures"].as_array().unwrap();
    assert_eq!(caps.len(), 3, "{cap}");
    for shot in caps {
        assert!(std::path::Path::new(shot["path"].as_str().unwrap()).is_file());
        assert!(shot["width"].as_u64().unwrap() > 0);
    }
    let images: Vec<&Value> = content.iter().filter(|b| b["type"] == "image").collect();
    assert_eq!(images.len(), 3);
    assert_eq!(images[0]["mimeType"], "image/png");

    let (px, content) = c
        .tool(
            "diff_panes",
            json!({ "left": "iphone", "right": "pixel", "crop_top_pct": 0, "tolerance": 16, "include_base64": true }),
        )
        .await;
    let pct = px["diff_pct"].as_f64().unwrap();
    assert!((0.0..=100.0).contains(&pct), "{px}");
    assert!(std::path::Path::new(px["highlight"]["path"].as_str().unwrap()).is_file());
    assert!(content.iter().any(|b| b["type"] == "image"));

    let (logs, _) = c.tool("get_logs", json!({ "levels": ["error"], "query": "E2E PAGE" })).await;
    assert!(logs["count"].as_u64().unwrap() >= 3, "{logs}");

    let (tree, _) = c.tool("ui_tree", json!({ "pane_ids": ["desktop"] })).await;
    assert!(tree[0]["tree"].to_string().contains("paid"), "the tap reached the page");

    let (report, _) = c
        .tool(
            "run_scenario",
            json!({ "name": "e2e", "steps": [
                { "step": "act", "action": { "type": "reload" } },
                { "step": "expect_text", "text": "Pay now" },
                { "step": "diff_structure", "left": "iphone", "right": "pixel", "min_similarity": 0.9 }
            ] }),
        )
        .await;
    assert_eq!(report["passed"], true, "{report}");

    let (cleared, _) = c.tool("clear_logs", json!({})).await;
    assert_eq!(cleared["ok"], true);

    let (state, _) = c.tool("configure_panes", json!({ "no_render": false })).await;
    assert_eq!(state["no_render"], false);
    assert_eq!(state["last_navigation"], url.as_str());
    let (snap, _) = c.tool("inspect_fast", json!({ "pane_ids": ["pixel"] })).await;
    assert_eq!(snap["panes"][0]["current_url"], url.as_str(), "the last navigation is replayed");

    let bad = c.request("tools/call", json!({ "name": "diff_panes", "arguments": { "left": "desktop" } })).await;
    assert_eq!(bad["isError"], true);

    // EOF on stdin stops the panes and the process.
    drop(c.stdin.take());
    let status = tokio::time::timeout(Duration::from_secs(20), c.child.wait()).await.expect("exit after EOF").unwrap();
    assert!(status.success(), "{status}");
    assert!(c.stdout.next_line().await.unwrap().is_none(), "nothing after the last reply");
}
