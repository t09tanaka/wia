//! Typed errors that callers may want to match on.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum WiaError {
    /// The pane's driver cannot perform this operation (possibly only without a helper tool).
    #[error("pane `{pane}` does not support {op}: {hint}")]
    Unsupported { pane: String, op: String, hint: String },

    #[error("pane `{0}` is not configured")]
    UnknownPane(String),

    #[error("pane `{pane}` is unavailable: {reason}")]
    PaneUnavailable { pane: String, reason: String },

    #[error("no element matching `{0}`")]
    TargetNotFound(String),

    #[error("timed out after {ms} ms waiting for {what}")]
    Timeout { what: String, ms: u64 },

    #[error("CDP error from {method}: {message}")]
    Cdp { method: String, message: String },

    #[error("`{cmd}` failed ({status}): {stderr}")]
    Command { cmd: String, status: String, stderr: String },

    /// A request from a client (HTTP API, MCP tool call) that cannot be served as given.
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

impl WiaError {
    pub fn unsupported(pane: &str, op: &str, hint: impl Into<String>) -> Self {
        WiaError::Unsupported { pane: pane.to_string(), op: op.to_string(), hint: hint.into() }
    }
}
