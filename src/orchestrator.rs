//! Drive every pane together: actions, captures, diffs, render-free inspection and scenarios.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use futures_util::future::join_all;
use serde::Serialize;

use crate::config::{PaneConfig, WiaConfig};
use crate::diff::{diff_images, diff_structure, DiffOptions, PixelDiff, StructureDiff, StructureOptions};
use crate::drivers::android::AndroidDriver;
use crate::drivers::flutter::FlutterDriver;
use crate::drivers::ios::IosDriver;
use crate::drivers::web::{ChromeHost, WebDriver};
use crate::drivers::TargetDriver;
use crate::error::WiaError;
use crate::logs::{LogFilter, LogManager};
use crate::model::{
    one_line, Action, FastInspectSnapshot, LogLevel, PaneKind, PaneStatus, Scenario, ScenarioReport, ScenarioStep,
    StepResult, UiNode,
};

/// A configured pane and, when it could be reached, its driver.
pub struct PaneHandle {
    pub config: PaneConfig,
    pub driver: Option<Arc<dyn TargetDriver>>,
    /// Why the driver is missing.
    pub error: Option<String>,
}

/// Result of one operation on one pane.
#[derive(Debug, Clone, Serialize)]
pub struct PaneOutcome {
    pub pane_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PaneDiffReport {
    pub left: String,
    pub right: String,
    #[serde(flatten)]
    pub pixel: PixelDiff,
    pub left_png: PathBuf,
    pub right_png: PathBuf,
    pub highlight_png: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct BaselineComparison {
    pub pane_id: String,
    pub pixel: Option<PixelDiff>,
    pub highlight_png: Option<PathBuf>,
    pub structure: Option<StructureDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct Orchestrator {
    config: WiaConfig,
    panes: Vec<PaneHandle>,
    logs: Arc<LogManager>,
    chrome: Option<Arc<ChromeHost>>,
    run_dir: PathBuf,
}

fn ms_since(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

fn sanitize(name: &str) -> String {
    let s: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect();
    if s.is_empty() || s.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        s
    }
}

impl Orchestrator {
    /// Start every configured pane concurrently. Panes whose target cannot be
    /// reached are kept as unavailable instead of failing the whole start.
    pub async fn start(config: WiaConfig) -> Result<Self> {
        let logs = LogManager::new(config.log_buffer);
        Self::start_with_logs(config, logs).await
    }

    /// Like [`Orchestrator::start`], but panes write into an existing log buffer.
    /// Long-running servers use this so log subscribers survive a reconfiguration.
    pub async fn start_with_logs(config: WiaConfig, logs: Arc<LogManager>) -> Result<Self> {
        config.validate()?;
        let needs_chrome = config.panes.iter().any(|p| p.kind == PaneKind::Web);
        let (chrome, chrome_err) = if needs_chrome {
            match ChromeHost::start(&config.chrome).await {
                Ok(h) => (Some(h), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        } else {
            (None, None)
        };
        let starts = config.panes.iter().map(|pane| {
            let logs = logs.clone();
            let chrome = chrome.clone();
            let chrome_err = chrome_err.clone();
            async move {
                let r: Result<Arc<dyn TargetDriver>> = match pane.kind {
                    PaneKind::Web => match chrome {
                        Some(host) => WebDriver::start(pane.clone(), host, logs).await.map(|d| Arc::new(d) as _),
                        None => Err(anyhow!(chrome_err.unwrap_or_else(|| "browser unavailable".into()))),
                    },
                    PaneKind::IosSim => IosDriver::start(pane.clone(), logs).await.map(|d| Arc::new(d) as _),
                    PaneKind::AndroidEmu => AndroidDriver::start(pane.clone(), logs).await.map(|d| Arc::new(d) as _),
                    PaneKind::FlutterVm => {
                        let uri = pane.flutter_vm_uri.clone().unwrap_or_default();
                        FlutterDriver::start(&pane.id, &uri, logs).await.map(|d| Arc::new(d) as _)
                    }
                };
                match r {
                    Ok(driver) => PaneHandle { config: pane.clone(), driver: Some(driver), error: None },
                    Err(e) => {
                        tracing::debug!(pane = %pane.id, "pane unavailable: {e:#}");
                        PaneHandle { config: pane.clone(), driver: None, error: Some(format!("{e:#}")) }
                    }
                }
            }
        });
        let panes = join_all(starts).await;
        let run_dir = config.artifacts_dir.join(Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string());
        Ok(Self { config, panes, logs, chrome, run_dir })
    }

    pub fn config(&self) -> &WiaConfig {
        &self.config
    }

    pub fn logs(&self) -> &Arc<LogManager> {
        &self.logs
    }

    pub fn panes(&self) -> &[PaneHandle] {
        &self.panes
    }

    pub fn chrome(&self) -> Option<&Arc<ChromeHost>> {
        self.chrome.as_ref()
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn driver(&self, id: &str) -> Result<Arc<dyn TargetDriver>> {
        let h = self.panes.iter().find(|p| p.config.id == id).ok_or_else(|| WiaError::UnknownPane(id.to_string()))?;
        h.driver.clone().ok_or_else(|| {
            WiaError::PaneUnavailable { pane: id.to_string(), reason: h.error.clone().unwrap_or_default() }.into()
        })
    }

    /// Panes named in `ids` (all panes when empty). Unknown ids are an error.
    fn selected(&self, ids: &[String]) -> Result<Vec<&PaneHandle>> {
        if ids.is_empty() {
            return Ok(self.panes.iter().collect());
        }
        ids.iter()
            .map(|id| {
                self.panes.iter().find(|p| &p.config.id == id).ok_or_else(|| WiaError::UnknownPane(id.clone()).into())
            })
            .collect()
    }

    fn ensure_run_dir(&self) -> Result<&Path> {
        std::fs::create_dir_all(&self.run_dir).with_context(|| format!("creating {}", self.run_dir.display()))?;
        Ok(&self.run_dir)
    }

    /// Apply `action` to the selected panes in parallel. `Navigate` is resolved per pane.
    pub async fn act_all(&self, action: &Action, panes: &[String]) -> Result<Vec<PaneOutcome>> {
        let primary = self.config.primary_base().map(str::to_string);
        let futs = self.selected(panes)?.into_iter().map(|h| {
            let primary = primary.clone();
            async move {
                let t = Instant::now();
                let Some(driver) = &h.driver else {
                    return PaneOutcome {
                        pane_id: h.config.id.clone(),
                        ok: false,
                        detail: Some(format!("unavailable: {}", h.error.clone().unwrap_or_default())),
                        elapsed_ms: 0,
                    };
                };
                let resolved = match action {
                    Action::Navigate { url_or_path } => {
                        Action::Navigate { url_or_path: h.config.resolve_target(url_or_path, primary.as_deref()) }
                    }
                    other => other.clone(),
                };
                let detail = match &resolved {
                    Action::Navigate { url_or_path } => Some(url_or_path.clone()),
                    _ => None,
                };
                match driver.act(&resolved).await {
                    Ok(()) => PaneOutcome { pane_id: h.config.id.clone(), ok: true, detail, elapsed_ms: ms_since(t) },
                    Err(e) => PaneOutcome {
                        pane_id: h.config.id.clone(),
                        ok: false,
                        detail: Some(format!("{e:#}")),
                        elapsed_ms: ms_since(t),
                    },
                }
            }
        });
        Ok(join_all(futs).await)
    }

    pub async fn navigate_all(&self, url_or_path: &str, panes: &[String]) -> Result<Vec<PaneOutcome>> {
        self.act_all(&Action::Navigate { url_or_path: url_or_path.to_string() }, panes).await
    }

    /// Screenshot every selected pane into `<run_dir>/<name>-<pane>.png`.
    pub async fn capture_all(&self, name: &str, panes: &[String]) -> Result<Vec<(String, Result<PathBuf>)>> {
        let dir = self.ensure_run_dir()?.to_path_buf();
        let futs = self.selected(panes)?.into_iter().map(|h| {
            let dir = dir.clone();
            async move {
                let id = h.config.id.clone();
                let r = async {
                    let png = self.driver(&id)?.screenshot().await?;
                    let path = dir.join(format!("{}-{}.png", sanitize(name), sanitize(&id)));
                    std::fs::write(&path, png).with_context(|| format!("writing {}", path.display()))?;
                    Ok(path)
                }
                .await;
                (id, r)
            }
        });
        Ok(join_all(futs).await)
    }

    /// Screenshot two panes at the same moment and compare the pixels.
    pub async fn diff_panes(&self, left: &str, right: &str, opts: &DiffOptions) -> Result<PaneDiffReport> {
        let (l, r) = (self.driver(left)?, self.driver(right)?);
        let (lp, rp) = tokio::join!(l.screenshot(), r.screenshot());
        let (lp, rp) = (
            lp.with_context(|| format!("screenshot of {left}"))?,
            rp.with_context(|| format!("screenshot of {right}"))?,
        );
        let pixel = diff_images(&lp, &rp, opts)?;
        let dir = self.ensure_run_dir()?;
        let stem = format!("diff-{}-{}", sanitize(left), sanitize(right));
        let left_png = dir.join(format!("{stem}-left.png"));
        let right_png = dir.join(format!("{stem}-right.png"));
        let highlight_png = dir.join(format!("{stem}.png"));
        std::fs::write(&left_png, &lp)?;
        std::fs::write(&right_png, &rp)?;
        std::fs::write(&highlight_png, &pixel.highlight_png)?;
        Ok(PaneDiffReport { left: left.into(), right: right.into(), pixel, left_png, right_png, highlight_png })
    }

    /// Compare two panes' UI trees by text and labels. No screenshots.
    pub async fn diff_structure(&self, left: &str, right: &str, opts: &StructureOptions) -> Result<StructureDiff> {
        let (l, r) = (self.driver(left)?, self.driver(right)?);
        let (lt, rt) = tokio::join!(l.ui_tree(), r.ui_tree());
        Ok(diff_structure(
            &lt.with_context(|| format!("UI tree of {left}"))?,
            &rt.with_context(|| format!("UI tree of {right}"))?,
            opts,
        ))
    }

    pub async fn ui_tree_all(&self, panes: &[String]) -> Result<Vec<(String, Result<UiNode>)>> {
        let futs = self.selected(panes)?.into_iter().map(|h| async move {
            let id = h.config.id.clone();
            let r = match self.driver(&id) {
                Ok(d) => d.ui_tree().await,
                Err(e) => Err(e),
            };
            (id, r)
        });
        Ok(join_all(futs).await)
    }

    /// Render-free snapshot of every selected pane: URL, condensed UI tree and recent errors.
    pub async fn inspect_fast(&self, panes: &[String], max_lines: usize) -> Result<Vec<FastInspectSnapshot>> {
        let futs = self.selected(panes)?.into_iter().map(|h| async move {
            let t = Instant::now();
            let pane_id = h.config.id.clone();
            let recent_errors: Vec<String> = self
                .logs
                .query(
                    &LogFilter {
                        min_level: Some(LogLevel::Error),
                        panes: vec![pane_id.clone()],
                        limit: Some(10),
                        ..Default::default()
                    },
                    Utc::now(),
                )
                .into_iter()
                .map(|e| format!("{}: {}", e.source, one_line(&e.message, 240)))
                .collect();
            let Some(driver) = &h.driver else {
                return FastInspectSnapshot {
                    pane_id,
                    status: PaneStatus::Unavailable,
                    current_url: None,
                    ui_summary_lines: h.error.iter().map(|e| format!("unavailable: {}", one_line(e, 240))).collect(),
                    recent_errors,
                    elapsed_ms: ms_since(t),
                };
            };
            let (url, tree) = tokio::join!(driver.current_url(), driver.ui_tree());
            let (status, ui_summary_lines) = match tree {
                Ok(tree) => (PaneStatus::Ready, tree.summary_lines(max_lines)),
                Err(e) => (PaneStatus::Error, vec![format!("ui tree failed: {}", one_line(&format!("{e:#}"), 240))]),
            };
            FastInspectSnapshot {
                pane_id,
                status,
                current_url: url.ok().flatten(),
                ui_summary_lines,
                recent_errors,
                elapsed_ms: ms_since(t),
            }
        });
        Ok(join_all(futs).await)
    }

    fn baseline_dir(&self, name: &str) -> PathBuf {
        self.config.artifacts_dir.join("baselines").join(sanitize(name))
    }

    /// Store a screenshot and UI tree per pane as baseline `name`.
    pub async fn save_baseline(&self, name: &str, panes: &[String]) -> Result<(PathBuf, Vec<PaneOutcome>)> {
        let dir = self.baseline_dir(name);
        std::fs::create_dir_all(&dir)?;
        let futs = self.selected(panes)?.into_iter().map(|h| {
            let dir = dir.clone();
            async move {
                let t = Instant::now();
                let id = h.config.id.clone();
                let r: Result<()> = async {
                    let d = self.driver(&id)?;
                    let (png, tree) = tokio::join!(d.screenshot(), d.ui_tree());
                    let mut saved = false;
                    if let Ok(png) = png {
                        std::fs::write(dir.join(format!("{}.png", sanitize(&id))), png)?;
                        saved = true;
                    }
                    if let Ok(tree) = tree {
                        std::fs::write(
                            dir.join(format!("{}.tree.json", sanitize(&id))),
                            serde_json::to_vec_pretty(&tree)?,
                        )?;
                        saved = true;
                    }
                    if !saved {
                        bail!("neither a screenshot nor a UI tree could be taken");
                    }
                    Ok(())
                }
                .await;
                PaneOutcome {
                    pane_id: id,
                    ok: r.is_ok(),
                    detail: r.err().map(|e| format!("{e:#}")),
                    elapsed_ms: ms_since(t),
                }
            }
        });
        let outcomes = join_all(futs).await;
        Ok((dir, outcomes))
    }

    /// Compare the current state of each pane with baseline `name`.
    pub async fn compare_baseline(
        &self,
        name: &str,
        panes: &[String],
        opts: &DiffOptions,
    ) -> Result<Vec<BaselineComparison>> {
        let dir = self.baseline_dir(name);
        if !dir.is_dir() {
            bail!("no baseline `{name}` in {}", dir.display());
        }
        let out_dir = self.ensure_run_dir()?.to_path_buf();
        let futs = self.selected(panes)?.into_iter().map(|h| {
            let dir = dir.clone();
            let out_dir = out_dir.clone();
            async move {
                let id = h.config.id.clone();
                let mut c = BaselineComparison {
                    pane_id: id.clone(),
                    pixel: None,
                    highlight_png: None,
                    structure: None,
                    error: None,
                };
                let d = match self.driver(&id) {
                    Ok(d) => d,
                    Err(e) => {
                        c.error = Some(format!("{e:#}"));
                        return c;
                    }
                };
                let png_path = dir.join(format!("{}.png", sanitize(&id)));
                let tree_path = dir.join(format!("{}.tree.json", sanitize(&id)));
                let mut errors = Vec::new();
                if let Ok(base_png) = std::fs::read(&png_path) {
                    match d.screenshot().await.and_then(|now| diff_images(&base_png, &now, opts)) {
                        Ok(p) => {
                            let hl = out_dir.join(format!("baseline-{}-{}.png", sanitize(name), sanitize(&id)));
                            if std::fs::write(&hl, &p.highlight_png).is_ok() {
                                c.highlight_png = Some(hl);
                            }
                            c.pixel = Some(p);
                        }
                        Err(e) => errors.push(format!("pixel: {e:#}")),
                    }
                }
                if let Ok(src) = std::fs::read(&tree_path) {
                    match (serde_json::from_slice::<UiNode>(&src), d.ui_tree().await) {
                        (Ok(base), Ok(now)) => {
                            c.structure = Some(diff_structure(&base, &now, &StructureOptions::default()))
                        }
                        (Err(e), _) => errors.push(format!("baseline tree: {e}")),
                        (_, Err(e)) => errors.push(format!("structure: {e:#}")),
                    }
                }
                if c.pixel.is_none() && c.structure.is_none() && errors.is_empty() {
                    errors.push("baseline has nothing for this pane".into());
                }
                if !errors.is_empty() {
                    c.error = Some(errors.join("; "));
                }
                c
            }
        });
        Ok(join_all(futs).await)
    }

    /// Run a scenario step by step. Failing steps are recorded and the run continues.
    pub async fn run_scenario(&self, scenario: &Scenario) -> Result<ScenarioReport> {
        let started_at = Utc::now();
        let t0 = Instant::now();
        let scope = scenario.panes.clone();
        self.selected(&scope)?;
        let pick = |step_panes: &Vec<String>| if step_panes.is_empty() { scope.clone() } else { step_panes.clone() };
        let mut steps = Vec::new();
        for (index, step) in scenario.steps.iter().enumerate() {
            let t = Instant::now();
            let (ok, detail) = match self.run_step(step, &pick, started_at).await {
                Ok(r) => r,
                Err(e) => (false, format!("{e:#}")),
            };
            steps.push(StepResult { index, kind: step.kind().to_string(), ok, detail, elapsed_ms: ms_since(t) });
        }
        let counts_filter = LogFilter { panes: scope.clone(), ..Default::default() };
        let mut log_counts = std::collections::BTreeMap::new();
        for e in self.logs.query(&counts_filter, Utc::now()).into_iter().filter(|e| e.timestamp >= started_at) {
            log_counts.entry(e.pane_id.clone()).or_insert_with(crate::model::LogCounts::default).add(e.level);
        }
        let dir = self.ensure_run_dir()?;
        let report = ScenarioReport {
            name: scenario.name.clone(),
            started_at,
            elapsed_ms: ms_since(t0),
            passed: steps.iter().all(|s| s.ok),
            steps,
            log_counts,
            artifacts_dir: dir.display().to_string(),
        };
        let path = dir.join(format!("scenario-{}.json", sanitize(&scenario.name)));
        std::fs::write(&path, serde_json::to_vec_pretty(&report)?)?;
        Ok(report)
    }

    async fn run_step(
        &self,
        step: &ScenarioStep,
        pick: &(dyn Fn(&Vec<String>) -> Vec<String> + Sync),
        started_at: chrono::DateTime<Utc>,
    ) -> Result<(bool, String)> {
        Ok(match step {
            ScenarioStep::Act { action, panes } => {
                let outcomes = self.act_all(action, &pick(panes)).await?;
                let failed: Vec<String> = outcomes
                    .iter()
                    .filter(|o| !o.ok)
                    .map(|o| format!("{}: {}", o.pane_id, o.detail.clone().unwrap_or_default()))
                    .collect();
                if failed.is_empty() {
                    (true, format!("{} on {} pane(s)", action.name(), outcomes.len()))
                } else {
                    (false, failed.join("; "))
                }
            }
            ScenarioStep::Capture { name } => {
                let shots = self.capture_all(name, &pick(&Vec::new())).await?;
                let ok = shots.iter().all(|(_, r)| r.is_ok());
                let detail = shots
                    .iter()
                    .map(|(id, r)| match r {
                        Ok(p) => format!("{id}: {}", p.display()),
                        Err(e) => format!("{id}: {e:#}"),
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                (ok, detail)
            }
            ScenarioStep::DiffPixels { left, right, max_diff_pct } => {
                let r = self.diff_panes(left, right, &self.config.diff.into()).await?;
                let ok = max_diff_pct.is_none_or(|max| r.pixel.diff_pct <= max);
                (ok, format!("{:.2}% differ ({})", r.pixel.diff_pct, r.highlight_png.display()))
            }
            ScenarioStep::DiffStructure { left, right, min_similarity } => {
                let d = self.diff_structure(left, right, &StructureOptions::default()).await?;
                let ok = min_similarity.is_none_or(|min| d.similarity_ratio >= min);
                (
                    ok,
                    format!(
                        "similarity {:.3}; only in {left}: {:?}; only in {right}: {:?}",
                        d.similarity_ratio,
                        d.only_in_left.iter().take(10).collect::<Vec<_>>(),
                        d.only_in_right.iter().take(10).collect::<Vec<_>>()
                    ),
                )
            }
            ScenarioStep::ExpectText { text, panes } => {
                let trees = self.ui_tree_all(&pick(panes)).await?;
                let missing: Vec<String> = trees
                    .iter()
                    .filter_map(|(id, t)| match t {
                        Ok(t) if t.find(text).is_some() => None,
                        Ok(_) => Some(format!("{id}: not found")),
                        Err(e) => Some(format!("{id}: {e:#}")),
                    })
                    .collect();
                if missing.is_empty() {
                    (true, format!("`{text}` present"))
                } else {
                    (false, missing.join("; "))
                }
            }
            ScenarioStep::ExpectNoErrors { panes } => {
                let filter = LogFilter { min_level: Some(LogLevel::Error), panes: pick(panes), ..Default::default() };
                let errors: Vec<String> = self
                    .logs
                    .query(&filter, Utc::now())
                    .into_iter()
                    .filter(|e| e.timestamp >= started_at)
                    .map(|e| format!("{}: {}", e.pane_id, one_line(&e.message, 160)))
                    .collect();
                if errors.is_empty() {
                    (true, "no errors".into())
                } else {
                    (
                        false,
                        format!(
                            "{} error(s): {}",
                            errors.len(),
                            errors.iter().take(5).cloned().collect::<Vec<_>>().join("; ")
                        ),
                    )
                }
            }
        })
    }

    /// Stop every driver and any browser this orchestrator launched.
    pub async fn shutdown(self) {
        join_all(self.panes.iter().filter_map(|h| h.driver.as_ref()).map(|d| d.shutdown())).await;
        if let Some(host) = &self.chrome {
            host.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_names() {
        assert_eq!(sanitize("home page/v2"), "home_page_v2");
        assert_eq!(sanitize(".."), "_");
        assert_eq!(sanitize(""), "_");
        assert_eq!(sanitize("a-b_c.png"), "a-b_c.png");
    }

    #[tokio::test]
    async fn unreachable_panes_are_reported_not_fatal() {
        let mut cfg = WiaConfig::default();
        // A flutter pane pointing at a closed port can never connect.
        let mut f = PaneConfig::new("flutter", PaneKind::FlutterVm);
        f.flutter_vm_uri = Some("ws://127.0.0.1:9/x=/ws".into());
        cfg.panes = vec![f];
        let o = Orchestrator::start(cfg).await.unwrap();
        assert!(o.panes()[0].driver.is_none());
        assert!(o.driver("flutter").is_err());
        assert!(o.driver("nope").is_err());
        let out = o.act_all(&Action::Reload, &[]).await.unwrap();
        assert!(!out[0].ok && out[0].detail.as_deref().unwrap().starts_with("unavailable"));
        let snap = o.inspect_fast(&[], 10).await.unwrap();
        assert_eq!(snap[0].status, PaneStatus::Unavailable);
        assert!(o.act_all(&Action::Reload, &["nope".into()]).await.is_err());
        o.shutdown().await;
    }
}
