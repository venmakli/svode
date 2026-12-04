//! Shared control of the process execution owner. Presentation, endpoint
//! delivery and caller-specific response projections are separate.

use std::future::Future;
use std::path::Path;

use serde::{Deserialize, Serialize};
use svode_core::apps::manifest::{ValidatedRuntime, read_and_validate_manifest, resolve_app_owner};
use svode_tools::host::{
    AppProcessAction as AgentAction, AppProcessPhase as ProcessPhase, AppProcessTarget,
};

use super::launch::{LaunchAuthority, LaunchOutcome, LaunchRequest, VariablesBlock, launch};
use super::process::{AppProcessAction, AppProcessSnapshot, AppProcessState};
use super::{AppProcessLogs, AppProcessPhase};
use crate::error::AppError;
use crate::variables::catalog::AppEnvironment;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessControlAction {
    /// Existing UI Retry and MCP Start both reuse a launching/ready process.
    #[serde(alias = "retry")]
    Start,
    Restart,
    Stop,
    RerunSetup,
}

impl From<AgentAction> for ProcessControlAction {
    fn from(action: AgentAction) -> Self {
        match action {
            AgentAction::Start => Self::Start,
            AgentAction::Restart => Self::Restart,
            AgentAction::Stop => Self::Stop,
            AgentAction::RerunSetup => Self::RerunSetup,
        }
    }
}

pub enum ProcessControlOutcome {
    Process(Option<AppProcessSnapshot>),
    Blocked(VariablesBlock),
}

/// Resolve the exact declared process owner using the same manifest and
/// Space containment rule as the App surface and agent tools.
pub fn resolve_process_target(
    project: &Path,
    space_id: Option<&str>,
    owner: &str,
) -> Result<AppProcessTarget, AppError> {
    let owner = resolve_app_owner(project, space_id, owner)?;
    let runtime = match read_and_validate_manifest(&owner.owner_path)? {
        None => return Err(AppError::FileNotFound("app.yaml".into())),
        Some(Err(diagnostics)) => {
            return Err(AppError::General(
                diagnostics
                    .first()
                    .map(|diagnostic| diagnostic.message.clone())
                    .unwrap_or_else(|| "app.yaml is invalid".into()),
            ));
        }
        Some(Ok(ValidatedRuntime::Process(runtime))) => runtime,
        Some(Ok(_)) => {
            return Err(AppError::General(
                "App process controls require a process runtime".into(),
            ));
        }
    };
    Ok(AppProcessTarget {
        project_path: owner.project_path,
        space_id: space_id.map(str::to_string),
        owner_path: owner.owner_path,
        runtime,
    })
}

/// Applies one explicitly admitted control to the same process owner. The
/// environment resolver runs only for actual launch/relaunch. The callback
/// reports an invalidation, not a copy of state or the resolved environment.
pub async fn apply_control<Resolve, Resolved>(
    state: &AppProcessState,
    target: &AppProcessTarget,
    authority: LaunchAuthority,
    action: ProcessControlAction,
    resolve_environment: Resolve,
    changed: impl FnOnce(),
) -> Result<ProcessControlOutcome, AppError>
where
    Resolve: FnOnce(&svode_core::apps::manifest::AppProcessRuntime) -> Resolved,
    Resolved: Future<Output = Result<AppEnvironment, AppError>>,
{
    let request = match action {
        ProcessControlAction::Stop => {
            let snapshot = authority.stop(state, &target.runtime)?;
            if matches!(snapshot, Some(AppProcessSnapshot::Stopped { .. })) {
                changed();
            }
            return Ok(ProcessControlOutcome::Process(snapshot));
        }
        ProcessControlAction::Start => {
            if let Some(
                snapshot
                @ (AppProcessSnapshot::Launching { .. } | AppProcessSnapshot::Ready { .. }),
            ) = state.inspect_existing(&target.project_path, &target.owner_path, &target.runtime)
            {
                return Ok(ProcessControlOutcome::Process(Some(snapshot)));
            }
            AppProcessAction::Retry
        }
        ProcessControlAction::Restart => AppProcessAction::Restart,
        ProcessControlAction::RerunSetup => AppProcessAction::RerunSetup,
    };
    let environment = resolve_environment(&target.runtime).await?;
    let outcome = launch(
        state,
        authority,
        target.runtime.clone(),
        environment,
        LaunchRequest::Control(request),
    )?;
    changed();
    Ok(match outcome {
        LaunchOutcome::Process(snapshot) => ProcessControlOutcome::Process(Some(snapshot)),
        LaunchOutcome::Blocked(blocked) => ProcessControlOutcome::Blocked(blocked),
    })
}

/// State and logs are projected from one snapshot. Endpoint delivery never
/// follows from this report (not even when a host's process is ready).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessFacts {
    pub phase: ProcessPhase,
    pub managed: bool,
    pub has_setup: bool,
    pub reason: Option<&'static str>,
    pub logs: AppProcessLogs,
}

pub fn process_facts(snapshot: Option<AppProcessSnapshot>, has_setup: bool) -> ProcessFacts {
    let (phase, managed, has_setup, reason, logs) = match snapshot {
        None => (
            ProcessPhase::NotRunning,
            false,
            has_setup,
            None,
            AppProcessLogs::default(),
        ),
        Some(AppProcessSnapshot::Launching {
            phase,
            has_setup,
            logs,
        }) => (
            match phase {
                AppProcessPhase::Setup => ProcessPhase::Setup,
                AppProcessPhase::Starting => ProcessPhase::Starting,
                AppProcessPhase::WaitingForUrl => ProcessPhase::WaitingForUrl,
            },
            true,
            has_setup,
            None,
            logs,
        ),
        Some(AppProcessSnapshot::Ready {
            managed,
            has_setup,
            logs,
            ..
        }) => (
            if managed {
                ProcessPhase::Ready
            } else {
                ProcessPhase::External
            },
            managed,
            has_setup,
            None,
            logs,
        ),
        Some(AppProcessSnapshot::Failed {
            reason,
            has_setup,
            logs,
            ..
        }) => (
            if reason == "process_exited" {
                ProcessPhase::Exited
            } else {
                ProcessPhase::Failed
            },
            false,
            has_setup,
            Some(reason),
            logs,
        ),
        Some(AppProcessSnapshot::Stopped {
            has_setup, logs, ..
        }) => (ProcessPhase::Stopped, false, has_setup, None, logs),
    };
    ProcessFacts {
        phase,
        managed,
        has_setup,
        reason,
        logs,
    }
}
