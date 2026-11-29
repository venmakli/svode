use serde::{Deserialize, Serialize};

use svode_runtime::agent_sessions::catalog::AgentSessionResumeCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentSessionReentryMode {
    FocusedManagedPty,
    SpawnedResumePty,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentSessionReentryErrorCode {
    TerminalUnavailable,
    CliNotFound,
    CwdNotAccessible,
    ResumeUnavailable,
    /// Another managed writer of Svode drives the session.
    WriterActive,
    /// A process outside Svode writes to the session.
    ExternalActive,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionReentryError {
    pub code: AgentSessionReentryErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionReentryResult {
    pub mode: AgentSessionReentryMode,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<AgentSessionResumeCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentSessionReentryError>,
}
