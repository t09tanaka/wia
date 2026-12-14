//! Target drivers: one per pane kind, behind the [`TargetDriver`] trait.

pub mod android;
pub mod flutter;
pub mod ios;
pub mod process;
pub mod web;

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;

use crate::error::WiaError;
use crate::model::{Action, PaneKind, UiNode};

/// Everything the orchestrator can ask of a pane.
///
/// All methods take `&self` so the orchestrator can drive panes concurrently;
/// drivers keep their mutable state behind locks. Operations a platform
/// cannot do return [`WiaError::Unsupported`] with a hint.
#[async_trait]
pub trait TargetDriver: Send + Sync {
    fn pane_id(&self) -> &str;
    fn kind(&self) -> PaneKind;

    /// Open a fully resolved URL (or deep link).
    async fn navigate(&self, url: &str) -> Result<()>;
    /// Tap at a position given in percent (0–100) of the visible screen.
    async fn tap_ratio(&self, x_pct: f64, y_pct: f64) -> Result<()>;
    /// Tap an element found by selector / accessibility id / visible text.
    async fn tap_target(&self, selector_or_text: &str) -> Result<()>;
    async fn type_text(&self, text: &str) -> Result<()>;
    async fn scroll(&self, dx: f64, dy: f64) -> Result<()>;
    async fn reload(&self) -> Result<()>;
    async fn hot_reload(&self) -> Result<()> {
        Err(WiaError::unsupported(self.pane_id(), "hot_reload", "set flutter_vm_uri on this pane").into())
    }
    /// PNG bytes.
    async fn screenshot(&self) -> Result<Vec<u8>>;
    async fn ui_tree(&self) -> Result<UiNode>;
    async fn current_url(&self) -> Result<Option<String>> {
        Ok(None)
    }
    /// Stop background tasks and owned processes.
    async fn shutdown(&self) {}

    /// Apply one action. `Navigate` must already be resolved to a full URL.
    async fn act(&self, action: &Action) -> Result<()> {
        match action {
            Action::Navigate { url_or_path } => self.navigate(url_or_path).await,
            Action::TapRatio { x_pct, y_pct } => {
                check_pct(*x_pct, *y_pct)?;
                self.tap_ratio(*x_pct, *y_pct).await
            }
            Action::TapTarget { selector_or_text } => self.tap_target(selector_or_text).await,
            Action::TypeText { text } => self.type_text(text).await,
            Action::Scroll { dx, dy } => self.scroll(*dx, *dy).await,
            Action::Reload => self.reload().await,
            Action::HotReload => self.hot_reload().await,
            Action::WaitMs { ms } => {
                tokio::time::sleep(Duration::from_millis(*ms)).await;
                Ok(())
            }
        }
    }
}

fn check_pct(x: f64, y: f64) -> Result<()> {
    if !(0.0..=100.0).contains(&x) || !(0.0..=100.0).contains(&y) {
        anyhow::bail!("tap position must be in percent 0–100 (got {x}, {y})");
    }
    Ok(())
}

/// Convert a percent position into integer device coordinates.
pub fn pct_to_point(x_pct: f64, y_pct: f64, width: f64, height: f64) -> (f64, f64) {
    let x = (width * x_pct / 100.0).clamp(0.0, (width - 1.0).max(0.0));
    let y = (height * y_pct / 100.0).clamp(0.0, (height - 1.0).max(0.0));
    (x.round(), y.round())
}

/// What this machine can drive. Each probe fails on its own (as a message)
/// so one missing tool never hides the others.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Discovery {
    pub chrome: std::result::Result<String, String>,
    pub ios_simulators: std::result::Result<Vec<ios::SimDevice>, String>,
    pub idb: Option<String>,
    pub android_devices: std::result::Result<Vec<android::AdbDevice>, String>,
    pub android_avds: std::result::Result<Vec<String>, String>,
}

impl Discovery {
    /// Probe browsers, simulators, Android devices and AVDs concurrently.
    pub async fn probe() -> Self {
        let chrome = web::resolve_chrome_bin(None).map(|p| p.display().to_string()).map_err(|e| e.to_string());
        let android_devices = async {
            match android::resolve_adb() {
                Ok(a) => android::list_devices(&a).await.map_err(|e| format!("{e:#}")),
                Err(e) => Err(e.to_string()),
            }
        };
        let (sims, android_devices, avds) = tokio::join!(ios::list_devices(), android_devices, android::list_avds());
        Self {
            chrome,
            ios_simulators: sims.map_err(|e| format!("{e:#}")),
            idb: process::which("idb").map(|p| p.display().to_string()),
            android_devices,
            android_avds: avds.map_err(|e| format!("{e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pct_maps_and_clamps() {
        assert_eq!(pct_to_point(50.0, 50.0, 1080.0, 2400.0), (540.0, 1200.0));
        assert_eq!(pct_to_point(100.0, 100.0, 1080.0, 2400.0), (1079.0, 2399.0));
        assert_eq!(pct_to_point(0.0, 0.0, 10.0, 10.0), (0.0, 0.0));
        assert!(check_pct(101.0, 0.0).is_err());
        assert!(check_pct(-1.0, 0.0).is_err());
        assert!(check_pct(0.0, 100.0).is_ok());
    }
}
