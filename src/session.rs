//! A long-lived set of panes shared by `wia serve` and `wia mcp`.
//!
//! [`Session`] keeps one [`Orchestrator`] running between requests (so the
//! browser, simulators and log streams are reused), lets clients switch
//! presets or toggle `no_render`, keeps recent screenshots in memory under
//! unique ids, and broadcasts state changes. Every operation takes typed
//! input and returns a serialisable report, so the HTTP API and the MCP
//! tools are thin translations of the same calls.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch, RwLock, RwLockReadGuard};

use crate::config::{PaneConfig, WiaConfig};
use crate::diff::{DiffOptions, StructureDiff, StructureOptions};
use crate::drivers::Discovery;
use crate::error::WiaError;
use crate::logs::{LogFilter, LogManager};
use crate::model::{
    Action, FastInspectSnapshot, LogEntry, LogLevel, LogSource, PaneKind, PaneStatus, Scenario, ScenarioReport, UiNode,
    Viewport,
};
use crate::orchestrator::{Orchestrator, PaneOutcome};

/// Screenshots kept in memory for `/api/captures/<id>.png` (oldest dropped first).
const CAPTURE_MEMORY_BYTES: usize = 256 * 1024 * 1024;

fn ms_since(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    WiaError::InvalidInput(msg.into()).into()
}

/// Width and height from a PNG's IHDR chunk.
pub fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(png[20..24].try_into().ok()?);
    Some((w, h))
}

/// A screenshot held by the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureRef {
    /// Unique id; the image is served at `url`.
    pub id: String,
    pub pane_id: String,
    /// `/api/captures/<id>.png` on the dashboard server.
    pub url: String,
    /// Absolute path of the PNG in the artifacts directory.
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub taken_at: DateTime<Utc>,
}

#[derive(Default)]
struct CaptureStore {
    order: VecDeque<String>,
    images: HashMap<String, Arc<Vec<u8>>>,
    total: usize,
    latest: HashMap<String, CaptureRef>,
}

impl CaptureStore {
    fn insert(&mut self, id: String, png: Arc<Vec<u8>>) {
        self.total += png.len();
        self.images.insert(id.clone(), png);
        self.order.push_back(id);
        // Keep at least the newest image whatever its size.
        while self.total > CAPTURE_MEMORY_BYTES && self.order.len() > 1 {
            if let Some(old) = self.order.pop_front() {
                if let Some(img) = self.images.remove(&old) {
                    self.total -= img.len();
                }
            }
        }
    }
}

/// How a pane is configured and whether it is running.
#[derive(Debug, Clone, Serialize)]
pub struct PaneInfo {
    pub id: String,
    pub label: String,
    pub kind: PaneKind,
    pub status: PaneStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub url_base: Option<String>,
    pub viewport: Option<Viewport>,
    pub no_render: bool,
    /// The newest screenshot of this pane, if any.
    pub last_capture: Option<CaptureRef>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PanesState {
    /// `fast`, `default`, `custom` or `config` (a config file).
    pub preset: String,
    /// True when every web pane runs render-free.
    pub no_render: bool,
    /// The last URL or path sent to `navigate`; replayed after a reconfiguration.
    pub last_navigation: Option<String>,
    pub panes: Vec<PaneInfo>,
}

/// Change the pane set. Fields left out keep their current value.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfigureRequest {
    /// `fast` or `default`.
    #[serde(default)]
    pub preset: Option<String>,
    /// Replace the panes with these.
    #[serde(default)]
    pub panes: Option<Vec<PaneConfig>>,
    /// Force `no_render` on (or off) for every pane.
    #[serde(default)]
    pub no_render: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActReport {
    pub action: String,
    pub ok: bool,
    pub outcomes: Vec<PaneOutcome>,
    /// Error-level log lines that arrived while the action ran.
    pub new_errors: Vec<LogEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureReport>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectReport {
    pub panes: Vec<FastInspectSnapshot>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PaneError {
    pub pane_id: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureReport {
    pub captures: Vec<CaptureRef>,
    pub errors: Vec<PaneError>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PixelDiffReport {
    pub left: String,
    pub right: String,
    pub width: u32,
    pub height: u32,
    pub diff_pixels: u64,
    pub total_pixels: u64,
    /// 0–100.
    pub diff_pct: f64,
    /// Left image greyed out with the differing pixels in red.
    pub highlight: CaptureRef,
    pub left_capture: CaptureRef,
    pub right_capture: CaptureRef,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StructureReport {
    pub left: String,
    pub right: String,
    #[serde(flatten)]
    pub diff: StructureDiff,
    pub elapsed_ms: u64,
}

/// Pixel and structural diff taken together; either half may fail on its own.
#[derive(Debug, Clone, Serialize)]
pub struct CombinedDiff {
    pub pixel: Option<PixelDiffReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pixel_error: Option<String>,
    pub structure: Option<StructureReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structure_error: Option<String>,
    pub elapsed_ms: u64,
}

/// Overrides on the configured diff defaults.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct DiffParams {
    #[serde(default)]
    pub crop_top_pct: Option<f64>,
    #[serde(default)]
    pub crop_bottom_pct: Option<f64>,
    #[serde(default)]
    pub tolerance: Option<u8>,
    #[serde(default)]
    pub normalize_size: Option<bool>,
}

impl DiffParams {
    pub fn apply(&self, mut opts: DiffOptions) -> Result<DiffOptions> {
        for (name, v) in [("crop_top_pct", self.crop_top_pct), ("crop_bottom_pct", self.crop_bottom_pct)] {
            if let Some(v) = v {
                if !(0.0..100.0).contains(&v) {
                    return Err(invalid(format!("{name} must be in 0–100 (got {v})")));
                }
            }
        }
        if let Some(v) = self.crop_top_pct {
            opts.crop_top_pct = v;
        }
        if let Some(v) = self.crop_bottom_pct {
            opts.crop_bottom_pct = v;
        }
        if opts.crop_top_pct + opts.crop_bottom_pct >= 100.0 {
            return Err(invalid("crop_top_pct + crop_bottom_pct must stay below 100"));
        }
        if let Some(v) = self.tolerance {
            opts.tolerance = v;
        }
        if let Some(v) = self.normalize_size {
            opts.normalize_size = v;
        }
        Ok(opts)
    }
}

/// Which log lines to return.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub pane_ids: Vec<String>,
    /// Exact levels to keep (empty = all).
    #[serde(default)]
    pub levels: Vec<LogLevel>,
    #[serde(default)]
    pub sources: Vec<LogSource>,
    /// Regular expression on the message (case-insensitive).
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub since_secs: Option<u64>,
    /// Newest N after filtering.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeResult {
    pub pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree: Option<UiNode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub node_count: usize,
}

/// Pushed to dashboard clients alongside log lines.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    /// Panes were (re)started.
    State {
        state: PanesState,
    },
    /// Panes are restarting.
    Reconfiguring,
    Action {
        report: ActReport,
    },
    Capture {
        report: CaptureReport,
    },
    LogsCleared,
}

struct Current {
    config: WiaConfig,
    preset: String,
}

pub struct Session {
    current: Mutex<Current>,
    orch: RwLock<Option<Orchestrator>>,
    logs: Arc<LogManager>,
    events: broadcast::Sender<SessionEvent>,
    captures: Mutex<CaptureStore>,
    last_nav: Mutex<Option<String>>,
    seq: AtomicU64,
    started: Instant,
    closed: AtomicBool,
    /// While set and not yet `true`, panes wait before starting (`wia up` holds
    /// them until the `start_cmd`s are ready).
    start_gate: Mutex<Option<watch::Receiver<bool>>>,
    /// Opened on the panes right after they first start.
    initial_nav: Mutex<Option<(String, Vec<String>)>>,
}

/// Long-lived servers own their browser for their whole life: a shared
/// persistent browser would let concurrent processes fight over its tabs.
fn for_server(mut config: WiaConfig) -> WiaConfig {
    config.chrome.persistent = false;
    config
}

impl Session {
    /// Create a session. Panes start on first use, or with [`Session::warm_up`].
    pub fn new(config: WiaConfig, preset: &str) -> Arc<Self> {
        let logs = LogManager::new(config.log_buffer);
        let (events, _) = broadcast::channel(256);
        Arc::new(Self {
            current: Mutex::new(Current { config: for_server(config), preset: preset.to_string() }),
            orch: RwLock::new(None),
            logs,
            events,
            captures: Mutex::new(CaptureStore::default()),
            last_nav: Mutex::new(None),
            seq: AtomicU64::new(0),
            started: Instant::now(),
            closed: AtomicBool::new(false),
            start_gate: Mutex::new(None),
            initial_nav: Mutex::new(None),
        })
    }

    /// Hold the panes until `gate` turns `true` (or its sender is dropped).
    /// Requests that need the panes wait meanwhile; `initialize` / `tools/list` do not.
    pub fn set_start_gate(&self, gate: watch::Receiver<bool>) {
        *self.start_gate.lock().unwrap_or_else(|e| e.into_inner()) = Some(gate);
    }

    /// Navigate `pane_ids` (all when empty) to `url_or_path` as soon as the panes
    /// first start, before any request sees them.
    pub fn set_initial_navigation(&self, url_or_path: &str, pane_ids: Vec<String>) {
        *self.initial_nav.lock().unwrap_or_else(|e| e.into_inner()) = Some((url_or_path.to_string(), pane_ids));
    }

    /// Point a pane at a Flutter VM Service (found in `flutter run` output).
    /// Running panes restart to attach; returns whether anything changed.
    pub async fn attach_flutter_vm(&self, pane_id: &str, uri: &str) -> Result<bool> {
        crate::drivers::flutter::normalize_vm_uri(uri).map_err(|e| invalid(format!("{e:#}")))?;
        self.update_pane(pane_id, |p| {
            let changed = p.flutter_vm_uri.as_deref() != Some(uri);
            p.flutter_vm_uri = Some(uri.to_string());
            changed
        })
        .await
    }

    /// Set the device a pane drives (the simulator / emulator `wia up` resolved or booted).
    pub async fn set_device_id(&self, pane_id: &str, device_id: &str) -> Result<bool> {
        self.update_pane(pane_id, |p| {
            let changed = p.device_id.as_deref() != Some(device_id);
            p.device_id = Some(device_id.to_string());
            changed
        })
        .await
    }

    async fn update_pane(&self, pane_id: &str, f: impl FnOnce(&mut PaneConfig) -> bool) -> Result<bool> {
        let (cfg, preset) = {
            let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
            let pane = cur
                .config
                .panes
                .iter_mut()
                .find(|p| p.id == pane_id)
                .ok_or_else(|| anyhow::Error::from(WiaError::UnknownPane(pane_id.to_string())))?;
            if !f(pane) {
                return Ok(false);
            }
            (cur.config.clone(), cur.preset.clone())
        };
        // Panes that are not running yet pick the change up when they start.
        if self.orch.read().await.is_some() {
            self.restart(cfg, preset).await?;
        }
        Ok(true)
    }

    pub fn logs(&self) -> &Arc<LogManager> {
        &self.logs
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    pub fn uptime_ms(&self) -> u64 {
        ms_since(self.started)
    }

    pub fn preset(&self) -> String {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).preset.clone()
    }

    pub fn config(&self) -> WiaConfig {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).config.clone()
    }

    fn emit(&self, ev: SessionEvent) {
        let _ = self.events.send(ev);
    }

    /// Start the panes now instead of on the first request.
    pub async fn warm_up(&self) -> Result<()> {
        self.orch().await.map(|_| ())
    }

    /// The running orchestrator, starting it if needed.
    async fn orch(&self) -> Result<RwLockReadGuard<'_, Orchestrator>> {
        {
            let g = self.orch.read().await;
            if let Ok(g) = RwLockReadGuard::try_map(g, Option::as_ref) {
                return Ok(g);
            }
        }
        let gate = self.start_gate.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(mut gate) = gate {
            // A dropped sender opens the gate too.
            let _ = gate.wait_for(|open| *open).await;
        }
        {
            let mut w = self.orch.write().await;
            if self.closed.load(Ordering::SeqCst) {
                anyhow::bail!("the session is shutting down");
            }
            if w.is_none() {
                let cfg = self.config();
                let o = Orchestrator::start_with_logs(cfg, self.logs.clone()).await?;
                let first = self.initial_nav.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some((url, panes)) = first {
                    match o.navigate_all(&url, &panes).await {
                        Ok(out) => {
                            for f in out.iter().filter(|o| !o.ok) {
                                tracing::warn!(pane = %f.pane_id, "initial navigation: {}", f.detail.as_deref().unwrap_or("?"));
                            }
                        }
                        Err(e) => tracing::warn!("initial navigation: {e:#}"),
                    }
                    *self.last_nav.lock().unwrap_or_else(|e| e.into_inner()) = Some(url);
                }
                *w = Some(o);
            }
        }
        let g = self.orch.read().await;
        RwLockReadGuard::try_map(g, Option::as_ref).map_err(|_| anyhow::anyhow!("panes stopped"))
    }

    /// Stop every pane (and the browser this session launched). Panes are never
    /// started again afterwards, so a warm-up still in flight cannot leave a browser behind.
    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(o) = self.orch.write().await.take() {
            o.shutdown().await;
        }
    }

    fn pane_infos(&self, orch: &Orchestrator) -> Vec<PaneInfo> {
        let caps = self.captures.lock().unwrap_or_else(|e| e.into_inner());
        orch.panes()
            .iter()
            .map(|h| PaneInfo {
                id: h.config.id.clone(),
                label: h.config.display_label().to_string(),
                kind: h.config.kind,
                status: if h.driver.is_some() { PaneStatus::Ready } else { PaneStatus::Unavailable },
                error: h.error.clone(),
                url_base: h.config.url_base.clone(),
                viewport: h.config.viewport.clone(),
                no_render: h.config.no_render,
                last_capture: caps.latest.get(&h.config.id).cloned(),
            })
            .collect()
    }

    fn state_of(&self, orch: &Orchestrator) -> PanesState {
        let panes = self.pane_infos(orch);
        let web: Vec<&PaneInfo> = panes.iter().filter(|p| p.kind == PaneKind::Web).collect();
        PanesState {
            preset: self.preset(),
            no_render: !web.is_empty() && web.iter().all(|p| p.no_render),
            last_navigation: self.last_nav.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            panes,
        }
    }

    pub async fn state(&self) -> Result<PanesState> {
        let o = self.orch().await?;
        Ok(self.state_of(&o))
    }

    pub async fn devices(&self) -> Discovery {
        Discovery::probe().await
    }

    /// Build the config a [`ConfigureRequest`] asks for, starting from `current`.
    pub fn plan_config(
        current: &WiaConfig,
        current_preset: &str,
        req: &ConfigureRequest,
    ) -> Result<(WiaConfig, String)> {
        let (mut cfg, preset) = match (&req.preset, &req.panes) {
            (Some(_), Some(_)) => return Err(invalid("give either `preset` or `panes`, not both")),
            (Some(p), None) => {
                let mut cfg = WiaConfig::preset(p).map_err(|e| invalid(format!("{e:#}")))?;
                // Keep where the browser comes from and where artifacts go.
                cfg.chrome = current.chrome.clone();
                cfg.artifacts_dir = current.artifacts_dir.clone();
                cfg.log_buffer = current.log_buffer;
                cfg.diff = current.diff;
                (cfg, p.clone())
            }
            (None, Some(panes)) => {
                if panes.is_empty() {
                    return Err(invalid("`panes` must not be empty"));
                }
                let mut cfg = current.clone();
                cfg.panes = panes.clone();
                (cfg, "custom".to_string())
            }
            (None, None) => (current.clone(), current_preset.to_string()),
        };
        if let Some(nr) = req.no_render {
            for p in &mut cfg.panes {
                p.no_render = nr;
            }
        }
        cfg.validate().map_err(|e| invalid(format!("{e:#}")))?;
        Ok((for_server(cfg), preset))
    }

    /// Restart the panes with a new preset, pane list or `no_render` setting.
    /// The last navigation is replayed so the panes show the same screen.
    pub async fn configure(&self, req: &ConfigureRequest) -> Result<PanesState> {
        let (cfg, preset) = {
            let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
            Self::plan_config(&cur.config, &cur.preset, req)?
        };
        self.restart(cfg, preset).await
    }

    /// Stop the panes, switch to `cfg` and start them again.
    async fn restart(&self, cfg: WiaConfig, preset: String) -> Result<PanesState> {
        self.emit(SessionEvent::Reconfiguring);
        {
            let mut w = self.orch.write().await;
            if self.closed.load(Ordering::SeqCst) {
                anyhow::bail!("the session is shutting down");
            }
            if let Some(old) = w.take() {
                old.shutdown().await;
            }
            {
                let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
                cur.config = cfg.clone();
                cur.preset = preset;
            }
            self.captures.lock().unwrap_or_else(|e| e.into_inner()).latest.clear();
            *w = Some(Orchestrator::start_with_logs(cfg, self.logs.clone()).await?);
        }
        let last = self.last_nav.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(url) = last {
            let o = self.orch().await?;
            let _ = o.navigate_all(&url, &[]).await;
        }
        let state = self.state().await?;
        self.emit(SessionEvent::State { state: state.clone() });
        Ok(state)
    }

    fn errors_since(&self, since: DateTime<Utc>, panes: &[String]) -> Vec<LogEntry> {
        let filter = LogFilter { min_level: Some(LogLevel::Error), panes: panes.to_vec(), ..Default::default() };
        self.logs.query(&filter, Utc::now()).into_iter().filter(|e| e.timestamp >= since).collect()
    }

    /// Apply `action` on the selected panes (all when empty), optionally screenshotting afterwards.
    pub async fn act(&self, action: &Action, pane_ids: &[String], capture: bool) -> Result<ActReport> {
        let t = Instant::now();
        let since = Utc::now();
        let outcomes = {
            let o = self.orch().await?;
            o.act_all(action, pane_ids).await?
        };
        if let Action::Navigate { url_or_path } = action {
            *self.last_nav.lock().unwrap_or_else(|e| e.into_inner()) = Some(url_or_path.clone());
        }
        let capture = if capture { Some(self.capture_inner(pane_ids, action.name()).await?) } else { None };
        let report = ActReport {
            action: action.name().to_string(),
            ok: outcomes.iter().all(|o| o.ok),
            outcomes,
            new_errors: self.errors_since(since, pane_ids),
            capture,
            elapsed_ms: ms_since(t),
        };
        self.emit(SessionEvent::Action { report: report.clone() });
        Ok(report)
    }

    pub async fn navigate(&self, url_or_path: &str, pane_ids: &[String], capture: bool) -> Result<ActReport> {
        if url_or_path.trim().is_empty() {
            return Err(invalid("url_or_path must not be empty"));
        }
        self.act(&Action::Navigate { url_or_path: url_or_path.trim().to_string() }, pane_ids, capture).await
    }

    /// Render-free snapshot: URL, condensed UI tree and recent errors per pane.
    pub async fn inspect(&self, pane_ids: &[String], max_lines: usize) -> Result<InspectReport> {
        let t = Instant::now();
        let o = self.orch().await?;
        let panes = o.inspect_fast(pane_ids, max_lines).await?;
        Ok(InspectReport { panes, elapsed_ms: ms_since(t) })
    }

    fn store(&self, pane_id: &str, png: Vec<u8>, path: &std::path::Path) -> CaptureRef {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (width, height) = png_dimensions(&png).unwrap_or((0, 0));
        let r = CaptureRef {
            url: format!("/api/captures/{id}.png"),
            id: id.clone(),
            pane_id: pane_id.to_string(),
            // Absolute, so clients in another working directory can open it.
            path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()).display().to_string(),
            width,
            height,
            bytes: png.len(),
            taken_at: Utc::now(),
        };
        let mut caps = self.captures.lock().unwrap_or_else(|e| e.into_inner());
        caps.insert(id, Arc::new(png));
        r
    }

    fn remember_latest(&self, r: &CaptureRef) {
        self.captures.lock().unwrap_or_else(|e| e.into_inner()).latest.insert(r.pane_id.clone(), r.clone());
    }

    /// PNG bytes of a capture taken by this session.
    pub fn capture_png(&self, id: &str) -> Option<Arc<Vec<u8>>> {
        self.captures.lock().unwrap_or_else(|e| e.into_inner()).images.get(id).cloned()
    }

    async fn capture_inner(&self, pane_ids: &[String], label: &str) -> Result<CaptureReport> {
        let t = Instant::now();
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let name = format!("{n:04}-{label}");
        let shots = {
            let o = self.orch().await?;
            o.capture_all(&name, pane_ids).await?
        };
        let mut captures = Vec::new();
        let mut errors = Vec::new();
        for (pane_id, r) in shots {
            match r.and_then(|p| std::fs::read(&p).map(|png| (png, p)).context("reading the screenshot back")) {
                Ok((png, path)) => {
                    let c = self.store(&pane_id, png, &path);
                    self.remember_latest(&c);
                    captures.push(c);
                }
                Err(e) => errors.push(PaneError { pane_id, error: format!("{e:#}") }),
            }
        }
        Ok(CaptureReport { captures, errors, elapsed_ms: ms_since(t) })
    }

    /// Screenshot the selected panes at once.
    pub async fn capture(&self, pane_ids: &[String], name: Option<&str>) -> Result<CaptureReport> {
        let report = self.capture_inner(pane_ids, name.unwrap_or("capture")).await?;
        self.emit(SessionEvent::Capture { report: report.clone() });
        Ok(report)
    }

    /// Screenshot two panes at the same moment and compare their pixels.
    pub async fn diff_pixels(&self, left: &str, right: &str, params: &DiffParams) -> Result<PixelDiffReport> {
        let t = Instant::now();
        let o = self.orch().await?;
        let opts = params.apply(o.config().diff.into())?;
        let r = o.diff_panes(left, right, &opts).await?;
        drop(o);
        let read = |p: &std::path::Path| std::fs::read(p).with_context(|| format!("reading {}", p.display()));
        let left_capture = self.store(left, read(&r.left_png)?, &r.left_png);
        let right_capture = self.store(right, read(&r.right_png)?, &r.right_png);
        // The diff files are overwritten by the next diff of the same pair; keep a copy per id.
        let highlight = self.store(&format!("{left}-vs-{right}"), r.pixel.highlight_png.clone(), &r.highlight_png);
        Ok(PixelDiffReport {
            left: left.into(),
            right: right.into(),
            width: r.pixel.width,
            height: r.pixel.height,
            diff_pixels: r.pixel.diff_pixels,
            total_pixels: r.pixel.total_pixels,
            diff_pct: r.pixel.diff_pct,
            highlight,
            left_capture,
            right_capture,
            elapsed_ms: ms_since(t),
        })
    }

    /// Compare two panes' UI trees by visible text and labels. No screenshots.
    pub async fn diff_structure(&self, left: &str, right: &str, include_roles: bool) -> Result<StructureReport> {
        let t = Instant::now();
        let o = self.orch().await?;
        let diff = o.diff_structure(left, right, &StructureOptions { include_roles }).await?;
        Ok(StructureReport { left: left.into(), right: right.into(), diff, elapsed_ms: ms_since(t) })
    }

    /// Pixel and structural diff at once.
    pub async fn diff_both(
        &self,
        left: &str,
        right: &str,
        params: &DiffParams,
        include_roles: bool,
    ) -> Result<CombinedDiff> {
        let t = Instant::now();
        // Reject bad parameters and unknown panes before doing any work.
        params.apply(DiffOptions::default())?;
        {
            let o = self.orch().await?;
            for id in [left, right] {
                if !o.panes().iter().any(|h| h.config.id == id) {
                    return Err(WiaError::UnknownPane(id.to_string()).into());
                }
            }
        }
        let (px, st) =
            tokio::join!(self.diff_pixels(left, right, params), self.diff_structure(left, right, include_roles));
        let (pixel, pixel_error) = match px {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let (structure, structure_error) = match st {
            Ok(s) => (Some(s), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        Ok(CombinedDiff { pixel, pixel_error, structure, structure_error, elapsed_ms: ms_since(t) })
    }

    pub fn query_logs(&self, q: &LogQuery) -> Result<Vec<LogEntry>> {
        let mut filter = LogFilter {
            panes: q.pane_ids.clone(),
            sources: q.sources.clone(),
            since_secs: q.since_secs,
            ..Default::default()
        };
        if let Some(pat) = q.query.as_deref().filter(|p| !p.is_empty()) {
            filter = filter.with_pattern(&format!("(?i){pat}")).map_err(|e| invalid(format!("query: {e}")))?;
        }
        let levels: BTreeSet<LogLevel> = q.levels.iter().copied().collect();
        let mut out: Vec<LogEntry> = self
            .logs
            .query(&filter, Utc::now())
            .into_iter()
            .filter(|e| levels.is_empty() || levels.contains(&e.level))
            .collect();
        if let Some(n) = q.limit {
            let skip = out.len().saturating_sub(n);
            out.drain(..skip);
        }
        Ok(out)
    }

    pub fn clear_logs(&self) {
        self.logs.clear();
        self.emit(SessionEvent::LogsCleared);
    }

    pub async fn ui_trees(&self, pane_ids: &[String]) -> Result<Vec<TreeResult>> {
        let o = self.orch().await?;
        let trees = o.ui_tree_all(pane_ids).await?;
        Ok(trees
            .into_iter()
            .map(|(pane_id, r)| match r {
                Ok(t) => TreeResult { pane_id, node_count: t.count(), tree: Some(t), error: None },
                Err(e) => TreeResult { pane_id, tree: None, error: Some(format!("{e:#}")), node_count: 0 },
            })
            .collect())
    }

    pub async fn run_scenario(&self, scenario: &Scenario) -> Result<ScenarioReport> {
        if scenario.steps.is_empty() {
            return Err(invalid("a scenario needs at least one step"));
        }
        let o = self.orch().await?;
        o.run_scenario(scenario).await
    }

    /// Ids of the configured panes, in order.
    pub fn pane_ids(&self) -> Vec<String> {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).config.panes.iter().map(|p| p.id.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PaneKind;

    fn unreachable_flutter() -> WiaConfig {
        let mut cfg = WiaConfig::default();
        let mut f = PaneConfig::new("flutter", PaneKind::FlutterVm);
        f.flutter_vm_uri = Some("ws://127.0.0.1:9/x=/ws".into());
        cfg.panes = vec![f];
        cfg
    }

    #[test]
    fn png_dimensions_reads_ihdr() {
        let img = image::RgbaImage::from_pixel(7, 3, image::Rgba([0, 0, 0, 255]));
        let png = crate::diff::encode_png(&img).unwrap();
        assert_eq!(png_dimensions(&png), Some((7, 3)));
        assert_eq!(png_dimensions(b"not a png"), None);
    }

    #[test]
    fn capture_store_drops_oldest_beyond_budget() {
        let mut s = CaptureStore::default();
        let big = Arc::new(vec![0u8; CAPTURE_MEMORY_BYTES / 2 + 1]);
        s.insert("a".into(), big.clone());
        s.insert("b".into(), big.clone());
        assert!(!s.images.contains_key("a") && s.images.contains_key("b"));
        s.insert("c".into(), Arc::new(vec![0u8; CAPTURE_MEMORY_BYTES * 2]));
        assert_eq!(s.order.len(), 1);
        assert!(s.images.contains_key("c"));
    }

    #[test]
    fn plan_config_presets_panes_and_no_render() {
        let cur = WiaConfig::preset("fast").unwrap();
        let (cfg, p) = Session::plan_config(
            &cur,
            "fast",
            &ConfigureRequest { preset: Some("default".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(p, "default");
        assert_eq!(cfg.panes.len(), 3);
        assert!(!cfg.chrome.persistent, "servers never use the shared persistent browser");
        let (cfg, p) =
            Session::plan_config(&cur, "fast", &ConfigureRequest { no_render: Some(false), ..Default::default() })
                .unwrap();
        assert_eq!(p, "fast");
        assert!(cfg.panes.iter().all(|p| !p.no_render));
        let panes = vec![PaneConfig::new("solo", PaneKind::Web)];
        let (cfg, p) = Session::plan_config(
            &cur,
            "fast",
            &ConfigureRequest { panes: Some(panes.clone()), no_render: Some(true), ..Default::default() },
        )
        .unwrap();
        assert_eq!((p.as_str(), cfg.panes.len(), cfg.panes[0].no_render), ("custom", 1, true));
        for bad in [
            ConfigureRequest { preset: Some("nope".into()), ..Default::default() },
            ConfigureRequest { preset: Some("fast".into()), panes: Some(panes), ..Default::default() },
            ConfigureRequest { panes: Some(vec![]), ..Default::default() },
        ] {
            let e = Session::plan_config(&cur, "fast", &bad).unwrap_err();
            assert!(matches!(e.downcast_ref::<WiaError>(), Some(WiaError::InvalidInput(_))), "{e:#}");
        }
    }

    #[test]
    fn diff_params_validate_and_override() {
        let o = DiffParams { crop_top_pct: Some(5.0), tolerance: Some(3), ..Default::default() }
            .apply(DiffOptions::default())
            .unwrap();
        assert_eq!((o.crop_top_pct, o.tolerance, o.normalize_size), (5.0, 3, true));
        assert!(DiffParams { crop_top_pct: Some(120.0), ..Default::default() }.apply(DiffOptions::default()).is_err());
        assert!(DiffParams { crop_top_pct: Some(60.0), crop_bottom_pct: Some(40.0), ..Default::default() }
            .apply(DiffOptions::default())
            .is_err());
    }

    #[tokio::test]
    async fn no_panes_start_after_shutdown() {
        let s = Session::new(unreachable_flutter(), "config");
        s.shutdown().await;
        assert!(s.warm_up().await.is_err(), "a late warm-up must not start panes");
        assert!(s.configure(&ConfigureRequest::default()).await.is_err());
        assert!(s.orch.read().await.is_none());
    }

    #[tokio::test]
    async fn logs_filter_by_exact_levels_query_and_limit() {
        let s = Session::new(unreachable_flutter(), "config");
        for (lvl, msg) in [
            (LogLevel::Info, "hello"),
            (LogLevel::Warn, "Careful"),
            (LogLevel::Error, "boom 1"),
            (LogLevel::Error, "BOOM 2"),
            (LogLevel::Debug, "noise"),
        ] {
            s.logs().push(LogEntry::now("flutter", lvl, LogSource::Flutter, msg));
        }
        let q = |levels: Vec<LogLevel>, query: Option<&str>, limit: Option<usize>| LogQuery {
            levels,
            query: query.map(String::from),
            limit,
            ..Default::default()
        };
        assert_eq!(s.query_logs(&q(vec![], None, None)).unwrap().len(), 5);
        let warn_err = s.query_logs(&q(vec![LogLevel::Warn, LogLevel::Debug], None, None)).unwrap();
        assert_eq!(warn_err.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["Careful", "noise"]);
        let booms = s.query_logs(&q(vec![], Some("boom"), Some(1))).unwrap();
        assert_eq!(booms.len(), 1);
        assert_eq!(booms[0].message, "BOOM 2");
        assert!(s.query_logs(&q(vec![], Some("("), None)).is_err());
        let mut rx = s.subscribe();
        s.clear_logs();
        assert!(matches!(rx.recv().await.unwrap(), SessionEvent::LogsCleared));
        assert!(s.query_logs(&LogQuery::default()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn unavailable_panes_are_reported_and_reconfigure_keeps_log_subscribers() {
        let s = Session::new(unreachable_flutter(), "config");
        let st = s.state().await.unwrap();
        assert_eq!(st.panes.len(), 1);
        assert_eq!(st.panes[0].status, PaneStatus::Unavailable);
        let r = s.act(&Action::Reload, &[], false).await.unwrap();
        assert!(!r.ok);
        assert!(s.act(&Action::Reload, &["nope".into()], false).await.is_err());
        let snap = s.inspect(&[], 10).await.unwrap();
        assert_eq!(snap.panes[0].status, PaneStatus::Unavailable);
        let cap = s.capture(&[], None).await.unwrap();
        assert!(cap.captures.is_empty() && cap.errors.len() == 1);
        let both = s.diff_both("flutter", "flutter", &DiffParams::default(), false).await.unwrap();
        assert!(both.pixel.is_none() && both.pixel_error.is_some() && both.structure_error.is_some());
        assert!(s.diff_both("flutter", "zzz", &DiffParams::default(), false).await.is_err());

        let mut logs = s.logs().subscribe();
        let mut f2 = PaneConfig::new("flutter2", PaneKind::FlutterVm);
        f2.flutter_vm_uri = Some("ws://127.0.0.1:9/y=/ws".into());
        let st = s.configure(&ConfigureRequest { panes: Some(vec![f2]), ..Default::default() }).await.unwrap();
        assert_eq!((st.preset.as_str(), st.panes[0].id.as_str()), ("custom", "flutter2"));
        s.logs().push(LogEntry::now("flutter2", LogLevel::Info, LogSource::Flutter, "still here"));
        assert_eq!(logs.recv().await.unwrap().message, "still here");
        s.shutdown().await;
    }

    #[tokio::test]
    async fn start_gate_holds_panes_and_late_vm_uris_restart_them() {
        let mut cfg = WiaConfig::default();
        let mut f = PaneConfig::new("app", PaneKind::FlutterVm);
        f.start_cmd = Some("flutter run".into());
        cfg.panes = vec![f];
        let s = Session::new(cfg, "config");
        let (open, gate) = watch::channel(false);
        s.set_start_gate(gate);

        // Before the gate opens: config changes only, nothing starts.
        assert!(s.attach_flutter_vm("app", "http://127.0.0.1:9/a=/").await.unwrap());
        assert!(!s.attach_flutter_vm("app", "http://127.0.0.1:9/a=/").await.unwrap(), "same URI twice");
        assert!(s.attach_flutter_vm("app", "not a uri").await.is_err());
        assert!(s.attach_flutter_vm("nope", "http://127.0.0.1:9/a=/").await.is_err());
        assert!(s.set_device_id("app", "emulator-5554").await.unwrap());
        let waiting = {
            let s = s.clone();
            tokio::spawn(async move { s.state().await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "panes wait for the gate");
        assert!(s.orch.read().await.is_none());

        open.send(true).unwrap();
        let st = waiting.await.unwrap().unwrap();
        assert_eq!(st.panes[0].status, PaneStatus::Unavailable, "nothing listens on port 9");
        let pane = s.config().panes[0].clone();
        assert_eq!(pane.flutter_vm_uri.as_deref(), Some("http://127.0.0.1:9/a=/"));
        assert_eq!(pane.device_id.as_deref(), Some("emulator-5554"));

        // After start: a new URI (a restarted `flutter run`) restarts the panes.
        let mut events = s.subscribe();
        assert!(s.attach_flutter_vm("app", "ws://127.0.0.1:9/b=/ws").await.unwrap());
        assert!(matches!(events.recv().await.unwrap(), SessionEvent::Reconfiguring));
        assert_eq!(s.config().panes[0].flutter_vm_uri.as_deref(), Some("ws://127.0.0.1:9/b=/ws"));
        s.shutdown().await;
    }
}
