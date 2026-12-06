//! Process status and explicit control without any viewport capability.

use std::future::Future;
use std::path::Path;

use serde::Serialize;
pub use svode_tools::host::AppProcessTarget;

use crate::apps::MissingAppVariable;
use crate::apps::control::{
    ProcessControlAction, ProcessControlOutcome, ProcessFacts, apply_control, process_facts,
    resolve_process_target,
};
use crate::apps::launch::{
    LaunchAuthority, LaunchOutcome, LaunchRequest, VariablesBlock, launch,
    resolve_runtime_environment,
};
use crate::apps::process::{AppProcessAdmission, AppProcessNotification};
use crate::error::{AppError, VariablesProblem};
use crate::project_runtime::ProjectRuntime;
use crate::signals::VariablesChange;
use crate::variables::catalog::AppEnvironment;
use crate::variables::host::VariableHost;
use crate::{Address, RuntimeError, registry::operations};

operations! {
    capability AppProcess;
    trait AppProcessOperations {
        // Actual same-device App opening, not a passive status/readback. The
        // process-only response still cannot grant a viewport or endpoint.
        Open => app_process_open_host(project_path: String, space_id: Option<String>, owner_path: String)
            -> ProcessReadback, RuntimeError; Project, Create;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Status => app_process_status(project_path: String, space_id: Option<String>, owner_path: String)
            -> ProcessReadback, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        // Same-machine presentation only. A paired client never receives
        // a local declaration URL or native directory through these calls.
        LocalPrepare => app_local_view_prepare(project_path: String, space_id: Option<String>, owner_path: String, opening: bool)
            -> crate::apps::AppManifestInspection, RuntimeError; Project, Create;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        LocalStatus => app_local_view_status(project_path: String, space_id: Option<String>, owner_path: String)
            -> crate::apps::AppManifestInspection, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        LocalControl => app_local_view_control(project_path: String, space_id: Option<String>, owner_path: String, action: ProcessControlAction)
            -> crate::apps::AppManifestInspection, RuntimeError; Project, Create;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Control => app_process_control_host(project_path: String, space_id: Option<String>,
            owner_path: String, action: ProcessControlAction)
            -> ProcessReadback, RuntimeError; Project, Create;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
    }
}

/// The host's existing project/participant admission and Variable owner.
/// No host implements launch, stop, setup cache, readiness or process state.
pub trait ProcessControlHost: VariableHost + Sync {
    fn app_project_runtime(&self) -> &ProjectRuntime;
    fn app_process_notifier(&self) -> AppProcessNotification;
    /// An automatic launch when the user opens an App is a same-machine
    /// workflow. Paired clients retain only the existing explicit controls.
    fn allows_local_app_open(&self) -> bool;
    fn admit_process_control(
        &self,
        target: &AppProcessTarget,
        action: Option<ProcessControlAction>,
    ) -> impl Future<Output = Result<AppProcessAdmission, AppError>> + Send;
}

#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProcessReadback {
    Process {
        #[serde(flatten)]
        facts: ProcessFacts,
    },
    Blocked {
        has_setup: bool,
        reason: &'static str,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        missing_variables: Vec<MissingAppVariable>,
        #[serde(skip_serializing_if = "Option::is_none")]
        variables_problem: Option<VariablesProblem>,
    },
}

/// The same machine-local environment function used by an embedded App.
pub async fn process_environment(
    host: &impl VariableHost,
    target: &AppProcessTarget,
) -> Result<AppEnvironment, AppError> {
    let resolved = resolve_runtime_environment(
        host.variables_state(),
        host.variables_config_dir()?,
        &target.project_path,
        target.space_id.as_deref(),
        &target.owner_path,
        &target.runtime,
    )
    .await?;
    if resolved.usage_changed {
        host.publish_variable_signal(VariablesChange::Unspecified(()));
    }
    Ok(resolved.environment)
}

/// Opening an unchanged App reuses *any* snapshot, including failed or
/// stopped. Explicit Retry is deliberately different from opening again.
/// Both the compatibility surface and the server use this single launch path.
pub async fn open_host_process(
    host: &impl ProcessControlHost,
    target: &AppProcessTarget,
) -> Result<LaunchOutcome, AppError> {
    let state = host.app_project_runtime().apps();
    let admission = host
        .admit_process_control(target, Some(ProcessControlAction::Start))
        .await?;
    if let Some(snapshot) =
        state.inspect_existing(&target.project_path, &target.owner_path, &target.runtime)
    {
        return Ok(LaunchOutcome::Process(snapshot));
    }
    let environment = process_environment(host, target).await?;
    launch(
        state,
        LaunchAuthority::Admitted(admission),
        target.runtime.clone(),
        environment,
        LaunchRequest::InspectOrLaunch,
    )
}

pub async fn apply_host_control(
    host: &impl ProcessControlHost,
    target: &AppProcessTarget,
    action: ProcessControlAction,
) -> Result<ProcessControlOutcome, AppError> {
    let state = host.app_project_runtime().apps();
    let authority =
        LaunchAuthority::Admitted(host.admit_process_control(target, Some(action)).await?);
    let changed = host.app_process_notifier();
    apply_control(
        state,
        target,
        authority,
        action,
        |_| process_environment(host, target),
        || changed(&target.project_path, &target.owner_path),
    )
    .await
}

/// Publish stable failure codes, not diagnostic strings containing the host's
/// resolved paths or declaration values. The embedded UI retains its existing
/// diagnostics through the local App capability.
fn process_control_error(error: AppError) -> RuntimeError {
    RuntimeError::operation(error.kind(), ())
}

fn process_readback(outcome: ProcessControlOutcome, has_setup: bool) -> ProcessReadback {
    match outcome {
        ProcessControlOutcome::Process(snapshot) => ProcessReadback::Process {
            facts: process_facts(snapshot, has_setup),
        },
        ProcessControlOutcome::Blocked(VariablesBlock::Missing(missing_variables)) => {
            ProcessReadback::Blocked {
                has_setup,
                reason: "missing_app_variables",
                missing_variables,
                variables_problem: None,
            }
        }
        ProcessControlOutcome::Blocked(VariablesBlock::Unreadable(mut problem)) => {
            // The typed owner/code recovery survives; the file path is a
            // host-local diagnostic and not a remotely usable source.
            problem.file = None;
            ProcessReadback::Blocked {
                has_setup,
                reason: "unreadable_app_variables",
                missing_variables: Vec::new(),
                variables_problem: Some(problem),
            }
        }
    }
}

impl<T: ProcessControlHost> AppProcessOperations for T {
    async fn app_process_open_host(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
    ) -> Result<ProcessReadback, RuntimeError> {
        if !self.allows_local_app_open() {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let target =
            resolve_process_target(Path::new(&project_path), space_id.as_deref(), &owner_path)
                .map_err(process_control_error)?;
        let outcome = match open_host_process(self, &target)
            .await
            .map_err(process_control_error)?
        {
            LaunchOutcome::Process(snapshot) => ProcessControlOutcome::Process(Some(snapshot)),
            LaunchOutcome::Blocked(blocked) => ProcessControlOutcome::Blocked(blocked),
        };
        Ok(process_readback(outcome, target.runtime.setup.is_some()))
    }

    async fn app_process_status(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
    ) -> Result<ProcessReadback, RuntimeError> {
        let target =
            resolve_process_target(Path::new(&project_path), space_id.as_deref(), &owner_path)
                .map_err(process_control_error)?;
        // Readback never starts an App, resolves Variables, or creates a
        // persistent live-work entry.
        let _admission = self
            .admit_process_control(&target, None)
            .await
            .map_err(process_control_error)?;
        let snapshot = self.app_project_runtime().apps().inspect_existing(
            &target.project_path,
            &target.owner_path,
            &target.runtime,
        );
        Ok(ProcessReadback::Process {
            facts: process_facts(snapshot, target.runtime.setup.is_some()),
        })
    }

    async fn app_local_view_prepare(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
        opening: bool,
    ) -> Result<crate::apps::AppManifestInspection, RuntimeError> {
        use crate::apps::presentation::{LocalViewIntent, inspect_local_view};
        if !self.allows_local_app_open() {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        inspect_local_view(
            self,
            Path::new(&project_path),
            space_id.as_deref(),
            &owner_path,
            if opening {
                LocalViewIntent::Open
            } else {
                LocalViewIntent::Reconcile
            },
        )
        .await
        .map_err(process_control_error)
    }

    async fn app_local_view_status(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
    ) -> Result<crate::apps::AppManifestInspection, RuntimeError> {
        use crate::apps::presentation::{LocalViewIntent, inspect_local_view};
        if !self.allows_local_app_open() {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        inspect_local_view(
            self,
            Path::new(&project_path),
            space_id.as_deref(),
            &owner_path,
            LocalViewIntent::Status,
        )
        .await
        .map_err(process_control_error)
    }

    async fn app_local_view_control(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
        action: ProcessControlAction,
    ) -> Result<crate::apps::AppManifestInspection, RuntimeError> {
        use crate::apps::presentation::{LocalViewIntent, inspect_local_view};
        if !self.allows_local_app_open() {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        inspect_local_view(
            self,
            Path::new(&project_path),
            space_id.as_deref(),
            &owner_path,
            LocalViewIntent::Control(action),
        )
        .await
        .map_err(process_control_error)
    }

    async fn app_process_control_host(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
        action: ProcessControlAction,
    ) -> Result<ProcessReadback, RuntimeError> {
        let target =
            resolve_process_target(Path::new(&project_path), space_id.as_deref(), &owner_path)
                .map_err(process_control_error)?;
        let has_setup = target.runtime.setup.is_some();
        let outcome = apply_host_control(self, &target, action)
            .await
            .map_err(process_control_error)?;
        Ok(process_readback(outcome, has_setup))
    }
}
