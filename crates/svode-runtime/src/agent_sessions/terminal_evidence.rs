//! Terminal observations and binding decisions shared by the session catalogue.

use std::path::Path;

use serde::Serialize;
use svode_agents::status::{SessionState, StatusConfidence, StopReason};
use svode_core::agent_adapters::AgentId;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTerminalSurface {
    pub pty_id: String,
    pub agent_session_id: String,
    #[serde(skip)]
    pub mcp_project_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub source: AgentId,
    pub source_session_id: String,
    pub live: bool,
    pub initial_agent_argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_agent_cwd: Option<String>,
    pub shell_cwd: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_input_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_evidence: Option<AgentTerminalStatusEvidence>,
    /// The surface follows its session by the approximate source of Codex
    /// (DF-163 R7), not by an exact record of its process.
    #[serde(skip)]
    pub approximate_binding: bool,
}

/// A live PTY with the running processes under its shell, the shell first
/// and nearer processes before deeper ones (DF-163 R2).
pub struct LivePtyProcesses {
    pub pty_id: String,
    /// The directory the shell was started in.
    pub cwd: String,
    pub processes: Vec<PtyProcess>,
}

/// The session the agent process in a live PTY runs now, by the native
/// evidence of that process (DF-163 R2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentPtySession {
    pub pty_id: String,
    pub agent_session_id: String,
    pub source: AgentId,
    pub source_session_id: String,
    /// Told by the approximate source of Codex (DF-163 R7).
    pub approximate: bool,
}

/// Status evidence of a managed PTY: an exit code is exact, a request
/// recognized in the terminal text is approximate.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTerminalStatusEvidence {
    pub state: SessionState,
    pub confidence: StatusConfidence,
    pub reason: String,
    pub observed_at: String,
}

/// An exit code says only that the process ended: no stop reason on success,
/// `error` on any non-zero code.
pub fn agent_exit_outcome(exit_code: i32) -> (SessionState, String) {
    if exit_code == 0 {
        (
            SessionState::Idle { stop_reason: None },
            "initial agent command exited successfully".to_string(),
        )
    } else {
        (
            SessionState::Idle {
                stop_reason: Some(StopReason::Error),
            },
            format!("initial agent command exited with code {exit_code}"),
        )
    }
}

/// A running process in the tree of a PTY shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyProcess {
    pub pid: u32,
    /// 0 for the shell itself, 1 for its children and so on.
    pub depth: usize,
    /// Seconds since the epoch; 0 when the start time cannot be read.
    pub start_time: u64,
    /// The name of its executable, as the process table tells it.
    pub name: String,
    /// The file names its command line gives it: what it was started as
    /// and, for an interpreter, the script it runs (DF-225 R2).
    pub command_names: Vec<String>,
}

impl PtyProcess {
    /// Whether the process runs `executable`: by its name, what it was
    /// started as or the script an interpreter runs, an extension such as
    /// `.exe` or `.js` aside.
    pub fn runs(&self, executable: &str) -> bool {
        std::iter::once(&self.name)
            .chain(&self.command_names)
            .any(|name| {
                Path::new(name)
                    .file_stem()
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(executable))
            })
    }
}
