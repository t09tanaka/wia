//! iOS Simulator through `xcrun simctl`, with `idb` for touches when installed.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;

use super::flutter::FlutterBridge;
use super::process::{run, run_text, which, DEFAULT_TIMEOUT};
use super::{pct_to_point, TargetDriver};
use crate::config::PaneConfig;
use crate::error::WiaError;
use crate::logs::LogSink;
use crate::model::{Bounds, LogEntry, LogLevel, LogSource, PaneKind, UiNode};

const IDB_HINT: &str = "install idb (`brew install idb-companion` and `pip install fb-idb`) for touches and UI trees";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SimDevice {
    pub udid: String,
    pub name: String,
    /// `Booted`, `Shutdown`, …
    pub state: String,
    /// e.g. `iOS-18-2`
    pub runtime: String,
    pub is_available: bool,
}

impl SimDevice {
    pub fn is_booted(&self) -> bool {
        self.state == "Booted"
    }
}

/// Parse `xcrun simctl list devices -j`. Booted devices come first.
pub fn parse_simctl_devices(json: &str) -> Result<Vec<SimDevice>> {
    let v: Value = serde_json::from_str(json).context("simctl JSON")?;
    let mut out = Vec::new();
    if let Some(map) = v["devices"].as_object() {
        for (runtime, list) in map {
            let rt = runtime.rsplit('.').next().unwrap_or(runtime).to_string();
            for d in list.as_array().into_iter().flatten() {
                out.push(SimDevice {
                    udid: d["udid"].as_str().unwrap_or_default().to_string(),
                    name: d["name"].as_str().unwrap_or_default().to_string(),
                    state: d["state"].as_str().unwrap_or_default().to_string(),
                    runtime: rt.clone(),
                    is_available: d["isAvailable"].as_bool().unwrap_or(false),
                });
            }
        }
    }
    out.sort_by_key(|d| (!d.is_booted(), !d.is_available));
    Ok(out)
}

/// The device a pane should drive: the configured UDID / name if booted, else the first booted one.
pub fn select_device<'a>(devices: &'a [SimDevice], wanted: Option<&str>) -> Option<&'a SimDevice> {
    match wanted {
        Some(w) => devices.iter().find(|d| d.is_booted() && (d.udid == w || d.name == w)),
        None => devices.iter().find(|d| d.is_booted()),
    }
}

/// Parse one line of `log stream --style ndjson`. Non-JSON lines (the
/// "Filtering the log data…" header) are skipped.
pub fn parse_log_ndjson_line(line: &str, pane_id: &str) -> Option<LogEntry> {
    let line = line.trim();
    if !line.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    let message = v["eventMessage"].as_str()?;
    let level = match v["messageType"].as_str().unwrap_or("Default") {
        "Error" | "Fault" => LogLevel::Error,
        "Debug" => LogLevel::Debug,
        _ => LogLevel::Info,
    };
    let process = v["processImagePath"].as_str().and_then(|p| p.rsplit('/').next()).unwrap_or("");
    let timestamp = v["timestamp"]
        .as_str()
        .and_then(|t| DateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f%z").ok())
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);
    let subsystem = v["subsystem"].as_str().filter(|s| !s.is_empty());
    let prefix = match (process.is_empty(), subsystem) {
        (false, Some(s)) => format!("{process} [{s}]: "),
        (false, None) => format!("{process}: "),
        (true, Some(s)) => format!("[{s}]: "),
        (true, None) => String::new(),
    };
    Some(LogEntry {
        timestamp,
        pane_id: pane_id.to_string(),
        level,
        source: LogSource::Simctl,
        message: format!("{prefix}{message}"),
    })
}

/// `{{x, y}, {w, h}}` (AXFrame) -> bounds.
fn parse_ax_frame(s: &str) -> Option<Bounds> {
    let nums: Vec<f64> = s
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse().ok())
        .collect();
    (nums.len() == 4).then(|| Bounds { x: nums[0], y: nums[1], width: nums[2], height: nums[3] })
}

/// Parse `idb ui describe-all --json` (a flat list of accessibility elements, in points).
pub fn parse_idb_describe_all(json: &str) -> Result<UiNode> {
    let v: Value = serde_json::from_str(json.trim()).context("idb describe-all JSON")?;
    let items = v.as_array().ok_or_else(|| anyhow!("idb describe-all: expected a JSON array"))?;
    let mut root = UiNode { id: "screen".into(), role: "screen".into(), ..Default::default() };
    for (i, it) in items.iter().enumerate() {
        let bounds = match it.get("frame") {
            Some(f) if f.is_object() => Bounds {
                x: f["x"].as_f64().unwrap_or(0.0),
                y: f["y"].as_f64().unwrap_or(0.0),
                width: f["width"].as_f64().unwrap_or(0.0),
                height: f["height"].as_f64().unwrap_or(0.0),
            },
            _ => it["AXFrame"].as_str().and_then(parse_ax_frame).unwrap_or_default(),
        };
        let s = |k: &str| it[k].as_str().unwrap_or("").to_string();
        let node = UiNode {
            id: it["AXUniqueId"].as_str().filter(|s| !s.is_empty()).map(String::from).unwrap_or(format!("ax{i}")),
            role: s("type"),
            label: s("AXLabel"),
            text: if s("AXValue").is_empty() { s("title") } else { s("AXValue") },
            bounds,
            children: Vec::new(),
        };
        if node.role == "Application" && root.bounds.area() < node.bounds.area() {
            root.bounds = node.bounds;
        }
        root.children.push(node);
    }
    if root.bounds.area() == 0.0 {
        let (w, h) = root.children.iter().fold((0.0f64, 0.0f64), |(w, h), n| {
            (w.max(n.bounds.x + n.bounds.width), h.max(n.bounds.y + n.bounds.height))
        });
        root.bounds = Bounds { x: 0.0, y: 0.0, width: w, height: h };
    }
    Ok(root)
}

pub fn xcrun() -> PathBuf {
    which("xcrun").unwrap_or_else(|| PathBuf::from("/usr/bin/xcrun"))
}

pub async fn list_devices() -> Result<Vec<SimDevice>> {
    parse_simctl_devices(&run_text(&xcrun(), ["simctl", "list", "devices", "-j"], DEFAULT_TIMEOUT).await?)
}

pub struct IosDriver {
    pane: PaneConfig,
    xcrun: PathBuf,
    idb: Option<PathBuf>,
    udid: String,
    log_task: JoinHandle<()>,
    last_url: StdMutex<Option<String>>,
    flutter: Option<Arc<FlutterBridge>>,
}

impl IosDriver {
    pub async fn start(pane: PaneConfig, sink: LogSink) -> Result<Self> {
        let unavailable = |reason: String| WiaError::PaneUnavailable { pane: pane.id.clone(), reason };
        let devices = list_devices().await.map_err(|e| unavailable(format!("simctl unavailable: {e}")))?;
        let dev = select_device(&devices, pane.device_id.as_deref()).ok_or_else(|| {
            unavailable(match &pane.device_id {
                Some(id) => format!("simulator {id} is not booted (`xcrun simctl boot {id}`)"),
                None => "no booted simulator (`xcrun simctl boot <udid>` or open Simulator.app)".into(),
            })
        })?;
        let udid = dev.udid.clone();
        let xcrun = xcrun();
        let log_task = spawn_log_stream(xcrun.clone(), udid.clone(), pane.id.clone(), sink.clone());
        let flutter = match &pane.flutter_vm_uri {
            Some(uri) => Some(Arc::new(FlutterBridge::connect(uri, &pane.id, sink).await?)),
            None => None,
        };
        Ok(Self { pane, xcrun, idb: which("idb"), udid, log_task, last_url: StdMutex::new(None), flutter })
    }

    pub fn udid(&self) -> &str {
        &self.udid
    }

    async fn simctl(&self, args: &[&str]) -> Result<String> {
        let mut all = vec!["simctl"];
        all.extend_from_slice(args);
        run_text(&self.xcrun, all, DEFAULT_TIMEOUT).await
    }

    fn idb(&self, op: &str) -> Result<&PathBuf> {
        self.idb.as_ref().ok_or_else(|| WiaError::unsupported(&self.pane.id, op, IDB_HINT).into())
    }

    async fn idb_run(&self, op: &str, args: &[String]) -> Result<String> {
        let idb = self.idb(op)?;
        let mut all: Vec<String> = args.to_vec();
        all.extend(["--udid".to_string(), self.udid.clone()]);
        run_text(idb, all, DEFAULT_TIMEOUT).await
    }

    async fn describe(&self) -> Result<UiNode> {
        let out = self.idb_run("ui_tree", &["ui".into(), "describe-all".into(), "--json".into()]).await?;
        parse_idb_describe_all(&out)
    }

    async fn tap_point(&self, x: f64, y: f64) -> Result<()> {
        self.idb_run("tap", &["ui".into(), "tap".into(), format!("{}", x.round()), format!("{}", y.round())]).await?;
        Ok(())
    }
}

fn spawn_log_stream(xcrun: PathBuf, udid: String, pane_id: String, sink: LogSink) -> JoinHandle<()> {
    tokio::spawn(async move {
        let child = Command::new(&xcrun)
            .args(["simctl", "spawn", &udid, "log", "stream", "--style", "ndjson", "--level", "info"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                sink.push(LogEntry::now(
                    &pane_id,
                    LogLevel::Warn,
                    LogSource::Simctl,
                    format!("log stream failed: {e}"),
                ));
                return;
            }
        };
        let Some(stdout) = child.stdout.take() else { return };
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(e) = parse_log_ndjson_line(&line, &pane_id) {
                sink.push(e);
            }
        }
        let _ = child.kill().await;
    })
}

#[async_trait]
impl TargetDriver for IosDriver {
    fn pane_id(&self) -> &str {
        &self.pane.id
    }

    fn kind(&self) -> PaneKind {
        PaneKind::IosSim
    }

    async fn navigate(&self, url: &str) -> Result<()> {
        self.simctl(&["openurl", &self.udid, url]).await?;
        *self.last_url.lock().unwrap_or_else(|e| e.into_inner()) = Some(url.to_string());
        Ok(())
    }

    async fn tap_ratio(&self, x_pct: f64, y_pct: f64) -> Result<()> {
        let tree = self.describe().await?;
        let (x, y) = pct_to_point(x_pct, y_pct, tree.bounds.width, tree.bounds.height);
        self.tap_point(x, y).await
    }

    async fn tap_target(&self, selector_or_text: &str) -> Result<()> {
        let tree = self.describe().await?;
        let node = tree.find(selector_or_text).ok_or_else(|| WiaError::TargetNotFound(selector_or_text.to_string()))?;
        let (x, y) = node.bounds.center();
        self.tap_point(x, y).await
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        self.idb_run("type", &["ui".into(), "text".into(), text.to_string()]).await?;
        Ok(())
    }

    async fn scroll(&self, dx: f64, dy: f64) -> Result<()> {
        let tree = self.describe().await?;
        let (cx, cy) = tree.bounds.center();
        let ex = (cx - dx).clamp(0.0, tree.bounds.width.max(1.0) - 1.0);
        let ey = (cy - dy).clamp(0.0, tree.bounds.height.max(1.0) - 1.0);
        let args: Vec<String> = ["ui", "swipe"]
            .iter()
            .map(|s| s.to_string())
            .chain([cx, cy, ex, ey].iter().map(|v| format!("{}", v.round())))
            .collect();
        self.idb_run("scroll", &args).await?;
        Ok(())
    }

    async fn reload(&self) -> Result<()> {
        if let Some(app) = &self.pane.app_id {
            // Not running is fine.
            let _ = self.simctl(&["terminate", &self.udid, app]).await;
            self.simctl(&["launch", &self.udid, app]).await?;
            return Ok(());
        }
        let last = self.last_url.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match last {
            Some(url) => self.navigate(&url).await,
            None => Err(WiaError::unsupported(&self.pane.id, "reload", "set app_id, or navigate first").into()),
        }
    }

    async fn hot_reload(&self) -> Result<()> {
        match &self.flutter {
            Some(f) => f.hot_reload().await,
            None => Err(WiaError::unsupported(&self.pane.id, "hot_reload", "set flutter_vm_uri on this pane").into()),
        }
    }

    async fn screenshot(&self) -> Result<Vec<u8>> {
        let path = std::env::temp_dir().join(format!("wia-ios-{}.png", uuid::Uuid::new_v4()));
        let p = path.to_string_lossy().into_owned();
        let r = run(&self.xcrun, ["simctl", "io", &self.udid, "screenshot", "--type=png", &p], Duration::from_secs(30))
            .await;
        let bytes = r.and_then(|_| std::fs::read(&path).context("reading simulator screenshot"));
        let _ = std::fs::remove_file(&path);
        bytes
    }

    async fn ui_tree(&self) -> Result<UiNode> {
        if let Some(f) = &self.flutter {
            match f.ui_tree().await {
                Ok(t) => return Ok(t),
                Err(e) if self.idb.is_none() => return Err(e),
                Err(e) => tracing::debug!(%e, "flutter semantics unavailable, using idb"),
            }
        }
        self.describe().await
    }

    async fn current_url(&self) -> Result<Option<String>> {
        Ok(self.last_url.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    async fn shutdown(&self) {
        self.log_task.abort();
        if let Some(f) = &self.flutter {
            f.shutdown().await;
        }
    }
}

impl Drop for IosDriver {
    fn drop(&mut self) {
        self.log_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"{
  "devices" : {
    "com.apple.CoreSimulator.SimRuntime.iOS-17-5" : [
      { "udid" : "AAAAAAAA-0000-0000-0000-000000000001", "isAvailable" : true, "state" : "Shutdown", "name" : "Test Phone A" }
    ],
    "com.apple.CoreSimulator.SimRuntime.iOS-18-2" : [
      { "udid" : "AAAAAAAA-0000-0000-0000-000000000002", "isAvailable" : false, "state" : "Shutdown", "name" : "Test Phone B" },
      { "udid" : "AAAAAAAA-0000-0000-0000-000000000003", "isAvailable" : true, "state" : "Booted", "name" : "Test Phone C" }
    ]
  }
}"#;

    #[test]
    fn simctl_devices_json() {
        let d = parse_simctl_devices(LIST).unwrap();
        assert_eq!(d.len(), 3);
        assert_eq!(d[0].name, "Test Phone C");
        assert!(d[0].is_booted());
        assert_eq!(d[0].runtime, "iOS-18-2");
        assert!(!d[2].is_available);
        assert_eq!(select_device(&d, None).unwrap().udid, "AAAAAAAA-0000-0000-0000-000000000003");
        assert_eq!(select_device(&d, Some("Test Phone C")).unwrap().name, "Test Phone C");
        assert!(select_device(&d, Some("AAAAAAAA-0000-0000-0000-000000000001")).is_none());
        assert!(parse_simctl_devices(r#"{"devices":{}}"#).unwrap().is_empty());
        assert!(parse_simctl_devices("not json").is_err());
    }

    #[test]
    fn log_stream_ndjson() {
        assert!(parse_log_ndjson_line("Filtering the log data using \"type != 0\"", "ios").is_none());
        let line = r#"{"traceID":1,"eventMessage":"Network request failed","eventType":"logEvent","source":null,"formatString":"%s","activityIdentifier":0,"subsystem":"com.example.app","category":"net","threadID":42,"senderImageUUID":"X","backtrace":{"frames":[]},"bootUUID":"","processImagePath":"/data/Containers/Bundle/Application/A/Runner.app/Runner","timestamp":"2026-12-14 21:03:04.123456+0900","senderImagePath":"/x","machTimestamp":1,"messageType":"Error","processImageUUID":"Y","processID":555,"senderProgramCounter":1,"parentActivityIdentifier":0,"timezoneName":""}"#;
        let e = parse_log_ndjson_line(line, "ios").unwrap();
        assert_eq!(e.level, LogLevel::Error);
        assert_eq!(e.source, LogSource::Simctl);
        assert_eq!(e.message, "Runner [com.example.app]: Network request failed");
        assert_eq!(e.timestamp.to_rfc3339(), "2026-12-14T12:03:04.123456+00:00");

        let d = parse_log_ndjson_line(
            r#"{"eventMessage":"hi","messageType":"Default","processImagePath":"/a/b/SpringBoard"}"#,
            "ios",
        )
        .unwrap();
        assert_eq!((d.level, d.message.as_str()), (LogLevel::Info, "SpringBoard: hi"));
        assert_eq!(
            parse_log_ndjson_line(r#"{"eventMessage":"x","messageType":"Fault"}"#, "i").unwrap().level,
            LogLevel::Error
        );
        assert_eq!(
            parse_log_ndjson_line(r#"{"eventMessage":"x","messageType":"Debug"}"#, "i").unwrap().level,
            LogLevel::Debug
        );
        assert!(parse_log_ndjson_line(r#"{"noMessage":1}"#, "i").is_none());
        assert!(parse_log_ndjson_line("{broken", "i").is_none());
    }

    #[test]
    fn idb_describe_all() {
        let json = r#"[
 {"AXFrame":"{{0, 0}, {393, 852}}","AXUniqueId":null,"frame":{"y":0,"x":0,"width":393,"height":852},"AXLabel":"Demo","type":"Application","AXValue":null,"title":null},
 {"AXFrame":"{{16, 100}, {184, 48}}","AXUniqueId":"login_button","frame":{"y":100,"x":16,"width":184,"height":48},"AXLabel":"Sign in","type":"Button","AXValue":null},
 {"AXFrame":"{{16, 160}, {361, 60}}","AXUniqueId":null,"AXLabel":"Email","type":"TextField","AXValue":"someone@example.com"}
]"#;
        let root = parse_idb_describe_all(json).unwrap();
        assert_eq!((root.bounds.width, root.bounds.height), (393.0, 852.0));
        assert_eq!(root.children.len(), 3);
        assert_eq!(root.find("login_button").unwrap().label, "Sign in");
        let field = root.find("Email").unwrap();
        assert_eq!((field.text.as_str(), field.bounds.y), ("someone@example.com", 160.0));
        assert!(parse_idb_describe_all("{}").is_err());
    }
}
