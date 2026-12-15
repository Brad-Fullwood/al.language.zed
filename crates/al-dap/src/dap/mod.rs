//! Headless DAP control for AL debugging.
//!
//! `bc_debug` module talks directly to BC via REST + SignalR (no external binary).
//! `client` provides low-level DAP communication for EditorServices.Host.
//!
pub mod bc_debug;
pub mod client;
pub mod config;
pub mod framing;
pub mod native_dap;
pub mod protocol;
pub mod request_mode;
pub mod types;

use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DapError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("EditorServices.Host not found: {0}")]
    EditorServicesNotFound(String),

    #[error("Failed to spawn subprocess: {0}")]
    SpawnFailed(String),

    #[error("AL compilation failed: {0}")]
    CompilationFailed(String),

    #[error("DAP protocol error in {command}: {message}")]
    DapProtocolError { command: String, message: String },

    #[error("BC rejected the debug configuration, breakpoints will not bind: {message}")]
    ConfigurationFailed { message: String },

    #[error("Operation timed out after {0:?}")]
    Timeout(Duration),

    #[error("Publish failed: {0}")]
    PublishFailed(String),

    #[error("Connection failed: {0}")]
    ConnectionFailed(String),

    #[error("Server error: {0}")]
    ServerError(String),
}

pub type Result<T> = std::result::Result<T, DapError>;

impl DapError {
    /// The error for a log line. The variants whose text can come from a
    /// server answer, a hub frame or a request give their kind and byte
    /// length, so variable values and server messages stay out of the log.
    /// The caller still shows the whole text to the user through `Display`.
    pub fn log_text(&self) -> String {
        let hidden =
            |kind: &str, text: &str| format!("{kind} ({} bytes of text not logged)", text.len());
        match self {
            Self::ServerError(text) => hidden("server error", text),
            Self::ConfigurationFailed { message } => hidden("debug configuration refused", message),
            Self::DapProtocolError { command, message } => {
                hidden(&format!("DAP protocol error in {command}"), message)
            }
            Self::ConnectionFailed(text) => hidden("connection failed", text),
            Self::PublishFailed(text) => hidden("publish failed", text),
            Self::Io(_)
            | Self::EditorServicesNotFound(_)
            | Self::SpawnFailed(_)
            | Self::CompilationFailed(_)
            | Self::Timeout(_) => self.to_string(),
        }
    }
}

/// The kind and position of a JSON parse error, for a log line. serde's own
/// text can quote a value of the input, such as `invalid type: string "..."`.
pub fn json_error_position(error: &serde_json::Error) -> String {
    format!(
        "{:?} error at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    )
}

#[cfg(test)]
mod log_text_tests {
    use super::*;

    #[test]
    fn server_text_stays_out_of_the_log_text() {
        let error = DapError::ServerError("value SECRET".to_string());
        let text = error.log_text();
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("12 bytes"), "{text}");
        assert!(error.to_string().contains("SECRET"));
        let refused = DapError::ConfigurationFailed {
            message: "SECRET".to_string(),
        };
        assert!(!refused.log_text().contains("SECRET"));
        let timeout = DapError::Timeout(Duration::from_secs(3));
        assert_eq!(timeout.log_text(), timeout.to_string());
    }
}
