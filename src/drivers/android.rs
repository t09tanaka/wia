//! Android emulator / device through `adb` (and `emulator` for fast boots).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{Datelike, Local, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;

use super::flutter::FlutterBridge;
use super::process::{is_executable, run, run_text, which, DEFAULT_TIMEOUT};
use super::{pct_to_point, TargetDriver};
use crate::config::PaneConfig;
use crate::error::WiaError;
use crate::logs::LogSink;
use crate::model::{Bounds, LogEntry, LogLevel, LogSource, PaneKind, UiNode};

// ---------------------------------------------------------------------------
// Tool discovery (pure parts take their inputs).

pub fn adb_candidates(on_path: Option<PathBuf>, home: Option<&Path>, android_home: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = on_path.into_iter().collect();
    if let Some(h) = home {
        out.push(h.join("Library/Android/sdk/platform-tools/adb"));
    }
    if let Some(a) = android_home {
        out.push(a.join("platform-tools/adb"));
    }
    out
}

pub fn emulator_candidates(on_path: Option<PathBuf>, home: Option<&Path>, android_home: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = on_path.into_iter().collect();
    if let Some(a) = android_home {
        out.push(a.join("emulator/emulator"));
    }
    if let Some(h) = home {
        out.push(h.join("Library/Android/sdk/emulator/emulator"));
    }
    out
}

fn android_home() -> Option<PathBuf> {
    std::env::var_os("ANDROID_HOME").or_else(|| std::env::var_os("ANDROID_SDK_ROOT")).map(PathBuf::from)
}

pub fn resolve_adb() -> Result<PathBuf> {
    adb_candidates(which("adb"), dirs::home_dir().as_deref(), android_home().as_deref())
        .into_iter()
        .find(|p| is_executable(p))
        .ok_or_else(|| anyhow!("adb not found: install Android platform-tools or set ANDROID_HOME"))
}

pub fn resolve_emulator() -> Result<PathBuf> {
    emulator_candidates(which("emulator"), dirs::home_dir().as_deref(), android_home().as_deref())
        .into_iter()
        .find(|p| is_executable(p))
        .ok_or_else(|| anyhow!("Android emulator not found: install it with the SDK manager or set ANDROID_HOME"))
}

/// Arguments for a quick emulator boot. Headless runs use software GL and no window.
pub fn emulator_launch_args(avd: &str, headless: bool) -> Vec<String> {
    let mut args: Vec<String> =
        ["-avd", avd, "-no-boot-anim", "-no-audio", "-no-snapshot-save"].iter().map(|s| s.to_string()).collect();
    if headless {
        // On Apple Silicon macOS, `-gpu host` boots far faster (~14s) than software SwiftShader even with `-no-window`.
        let gpu = if cfg!(all(target_os = "macos", target_arch = "aarch64")) { "host" } else { "swiftshader_indirect" };
        args.extend(["-no-window", "-gpu", gpu].map(String::from));
    } else {
        args.extend(["-gpu", "host"].map(String::from));
    }
    args
}

// ---------------------------------------------------------------------------
// Output parsers.

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AdbDevice {
    pub serial: String,
    /// `device`, `offline`, `unauthorized`, …
    pub state: String,
    pub model: Option<String>,
    pub product: Option<String>,
    pub device: Option<String>,
    pub transport_id: Option<String>,
}

impl AdbDevice {
    pub fn is_ready(&self) -> bool {
        self.state == "device"
    }

    pub fn is_emulator(&self) -> bool {
        self.serial.starts_with("emulator-")
    }
}

/// Parse `adb devices -l`.
pub fn parse_adb_devices(out: &str) -> Vec<AdbDevice> {
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("List of devices") && !l.starts_with('*'))
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let serial = parts.next()?.to_string();
            let state = parts.next()?.to_string();
            let mut d = AdbDevice { serial, state, model: None, product: None, device: None, transport_id: None };
            for kv in parts {
                if let Some((k, v)) = kv.split_once(':') {
                    let v = Some(v.to_string());
                    match k {
                        "model" => d.model = v,
                        "product" => d.product = v,
                        "device" => d.device = v,
                        "transport_id" => d.transport_id = v,
                        _ => {}
                    }
                }
            }
            Some(d)
        })
        .collect()
}

/// Parse `adb shell wm size`; an override size wins over the physical size.
pub fn parse_wm_size(out: &str) -> Option<(u32, u32)> {
    let parse = |prefix: &str| {
        out.lines().find_map(|l| {
            let rest = l.trim().strip_prefix(prefix)?.trim();
            let (w, h) = rest.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
    };
    parse("Override size:").or_else(|| parse("Physical size:"))
}

fn logcat_regex() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\d\d-\d\d \d\d:\d\d:\d\d\.\d{3})\s+(\d+)\s+(\d+)\s+([VDIWEFAS])\s+(.*?)\s*:(?: (.*))?$")
            .expect("valid regex")
    })
}

/// Parse one `logcat -v threadtime` line. Logcat omits the year, so it is passed in.
pub fn parse_logcat_line(line: &str, pane_id: &str, year: i32) -> Option<LogEntry> {
    let c = logcat_regex().captures(line.trim_end())?;
    let ts = NaiveDateTime::parse_from_str(&format!("{year}-{}", &c[1]), "%Y-%m-%d %H:%M:%S%.3f").ok()?;
    let timestamp = Local.from_local_datetime(&ts).earliest().map(|t| t.with_timezone(&Utc)).unwrap_or_else(Utc::now);
    let level = match &c[4] {
        "V" | "D" => LogLevel::Debug,
        "I" => LogLevel::Info,
        "W" => LogLevel::Warn,
        _ => LogLevel::Error,
    };
    let tag = c[5].trim();
    let msg = c.get(6).map_or("", |m| m.as_str());
    Some(LogEntry {
        timestamp,
        pane_id: pane_id.to_string(),
        level,
        source: LogSource::Logcat,
        message: format!("{tag} ({}): {msg}", &c[2]),
    })
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';') else { break };
        let ent = &rest[1..end];
        let decoded = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Split `<tag a="1" b="x>y">` contents into the tag name and attributes.
fn parse_tag(inner: &str) -> (String, Vec<(String, String)>) {
    let inner = inner.trim().trim_end_matches('/').trim();
    let name_end = inner.find(char::is_whitespace).unwrap_or(inner.len());
    let name = inner[..name_end].to_string();
    let mut attrs = Vec::new();
    let mut rest = &inner[name_end..];
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().to_string();
        let after = rest[eq + 1..].trim_start();
        let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else { break };
        let body = &after[1..];
        let Some(close) = body.find(q) else { break };
        attrs.push((key, decode_entities(&body[..close])));
        rest = &body[close + 1..];
    }
    (name, attrs)
}

/// `[0,63][1080,210]` -> bounds.
pub fn parse_bounds(s: &str) -> Option<Bounds> {
    let nums: Vec<f64> = s
        .split(|c: char| !(c.is_ascii_digit() || c == '-' || c == '.'))
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse().ok())
        .collect();
    (nums.len() == 4).then(|| Bounds { x: nums[0], y: nums[1], width: nums[2] - nums[0], height: nums[3] - nums[1] })
}

/// Parse `uiautomator dump` XML (tolerates the trailing "dumped to" line).
pub fn parse_uiautomator_xml(xml: &str) -> Result<UiNode> {
    let start = xml.find("<hierarchy").ok_or_else(|| anyhow!("no <hierarchy> in uiautomator output"))?;
    let end = xml.rfind("</hierarchy>").map(|i| i + "</hierarchy>".len()).unwrap_or(xml.len());
    let doc = &xml[start..end];

    let mut stack: Vec<UiNode> = Vec::new();
    let mut root: Option<UiNode> = None;
    let mut counter = 0usize;
    let bytes = doc.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        // Find the closing '>' outside quotes.
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            match (quote, bytes[j]) {
                (None, b'"' | b'\'') => quote = Some(bytes[j]),
                (Some(q), c) if c == q => quote = None,
                (None, b'>') => break,
                _ => {}
            }
            j += 1;
        }
        if j >= bytes.len() {
            bail!("unterminated tag in uiautomator output");
        }
        let inner = &doc[i + 1..j];
        i = j + 1;
        if inner.starts_with('?') || inner.starts_with('!') {
            continue;
        }
        if let Some(name) = inner.strip_prefix('/') {
            let name = name.trim();
            if name == "node" || name == "hierarchy" {
                let done = stack.pop().ok_or_else(|| anyhow!("unbalanced </{name}>"))?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(done),
                    None => root = Some(done),
                }
            }
            continue;
        }
        let self_closing = inner.trim_end().ends_with('/');
        let (name, attrs) = parse_tag(inner);
        let get = |k: &str| attrs.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone()).unwrap_or_default();
        let node = if name == "hierarchy" {
            UiNode { id: "hierarchy".into(), role: "hierarchy".into(), ..Default::default() }
        } else {
            counter += 1;
            let rid = get("resource-id");
            UiNode {
                id: if rid.is_empty() { format!("node{counter}") } else { rid },
                role: get("class"),
                label: get("content-desc"),
                text: get("text"),
                bounds: parse_bounds(&get("bounds")).unwrap_or_default(),
                children: Vec::new(),
            }
        };
        if self_closing {
            match stack.last_mut() {
                Some(parent) => parent.children.push(node),
                None => root = Some(node),
            }
        } else {
            stack.push(node);
        }
    }
    // Truncated dump: close whatever is open.
    while let Some(done) = stack.pop() {
        match stack.last_mut() {
            Some(parent) => parent.children.push(done),
            None => root = Some(done),
        }
    }
    let mut root = root.ok_or_else(|| anyhow!("empty uiautomator hierarchy"))?;
    if root.bounds == Bounds::default() {
        if let Some(first) = root.children.first() {
            root.bounds = first.bounds;
        }
    }
    Ok(root)
}

/// Find a node by exact resource id, `:id/<name>` suffix, then label / text.
pub fn find_android_node<'a>(root: &'a UiNode, query: &str) -> Option<&'a UiNode> {
    let suffix = format!(":id/{query}");
    root.walk().into_iter().find(|n| n.id == query || n.id.ends_with(&suffix)).or_else(|| root.find(query))
}

/// Single-quote for the device's `sh`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Encode text for `input text`: spaces become `%s`, then shell-quote.
pub fn input_text_arg(text: &str) -> Result<String> {
    if !text.is_ascii() {
        bail!("`adb shell input text` only supports ASCII; use a clipboard / IME helper for other text");
    }
    Ok(shell_quote(&text.replace('%', r"\%").replace(' ', "%s")))
}

// ---------------------------------------------------------------------------
// Device helpers used by the CLI.

pub async fn list_devices(adb: &Path) -> Result<Vec<AdbDevice>> {
    Ok(parse_adb_devices(&run_text(adb, ["devices", "-l"], DEFAULT_TIMEOUT).await?))
}

pub async fn list_avds() -> Result<Vec<String>> {
    let emulator = resolve_emulator()?;
    Ok(run_text(&emulator, ["-list-avds"], DEFAULT_TIMEOUT)
        .await?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("INFO") && !l.contains('|'))
        .map(String::from)
        .collect())
}

/// Start an emulator in the background. Its output goes to a log file in the cache dir.
pub fn start_emulator(avd: &str, headless: bool) -> Result<(u32, PathBuf)> {
    let emulator = resolve_emulator()?;
    let log_dir = dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("wia");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("emulator-{avd}.log"));
    let log = std::fs::File::create(&log_path)?;
    let mut cmd = std::process::Command::new(&emulator);
    cmd.args(emulator_launch_args(avd, headless)).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn().with_context(|| format!("starting {}", emulator.display()))?;
    Ok((child.id(), log_path))
}

/// Wait until some emulator reports `sys.boot_completed=1`. Returns its serial.
pub async fn wait_for_boot(adb: &Path, timeout: Duration) -> Result<String> {
    wait_for_boot_excluding(adb, &[], timeout).await
}

/// Like [`wait_for_boot`], ignoring emulators in `exclude` (those that were
/// already running before we started a new one).
pub async fn wait_for_boot_excluding(adb: &Path, exclude: &[String], timeout: Duration) -> Result<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        for d in list_devices(adb)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.is_emulator() && d.is_ready() && !exclude.contains(&d.serial))
        {
            let booted =
                run_text(adb, ["-s", &d.serial, "shell", "getprop", "sys.boot_completed"], Duration::from_secs(5))
                    .await
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false);
            if booted {
                return Ok(d.serial);
            }
        }
        if tokio::time::Instant::now() > deadline {
            return Err(WiaError::Timeout { what: "emulator boot".into(), ms: timeout.as_millis() as u64 }.into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

// ---------------------------------------------------------------------------
// The driver.

pub struct AndroidDriver {
    pane: PaneConfig,
    adb: PathBuf,
    serial: String,
    log_task: JoinHandle<()>,
    last_url: StdMutex<Option<String>>,
    flutter: Option<Arc<FlutterBridge>>,
}

impl AndroidDriver {
    pub async fn start(pane: PaneConfig, sink: LogSink) -> Result<Self> {
        let unavailable = |reason: String| WiaError::PaneUnavailable { pane: pane.id.clone(), reason };
        let adb = resolve_adb().map_err(|e| unavailable(e.to_string()))?;
        let devices = list_devices(&adb).await.map_err(|e| unavailable(e.to_string()))?;
        let serial = match &pane.device_id {
            Some(id) => devices
                .iter()
                .find(|d| &d.serial == id && d.is_ready())
                .map(|d| d.serial.clone())
                .ok_or_else(|| unavailable(format!("device {id} is not connected")))?,
            None => devices.iter().find(|d| d.is_ready()).map(|d| d.serial.clone()).ok_or_else(|| {
                unavailable("no device in `adb devices` (start one with `wia emulator start <avd>`)".into())
            })?,
        };
        let log_task = spawn_logcat(adb.clone(), serial.clone(), pane.id.clone(), sink.clone());
        let flutter = match &pane.flutter_vm_uri {
            Some(uri) => Some(Arc::new(FlutterBridge::connect(uri, &pane.id, sink).await?)),
            None => None,
        };
        Ok(Self { pane, adb, serial, log_task, last_url: StdMutex::new(None), flutter })
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    async fn shell(&self, cmd: &str) -> Result<String> {
        run_text(&self.adb, ["-s", &self.serial, "shell", cmd], DEFAULT_TIMEOUT).await
    }

    async fn screen_size(&self) -> Result<(f64, f64)> {
        let out = self.shell("wm size").await?;
        let (w, h) = parse_wm_size(&out).ok_or_else(|| anyhow!("cannot parse `wm size`: {out}"))?;
        Ok((f64::from(w), f64::from(h)))
    }

    async fn tap(&self, x: f64, y: f64) -> Result<()> {
        self.shell(&format!("input tap {} {}", x.round() as i64, y.round() as i64)).await?;
        Ok(())
    }

    async fn dump_ui(&self) -> Result<UiNode> {
        let out = run_text(
            &self.adb,
            ["-s", &self.serial, "exec-out", "uiautomator", "dump", "/dev/tty"],
            Duration::from_secs(20),
        )
        .await?;
        parse_uiautomator_xml(&out)
    }
}

fn spawn_logcat(adb: PathBuf, serial: String, pane_id: String, sink: LogSink) -> JoinHandle<()> {
    tokio::spawn(async move {
        let child = Command::new(&adb)
            .args(["-s", &serial, "logcat", "-v", "threadtime", "-T", "1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                sink.push(LogEntry::now(&pane_id, LogLevel::Warn, LogSource::Logcat, format!("logcat failed: {e}")));
                return;
            }
        };
        let Some(stdout) = child.stdout.take() else { return };
        let mut lines = BufReader::new(stdout).lines();
        let year = Local::now().year();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(e) = parse_logcat_line(&line, &pane_id, year) {
                sink.push(e);
            }
        }
        let _ = child.kill().await;
    })
}

#[async_trait]
impl TargetDriver for AndroidDriver {
    fn pane_id(&self) -> &str {
        &self.pane.id
    }

    fn kind(&self) -> PaneKind {
        PaneKind::AndroidEmu
    }

    async fn navigate(&self, url: &str) -> Result<()> {
        self.shell(&format!("am start -W -a android.intent.action.VIEW -d {}", shell_quote(url))).await?;
        *self.last_url.lock().unwrap_or_else(|e| e.into_inner()) = Some(url.to_string());
        Ok(())
    }

    async fn tap_ratio(&self, x_pct: f64, y_pct: f64) -> Result<()> {
        let (w, h) = self.screen_size().await?;
        let (x, y) = pct_to_point(x_pct, y_pct, w, h);
        self.tap(x, y).await
    }

    async fn tap_target(&self, selector_or_text: &str) -> Result<()> {
        let tree = self.dump_ui().await?;
        let node = find_android_node(&tree, selector_or_text)
            .ok_or_else(|| WiaError::TargetNotFound(selector_or_text.to_string()))?;
        let (x, y) = node.bounds.center();
        self.tap(x, y).await
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        self.shell(&format!("input text {}", input_text_arg(text)?)).await?;
        Ok(())
    }

    async fn scroll(&self, dx: f64, dy: f64) -> Result<()> {
        let (w, h) = self.screen_size().await?;
        let (cx, cy) = (w / 2.0, h / 2.0);
        // Content moves opposite to the finger.
        let ex = (cx - dx).clamp(0.0, w - 1.0);
        let ey = (cy - dy).clamp(0.0, h - 1.0);
        self.shell(&format!("input swipe {} {} {} {} 300", cx as i64, cy as i64, ex as i64, ey as i64)).await?;
        Ok(())
    }

    async fn reload(&self) -> Result<()> {
        if let Some(app) = &self.pane.app_id {
            self.shell(&format!("am force-stop {}", shell_quote(app))).await?;
            self.shell(&format!("monkey -p {} -c android.intent.category.LAUNCHER 1", shell_quote(app))).await?;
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
        run(&self.adb, ["-s", &self.serial, "exec-out", "screencap", "-p"], DEFAULT_TIMEOUT).await
    }

    async fn ui_tree(&self) -> Result<UiNode> {
        if let Some(f) = &self.flutter {
            match f.ui_tree().await {
                Ok(t) => return Ok(t),
                Err(e) => tracing::debug!(%e, "flutter semantics unavailable, using uiautomator"),
            }
        }
        self.dump_ui().await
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

impl Drop for AndroidDriver {
    fn drop(&mut self) {
        self.log_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_devices_l() {
        let out = "List of devices attached\n\
emulator-5554          device product:sdk_gphone64_arm64 model:sdk_gphone64_arm64 device:emu64a transport_id:1\n\
0A1B2C3D4E             unauthorized usb:1-1 transport_id:2\n\
\n\
* daemon started successfully\n";
        let d = parse_adb_devices(out);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].serial, "emulator-5554");
        assert!(d[0].is_ready() && d[0].is_emulator());
        assert_eq!(d[0].model.as_deref(), Some("sdk_gphone64_arm64"));
        assert_eq!(d[0].transport_id.as_deref(), Some("1"));
        assert_eq!(d[1].state, "unauthorized");
        assert!(!d[1].is_ready());
        assert!(parse_adb_devices("List of devices attached\n\n").is_empty());
    }

    #[test]
    fn wm_size_prefers_override() {
        assert_eq!(parse_wm_size("Physical size: 1080x2400\n"), Some((1080, 2400)));
        assert_eq!(parse_wm_size("Physical size: 1080x2400\nOverride size: 720x1600\n"), Some((720, 1600)));
        assert_eq!(parse_wm_size("error: no devices"), None);
    }

    #[test]
    fn logcat_threadtime_lines() {
        let e = parse_logcat_line(
            "12-14 21:03:04.123  1234  5678 E AndroidRuntime: FATAL EXCEPTION: main",
            "android",
            2026,
        )
        .unwrap();
        assert_eq!(e.level, LogLevel::Error);
        assert_eq!(e.source, LogSource::Logcat);
        assert_eq!(e.message, "AndroidRuntime (1234): FATAL EXCEPTION: main");
        let local = e.timestamp.with_timezone(&Local);
        assert_eq!((local.month(), local.day()), (12, 14));

        let w = parse_logcat_line("01-02 03:04:05.006 99 100 W chromium : [WARNING] x", "a", 2026).unwrap();
        assert_eq!((w.level, w.message.as_str()), (LogLevel::Warn, "chromium (99): [WARNING] x"));
        let d = parse_logcat_line("01-02 03:04:05.006 99 100 D Tag:", "a", 2026).unwrap();
        assert_eq!((d.level, d.message.as_str()), (LogLevel::Debug, "Tag (99): "));
        assert!(parse_logcat_line("--------- beginning of main", "a", 2026).is_none());
        assert!(parse_logcat_line("", "a", 2026).is_none());
    }

    const DUMP: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.example.app" content-desc="" clickable="false" bounds="[0,0][1080,2400]"><node index="0" text="Sign in &amp; continue" resource-id="com.example.app:id/login" class="android.widget.Button" package="com.example.app" content-desc="" clickable="true" bounds="[100,200][980,320]" /><node index="1" text="" resource-id="" class="android.widget.ImageView" package="com.example.app" content-desc="Profile &quot;photo&quot;" clickable="true" bounds="[40,400][240,600]" /><node index="2" text="a &gt; b &#10;c" resource-id="" class="android.widget.TextView" package="com.example.app" content-desc="" bounds="[0,700][1080,760]"></node></node></hierarchy>UI hierchary dumped to: /dev/tty"#;

    #[test]
    fn uiautomator_xml_to_tree() {
        let root = parse_uiautomator_xml(DUMP).unwrap();
        assert_eq!(root.id, "hierarchy");
        assert_eq!(root.bounds.width, 1080.0);
        assert_eq!(root.count(), 5);
        let frame = &root.children[0];
        assert_eq!(frame.children.len(), 3);
        let button = &frame.children[0];
        assert_eq!(button.id, "com.example.app:id/login");
        assert_eq!(button.role, "android.widget.Button");
        assert_eq!(button.text, "Sign in & continue");
        assert_eq!(button.bounds.center(), (540.0, 260.0));
        assert_eq!(frame.children[1].label, "Profile \"photo\"");
        assert_eq!(frame.children[2].text, "a > b \nc");

        assert_eq!(find_android_node(&root, "login").unwrap().id, "com.example.app:id/login");
        assert_eq!(find_android_node(&root, "com.example.app:id/login").unwrap().text, "Sign in & continue");
        assert_eq!(find_android_node(&root, "profile").unwrap().role, "android.widget.ImageView");
        assert!(find_android_node(&root, "nothing here").is_none());
    }

    #[test]
    fn uiautomator_errors_and_truncation() {
        assert!(parse_uiautomator_xml("ERROR: could not get idle state.").is_err());
        let truncated = r#"<hierarchy rotation="0"><node text="a" bounds="[0,0][10,10]">"#;
        assert_eq!(parse_uiautomator_xml(truncated).unwrap().count(), 2);
    }

    #[test]
    fn emulator_args() {
        let expected_headless_gpu =
            if cfg!(all(target_os = "macos", target_arch = "aarch64")) { "host" } else { "swiftshader_indirect" };
        assert_eq!(
            emulator_launch_args("Pixel_9", true),
            [
                "-avd",
                "Pixel_9",
                "-no-boot-anim",
                "-no-audio",
                "-no-snapshot-save",
                "-no-window",
                "-gpu",
                expected_headless_gpu
            ]
        );
        assert_eq!(
            emulator_launch_args("Pixel_9", false),
            ["-avd", "Pixel_9", "-no-boot-anim", "-no-audio", "-no-snapshot-save", "-gpu", "host"]
        );
    }

    #[test]
    fn tool_candidates_order() {
        let home = Path::new("/home/u");
        let sdk = Path::new("/sdk");
        assert_eq!(
            adb_candidates(Some(PathBuf::from("/bin/adb")), Some(home), Some(sdk)),
            [
                PathBuf::from("/bin/adb"),
                PathBuf::from("/home/u/Library/Android/sdk/platform-tools/adb"),
                PathBuf::from("/sdk/platform-tools/adb")
            ]
        );
        assert_eq!(emulator_candidates(None, Some(home), Some(sdk))[0], PathBuf::from("/sdk/emulator/emulator"));
    }

    #[test]
    fn shell_escaping() {
        assert_eq!(shell_quote("http://x/?a=1&b='2'"), r"'http://x/?a=1&b='\''2'\'''");
        assert_eq!(input_text_arg("hello world 100%").unwrap(), r"'hello%sworld%s100\%'");
        assert!(input_text_arg("日本語").is_err());
        assert_eq!(parse_bounds("[0,63][1080,210]"), Some(Bounds { x: 0.0, y: 63.0, width: 1080.0, height: 147.0 }));
        assert_eq!(parse_bounds("bogus"), None);
    }
}
