//! Shared data model: panes, actions, logs, UI trees, scenarios and reports.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What kind of target a pane drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneKind {
    /// Chrome / Chromium over the DevTools protocol.
    Web,
    /// iOS Simulator through `xcrun simctl`.
    #[serde(alias = "ios")]
    IosSim,
    /// Android emulator or device through `adb`.
    #[serde(alias = "android")]
    AndroidEmu,
    /// A bare Flutter VM Service connection (no device control).
    #[serde(alias = "flutter")]
    FlutterVm,
}

impl std::fmt::Display for PaneKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            PaneKind::Web => "web",
            PaneKind::IosSim => "ios_sim",
            PaneKind::AndroidEmu => "android_emu",
            PaneKind::FlutterVm => "flutter_vm",
        };
        f.pad(s)
    }
}

/// Viewport emulation for web panes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_dsf")]
    pub device_scale_factor: f64,
    #[serde(default)]
    pub mobile: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
}

fn default_dsf() -> f64 {
    1.0
}

/// A single operation applied to one or more panes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// Open a full URL, or a path joined onto the pane's `url_base`.
    Navigate {
        url_or_path: String,
    },
    /// Tap at a position given in percent (0–100) of the screen.
    TapRatio {
        x_pct: f64,
        y_pct: f64,
    },
    /// Tap an element found by CSS selector, accessibility id or visible text.
    TapTarget {
        selector_or_text: String,
    },
    /// Type text into the focused element.
    TypeText {
        text: String,
    },
    /// Scroll by a delta in CSS pixels / points.
    Scroll {
        dx: f64,
        dy: f64,
    },
    Reload,
    HotReload,
    WaitMs {
        ms: u64,
    },
}

impl Action {
    pub fn name(&self) -> &'static str {
        match self {
            Action::Navigate { .. } => "navigate",
            Action::TapRatio { .. } => "tap_ratio",
            Action::TapTarget { .. } => "tap_target",
            Action::TypeText { .. } => "type_text",
            Action::Scroll { .. } => "scroll",
            Action::Reload => "reload",
            Action::HotReload => "hot_reload",
            Action::WaitMs { .. } => "wait_ms",
        }
    }
}

/// Severity of a log line. Ordered from least to most severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl std::str::FromStr for LogLevel {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "debug" | "verbose" | "trace" => Ok(LogLevel::Debug),
            "info" | "log" | "default" | "notice" => Ok(LogLevel::Info),
            "warn" | "warning" => Ok(LogLevel::Warn),
            "error" | "fault" | "fatal" | "critical" => Ok(LogLevel::Error),
            other => Err(format!("unknown log level: {other}")),
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        })
    }
}

/// Where a log line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogSource {
    Console,
    Network,
    Simctl,
    Logcat,
    Flutter,
    /// Output of a `start_cmd` launched by `wia up`.
    Proc,
}

impl std::fmt::Display for LogSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(match self {
            LogSource::Console => "console",
            LogSource::Network => "network",
            LogSource::Simctl => "simctl",
            LogSource::Logcat => "logcat",
            LogSource::Flutter => "flutter",
            LogSource::Proc => "proc",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: DateTime<Utc>,
    pub pane_id: String,
    pub level: LogLevel,
    pub source: LogSource,
    pub message: String,
}

impl LogEntry {
    pub fn now(pane_id: &str, level: LogLevel, source: LogSource, message: impl Into<String>) -> Self {
        Self { timestamp: Utc::now(), pane_id: pane_id.to_string(), level, source, message: message.into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Bounds {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    pub fn area(&self) -> f64 {
        self.width.max(0.0) * self.height.max(0.0)
    }
}

/// A platform-neutral accessibility / view node.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UiNode {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub bounds: Bounds,
    #[serde(default)]
    pub children: Vec<UiNode>,
}

impl UiNode {
    /// Depth-first iterator over this node and all descendants.
    pub fn walk(&self) -> Vec<&UiNode> {
        let mut out = Vec::new();
        let mut stack = vec![self];
        while let Some(n) = stack.pop() {
            out.push(n);
            for c in n.children.iter().rev() {
                stack.push(c);
            }
        }
        out
    }

    pub fn count(&self) -> usize {
        1 + self.children.iter().map(UiNode::count).sum::<usize>()
    }

    /// The human-visible name: label if present, otherwise text.
    pub fn display_name(&self) -> &str {
        if !self.label.trim().is_empty() {
            self.label.trim()
        } else {
            self.text.trim()
        }
    }

    /// Find the best node for `query`: exact id/label/text match first, then
    /// case-insensitive substring. Among equals the smallest area wins.
    pub fn find(&self, query: &str) -> Option<&UiNode> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        let ql = q.to_lowercase();
        let nodes = self.walk();
        let pick = |pred: &dyn Fn(&UiNode) -> bool| {
            nodes.iter().copied().filter(|n| pred(n)).min_by(|a, b| a.bounds.area().total_cmp(&b.bounds.area()))
        };
        pick(&|n: &UiNode| n.id == q || n.label.trim() == q || n.text.trim() == q)
            .or_else(|| pick(&|n: &UiNode| n.label.to_lowercase().contains(&ql) || n.text.to_lowercase().contains(&ql)))
    }

    /// One line per named node: `role: name`, indented by depth.
    pub fn summary_lines(&self, max: usize) -> Vec<String> {
        fn rec(n: &UiNode, depth: usize, out: &mut Vec<String>, max: usize) {
            if out.len() >= max {
                return;
            }
            let name = n.display_name();
            let next = if name.is_empty() {
                depth
            } else {
                let mut line = format!("{}{}: {}", "  ".repeat(depth), n.role, one_line(name, 120));
                if !n.label.trim().is_empty() && !n.text.trim().is_empty() && n.label.trim() != n.text.trim() {
                    line.push_str(&format!(" = {}", one_line(&n.text, 60)));
                }
                out.push(line);
                depth + 1
            };
            for c in &n.children {
                rec(c, next, out, max);
            }
        }
        let mut out = Vec::new();
        rec(self, 0, &mut out, max);
        out
    }
}

/// Collapse whitespace and truncate to `max` characters.
pub fn one_line(s: &str, max: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > max {
        let mut t: String = collapsed.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    } else {
        collapsed
    }
}

/// Health of a pane as seen by the orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneStatus {
    Ready,
    /// The pane is configured but its target could not be reached.
    Unavailable,
    Error,
}

/// A render-free view of a pane, cheap enough for an agent to poll.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FastInspectSnapshot {
    pub pane_id: String,
    pub status: PaneStatus,
    pub current_url: Option<String>,
    pub ui_summary_lines: Vec<String>,
    pub recent_errors: Vec<String>,
    pub elapsed_ms: u64,
}

/// A scripted run across panes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Restrict the scenario to these panes (empty = all).
    #[serde(default)]
    pub panes: Vec<String>,
    pub steps: Vec<ScenarioStep>,
}

impl Scenario {
    /// Parse from TOML or JSON, chosen by the file extension (JSON if it ends in `.json`).
    pub fn from_str_with_ext(src: &str, ext: &str) -> anyhow::Result<Self> {
        if ext.eq_ignore_ascii_case("json") {
            Ok(serde_json::from_str(src)?)
        } else {
            Ok(toml::from_str(src)?)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum ScenarioStep {
    /// Apply an action to the scenario's panes (or `panes`, when given).
    Act {
        action: Action,
        #[serde(default)]
        panes: Vec<String>,
    },
    /// Save a screenshot of every pane under `name`.
    Capture { name: String },
    /// Pixel diff between two panes; fails when above `max_diff_pct`.
    DiffPixels {
        left: String,
        right: String,
        #[serde(default)]
        max_diff_pct: Option<f64>,
    },
    /// Structural (render-free) diff; fails when below `min_similarity`.
    DiffStructure {
        left: String,
        right: String,
        #[serde(default)]
        min_similarity: Option<f64>,
    },
    /// Every selected pane's UI tree must contain `text`.
    ExpectText {
        text: String,
        #[serde(default)]
        panes: Vec<String>,
    },
    /// No error-level log lines since the scenario started.
    ExpectNoErrors {
        #[serde(default)]
        panes: Vec<String>,
    },
}

impl ScenarioStep {
    pub fn kind(&self) -> &'static str {
        match self {
            ScenarioStep::Act { .. } => "act",
            ScenarioStep::Capture { .. } => "capture",
            ScenarioStep::DiffPixels { .. } => "diff_pixels",
            ScenarioStep::DiffStructure { .. } => "diff_structure",
            ScenarioStep::ExpectText { .. } => "expect_text",
            ScenarioStep::ExpectNoErrors { .. } => "expect_no_errors",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepResult {
    pub index: usize,
    pub kind: String,
    pub ok: bool,
    pub detail: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LogCounts {
    pub error: usize,
    pub warn: usize,
    pub info: usize,
    pub debug: usize,
}

impl LogCounts {
    pub fn add(&mut self, level: LogLevel) {
        match level {
            LogLevel::Error => self.error += 1,
            LogLevel::Warn => self.warn += 1,
            LogLevel::Info => self.info += 1,
            LogLevel::Debug => self.debug += 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub name: String,
    pub started_at: DateTime<Utc>,
    pub elapsed_ms: u64,
    pub passed: bool,
    pub steps: Vec<StepResult>,
    pub log_counts: BTreeMap<String, LogCounts>,
    pub artifacts_dir: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, role: &str, text: &str, w: f64, children: Vec<UiNode>) -> UiNode {
        UiNode {
            id: id.into(),
            role: role.into(),
            text: text.into(),
            bounds: Bounds { x: 0.0, y: 0.0, width: w, height: w },
            children,
            ..Default::default()
        }
    }

    #[test]
    fn find_prefers_exact_then_smallest() {
        let tree = node(
            "root",
            "group",
            "",
            100.0,
            vec![
                node("a", "text", "Sign in to continue", 50.0, vec![]),
                node("b", "button", "Sign in", 40.0, vec![node("c", "text", "Sign in", 10.0, vec![])]),
            ],
        );
        assert_eq!(tree.find("Sign in").unwrap().id, "c");
        assert_eq!(tree.find("continue").unwrap().id, "a");
        assert_eq!(tree.find("b").unwrap().id, "b");
        assert!(tree.find("missing").is_none());
        assert!(tree.find("  ").is_none());
    }

    #[test]
    fn summary_skips_unnamed_wrappers() {
        let tree = node("r", "group", "", 1.0, vec![node("x", "button", "OK", 1.0, vec![])]);
        assert_eq!(tree.summary_lines(10), vec!["button: OK".to_string()]);
        assert_eq!(tree.count(), 2);
    }

    #[test]
    fn action_roundtrips_through_toml_and_json() {
        let a = Action::TapRatio { x_pct: 50.0, y_pct: 25.0 };
        let j = serde_json::to_string(&a).unwrap();
        assert_eq!(j, r#"{"type":"tap_ratio","x_pct":50.0,"y_pct":25.0}"#);
        let s: Scenario = toml::from_str(
            r#"
name = "smoke"
[[steps]]
step = "act"
action = { type = "navigate", url_or_path = "/" }
[[steps]]
step = "diff_structure"
left = "web"
right = "ios"
min_similarity = 0.8
"#,
        )
        .unwrap();
        assert_eq!(s.steps.len(), 2);
        assert_eq!(s.steps[1].kind(), "diff_structure");
    }

    #[test]
    fn log_level_parses_platform_names() {
        assert_eq!("fault".parse::<LogLevel>().unwrap(), LogLevel::Error);
        assert_eq!("Default".parse::<LogLevel>().unwrap(), LogLevel::Info);
        assert_eq!("warning".parse::<LogLevel>().unwrap(), LogLevel::Warn);
        assert!(LogLevel::Error > LogLevel::Warn && LogLevel::Info > LogLevel::Debug);
        assert!("loud".parse::<LogLevel>().is_err());
    }

    #[test]
    fn one_line_truncates() {
        assert_eq!(one_line("a\n  b", 10), "a b");
        assert_eq!(one_line("abcdef", 4), "abc…");
    }
}
