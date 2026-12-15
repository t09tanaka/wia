//! wia: drive Web, iOS Simulator, Android Emulator and Flutter panes side by side.
//!
//! * [`config`] — `wia.toml`, the default three panes and the `fast` preset.
//! * [`drivers`] — one [`drivers::TargetDriver`] per pane kind.
//! * [`diff`] — pixel diff of screenshots and render-free structural diff of UI trees.
//! * [`logs`] — per-pane ring buffers with filtering and a broadcast stream.
//! * [`orchestrator`] — run actions, captures, diffs and scenarios across panes.
//! * [`launcher`] — `wia up`: boot devices, run `start_cmd`s, find Flutter VM Service URIs.

pub mod cli;
pub mod config;
pub mod diff;
pub mod drivers;
pub mod error;
pub mod launcher;
pub mod logs;
pub mod mcp;
pub mod model;
pub mod orchestrator;
pub mod server;
pub mod session;

pub use config::{PaneConfig, WiaConfig};
pub use error::WiaError;
pub use model::*;
pub use orchestrator::Orchestrator;
