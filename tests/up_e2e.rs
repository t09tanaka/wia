//! `wia up --mcp` as a real process: a `wia.toml` whose web pane serves a page
//! through `start_cmd` and whose Flutter pane is a fake `flutter run`. The MCP
//! client reads the served page without navigating, sees the VM service being
//! attached, and EOF on stdin stops wia together with every `start_cmd`.
//! Skipped without Chrome or python3.
#![cfg(unix)]

use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const READ_TIMEOUT: Duration = Duration::from_secs(90);

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: i64,
}

impl Client {
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let mut line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
        line.push('\n');
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
        let reply = tokio::time::timeout(READ_TIMEOUT, self.stdout.next_line())
            .await
            .expect("timed out waiting for wia")
            .unwrap()
            .expect("wia closed stdout");
        let v: Value = serde_json::from_str(&reply).unwrap_or_else(|e| panic!("non JSON on stdout ({e}): {reply}"));
        assert_eq!(v["id"], id, "{reply}");
        assert!(v.get("error").is_none(), "{method} failed: {reply}");
        v["result"].clone()
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Value {
        let r = self.request("tools/call", json!({ "name": name, "arguments": arguments })).await;
        let text = r["content"][0]["text"].as_str().unwrap_or_default().to_string();
        assert_eq!(r["isError"], false, "{name}: {text}");
        serde_json::from_str(&text).unwrap()
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Processes whose command line contains `needle`.
fn pgrep(needle: &str) -> Vec<String> {
    let out = std::process::Command::new("pgrep").args(["-f", needle]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).split_whitespace().map(String::from).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_mcp_starts_commands_serves_and_cleans_up_on_eof() {
    if let Err(e) = wia::drivers::web::resolve_chrome_bin(None) {
        eprintln!("skipping up e2e test: {e}");
        return;
    }
    if !std::process::Command::new("python3").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping up e2e test: python3 not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(project.join("web")).unwrap();
    std::fs::write(
        project.join("web/index.html"),
        "<!doctype html><title>up e2e</title><h1>Served by start_cmd</h1><button>Order now</button>",
    )
    .unwrap();
    let port = free_port();
    let vm_port = free_port();
    // `sleep 1<port>`: a command line unique to this test, for pgrep.
    let sleeper = format!("sleep 1{port}");
    std::fs::write(
        project.join("wia.toml"),
        format!(
            r#"
artifacts_dir = "artifacts"

[[panes]]
id = "web"
kind = "web"
url_base = "http://127.0.0.1:{port}"
no_render = true
cwd = "web"
start_cmd = "exec python3 -m http.server {port} --bind 127.0.0.1"

[[panes]]
id = "app"
kind = "flutter_vm"
start_cmd = "echo 'A Dart VM Service on e2e is available at: http://127.0.0.1:{vm_port}/e2e=/'; {sleeper}"
"#
        ),
    )
    .unwrap();

    // Run from elsewhere: `cwd` is relative to the config file, not to wia's cwd.
    let mut child = Command::new(env!("CARGO_BIN_EXE_wia"))
        .args(["-c", "project/wia.toml", "up", "--mcp", "--no-boot", "--ready-timeout", "30"])
        .current_dir(dir.path())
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
            json!({ "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "up-e2e", "version": "0" } }),
        )
        .await;
    assert_eq!(init["protocolVersion"], "2025-03-26");
    assert!(t.elapsed() < Duration::from_secs(5), "initialize must not wait for the start_cmds");

    // No navigate_all: `wia up` opened url_base on the web pane once the server was ready.
    let snap = c.tool("inspect_fast", json!({ "pane_ids": ["web"] })).await;
    let web = &snap["panes"][0];
    assert_eq!(web["status"], "ready", "{web}");
    assert_eq!(web["current_url"], format!("http://127.0.0.1:{port}/"));
    let lines = web["ui_summary_lines"].to_string();
    assert!(lines.contains("Served by start_cmd") && lines.contains("Order now"), "{lines}");

    // The fake `flutter run` printed a VM service URI and the pane was pointed at it.
    let logs = c.tool("get_logs", json!({ "pane_ids": ["app"], "query": "attaching to Flutter VM service" })).await;
    assert!(logs["count"].as_u64().unwrap() >= 1, "{logs}");
    assert!(logs.to_string().contains(&format!("127.0.0.1:{vm_port}/e2e=/")), "{logs}");
    let targets = c.tool("list_targets", json!({ "include_devices": false })).await;
    let app = targets["panes"]["panes"].as_array().unwrap().iter().find(|p| p["id"] == "app").unwrap().clone();
    // Nothing listens on vm_port, so the pane is unavailable, but it was tried.
    assert_eq!(app["status"], "unavailable", "{app}");

    // The server's own output is in the logs too.
    let served = c.tool("get_logs", json!({ "pane_ids": ["web"], "query": "GET / HTTP" })).await;
    assert!(served["count"].as_u64().unwrap() >= 1, "{served}");

    assert!(!pgrep(&format!("http.server {port}")).is_empty(), "python is running");
    assert!(!pgrep(&sleeper).is_empty(), "the fake flutter run is running");

    // EOF: wia stops the panes and every start_cmd, then exits 0.
    drop(c.stdin.take());
    let status = tokio::time::timeout(Duration::from_secs(20), c.child.wait()).await.expect("exit after EOF").unwrap();
    assert!(status.success(), "{status}");
    assert!(c.stdout.next_line().await.unwrap().is_none(), "nothing after the last reply");
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err(), "the server port is closed");
    assert!(pgrep(&format!("http.server {port}")).is_empty(), "python survived");
    assert!(pgrep(&sleeper).is_empty(), "the start_cmd's child survived");
}
